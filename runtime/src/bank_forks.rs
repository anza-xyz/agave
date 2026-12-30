//! The `bank_forks` module implements BankForks a DAG of checkpointed Banks

use {
    crate::{
        accounts_background_service::ROOTED_SLOTS_TO_KEEP_IN_CACHE,
        bank::{Bank, BankId, SquashTiming, bank_hash_details},
        installed_scheduler_pool::{
            BankWithScheduler, InstalledSchedulerPoolArc, SchedulingContext,
        },
        snapshot_controller::SnapshotController,
    },
    agave_feature_set,
    agave_votor_messages::{consensus_message::BlockId, migration::MigrationStatus},
    arc_swap::ArcSwap,
    crossbeam_channel::{Receiver, Sender, bounded},
    log::*,
    solana_clock::Slot,
    solana_hash::Hash,
    solana_measure::measure::Measure,
    solana_program_runtime::program_cache::fork_graph::{BlockRelation, ForkGraph},
    solana_unified_scheduler_logic::SchedulingMode,
    std::{
        collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
        ops::Index,
        sync::{Arc, RwLock},
        time::Instant,
    },
};

/// Convenience type since often root/working banks are fetched together.
#[derive(Clone)]
pub struct SharableBanks {
    root_bank: Arc<ArcSwap<Bank>>,
    working_bank: Arc<ArcSwap<Bank>>,
}

impl SharableBanks {
    pub fn root(&self) -> Arc<Bank> {
        self.root_bank.load_full()
    }

    pub fn working(&self) -> Arc<Bank> {
        self.working_bank.load_full()
    }

    pub fn load(&self) -> BankPair {
        BankPair {
            root_bank: self.root(),
            working_bank: self.working(),
        }
    }
}

pub struct BankPair {
    pub root_bank: Arc<Bank>,
    pub working_bank: Arc<Bank>,
}

#[derive(Debug, Default, Copy, Clone)]
struct SetRootMetrics {
    timings: SetRootTimings,
    total_parent_banks: i64,
    tx_count: i64,
    dropped_banks_len: i64,
    accounts_data_len: i64,
}

#[derive(Debug, Default, Copy, Clone)]
struct SetRootTimings {
    total_squash_time: SquashTiming,
    total_snapshot_ms: i64,
    prune_non_rooted_ms: i64,
    drop_parent_banks_ms: i64,
    prune_slots_ms: i64,
    prune_remove_ms: i64,
}

pub struct BankForks {
    banks: HashMap<Slot, BankWithScheduler>,
    // PQ proofs arrive after rooting. Keep recent rooted state available for RPC
    // without putting pruned banks back into the set used by consensus or replay.
    recent_roots: HashMap<Slot, Arc<Bank>>,
    descendants: HashMap<Slot, HashSet<Slot>>,
    root: Slot,
    working_slot: Slot,
    sharable_banks: SharableBanks,
    scheduler_pool: Option<InstalledSchedulerPoolArc>,

    /// Notified whenever a scheduler session from the installed pool may have ended. See
    /// [`InstalledSchedulerPool::register_session_completion_notifier`].
    ///
    /// [`InstalledSchedulerPool::register_session_completion_notifier`]: crate::installed_scheduler_pool::InstalledSchedulerPool::register_session_completion_notifier
    session_completion_sender: Sender<()>,
    session_completion_receiver: Receiver<()>,

    /// The status tracker for the Alpenglow migration. Initialized via either
    /// the genesis or snapshot bank and then updated via block replay.
    migration_status: Arc<MigrationStatus>,
}

impl Index<u64> for BankForks {
    type Output = Arc<Bank>;
    fn index(&self, bank_slot: Slot) -> &Self::Output {
        &self.banks[&bank_slot]
    }
}

impl BankForks {
    pub fn new_rw_arc(root_bank: Bank) -> Arc<RwLock<Self>> {
        let root_bank = Arc::new(root_bank);
        let root_slot = root_bank.slot();

        let mut banks = HashMap::new();
        banks.insert(
            root_slot,
            BankWithScheduler::new_without_scheduler(root_bank.clone()),
        );

        for parent in root_bank.parents_iter() {
            if banks
                .insert(
                    parent.slot(),
                    BankWithScheduler::new_without_scheduler(parent.clone()),
                )
                .is_some()
            {
                // All ancestors have already been inserted by another fork
                break;
            }
        }

        let mut descendants = HashMap::<_, HashSet<_>>::new();
        descendants.entry(root_slot).or_default();
        for parent in root_bank.proper_ancestors() {
            descendants.entry(parent).or_default().insert(root_slot);
        }
        let migration_status = Arc::new(Self::initialize_migration_status(&root_bank));
        let (session_completion_sender, session_completion_receiver) = bounded(1);

        Arc::new(RwLock::new(Self {
            root: root_slot,
            working_slot: root_slot,
            sharable_banks: SharableBanks {
                root_bank: Arc::new(ArcSwap::from(root_bank.clone())),
                // working bank is initially the same as root - all banks are either the root
                // or its ancestors.
                working_bank: Arc::new(ArcSwap::from(root_bank.clone())),
            },
            banks,
            recent_roots: HashMap::new(),
            descendants,
            scheduler_pool: None,
            session_completion_sender,
            session_completion_receiver,
            migration_status,
        }))
    }

    /// Based on the current feature flag activation and genesis certificate account in the root bank,
    /// determine which phase of the migration we are in and initialize accordingly.
    fn initialize_migration_status(root_bank: &Bank) -> MigrationStatus {
        let epoch_schedule = root_bank.epoch_schedule();
        let root_epoch = epoch_schedule.get_epoch(root_bank.slot());
        let ff_activation_slot = root_bank
            .feature_set
            .activated_slot(&agave_feature_set::alpenglow::id());
        let genesis_cert = root_bank.get_alpenglow_genesis_certificate();

        MigrationStatus::initialize(root_epoch, ff_activation_slot, genesis_cert, epoch_schedule)
    }

    pub fn banks(&self) -> &HashMap<Slot, BankWithScheduler> {
        &self.banks
    }

    pub fn migration_status(&self) -> Arc<MigrationStatus> {
        self.migration_status.clone()
    }

    pub fn len(&self) -> usize {
        self.banks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.banks.is_empty()
    }

    /// Create a map of bank slot id to the set of ancestors for the bank slot.
    pub fn ancestors(&self) -> HashMap<Slot, HashSet<Slot>> {
        let root = self.root();
        self.banks
            .iter()
            .map(|(slot, bank)| {
                let ancestors = bank.proper_ancestors().filter(|k| *k >= root);
                (*slot, ancestors.collect())
            })
            .collect()
    }

    /// Create a map of bank slot id to the set of all of its descendants
    pub fn descendants(&self) -> HashMap<Slot, HashSet<Slot>> {
        self.descendants.clone()
    }

    /// For use when we want to remove `slots` from `BankForks`. It's not safe to remove
    /// a bank if it's descendant(s) are still in BankForks.
    ///
    /// Returns the supplied unrooted slots and all descendants that are still present in bank
    /// forks as `slots_to_purge`, plus the subset that still has a bank as `banks_to_clear`.
    pub fn slots_to_clear(
        &self,
        slots: impl IntoIterator<Item = Slot>,
    ) -> (BTreeSet<Slot>, Vec<BankWithScheduler>) {
        let root = self.root();
        let mut slots_to_purge = BTreeSet::new();
        let mut bank_slots_to_clear = BTreeSet::new();

        for slot in slots {
            if slot <= root {
                continue;
            }
            slots_to_purge.insert(slot);
            if self.banks.contains_key(&slot) {
                bank_slots_to_clear.insert(slot);
            }
            if let Some(slot_descendants) = self.descendants.get(&slot) {
                bank_slots_to_clear.extend(
                    slot_descendants
                        .iter()
                        .copied()
                        .filter(|descendant| self.banks.contains_key(descendant)),
                );
            }
        }

        slots_to_purge.extend(&bank_slots_to_clear);
        let banks_to_clear = bank_slots_to_clear
            .into_iter()
            .map(|slot| {
                self.get_with_scheduler(slot)
                    .expect("bank slot was present while collecting slots to clear")
            })
            .collect();
        (slots_to_purge, banks_to_clear)
    }

    pub fn frozen_banks(&self) -> impl Iterator<Item = (Slot, Arc<Bank>)> + '_ {
        self.banks
            .iter()
            .filter(|(_, b)| b.is_frozen())
            .map(|(&k, b)| (k, b.clone_without_scheduler()))
    }

    /// Slots of banks that are neither frozen nor cancelled.
    pub fn active_bank_slots(&self) -> impl Iterator<Item = Slot> + '_ {
        self.banks
            .iter()
            .filter(|(_, bank)| !bank.is_frozen() && !bank.is_replay_cancel_requested())
            .map(|(slot, _)| *slot)
    }

    pub fn get_with_scheduler(&self, bank_slot: Slot) -> Option<BankWithScheduler> {
        self.banks.get(&bank_slot).map(|b| b.clone_with_scheduler())
    }

    pub fn get(&self, bank_slot: Slot) -> Option<Arc<Bank>> {
        self.get_with_scheduler(bank_slot)
            .map(|b| b.clone_without_scheduler())
    }

    pub fn get_with_checked_hash(
        &self,
        (bank_slot, expected_hash): (Slot, Hash),
    ) -> Option<Arc<Bank>> {
        let maybe_bank = self.get(bank_slot);
        if let Some(bank) = &maybe_bank {
            assert_eq!(bank.hash(), expected_hash);
        }
        maybe_bank
    }

    pub fn bank_hash(&self, slot: Slot) -> Option<Hash> {
        self.get(slot).map(|bank| bank.hash())
    }

    pub fn block_id(&self, slot: Slot) -> Option<BlockId> {
        self.get(slot).and_then(|bank| bank.block_id())
    }

    pub fn is_frozen(&self, slot: Slot) -> bool {
        self.get(slot).map(|bank| bank.is_frozen()).unwrap_or(false)
    }

    pub fn sharable_banks(&self) -> SharableBanks {
        self.sharable_banks.clone()
    }

    pub fn root_bank(&self) -> Arc<Bank> {
        self.sharable_banks.root()
    }

    /// Returns only a locally rooted bank, including recently pruned ancestors
    /// while AccountsDb still retains their account versions.
    pub fn get_rooted_bank(&self, slot: Slot) -> Option<Arc<Bank>> {
        if slot == self.root {
            Some(self.root_bank())
        } else {
            self.recent_roots.get(&slot).cloned()
        }
    }

    pub fn install_scheduler_pool(&mut self, pool: InstalledSchedulerPoolArc) {
        info!("Installed new scheduler_pool into bank_forks: {pool:?}");
        pool.register_session_completion_notifier(self.session_completion_sender.clone());
        assert!(
            self.scheduler_pool.replace(pool).is_none(),
            "Reinstalling scheduler pool isn't supported"
        );
    }

    /// Returns a receiver which is woken whenever a bank's scheduler session may have ended, i.e.
    /// a previously pending [`BankWithScheduler::poll_scheduler_session_ending`] may now be ready.
    ///
    /// Notifications are coalesced and not associated with any particular bank. All clones share
    /// one queue, so there should be a single consumer (replay); otherwise notifications may be
    /// stolen.
    pub fn session_completion_receiver(&self) -> Receiver<()> {
        self.session_completion_receiver.clone()
    }

    pub fn insert(&mut self, bank: Bank) -> BankWithScheduler {
        self.insert_with_scheduling_mode(SchedulingMode::BlockVerification, bank)
    }

    pub fn insert_with_scheduling_mode(
        &mut self,
        mode: SchedulingMode,
        bank: Bank,
    ) -> BankWithScheduler {
        let bank = Arc::new(bank);
        let bank = if let Some(scheduler_pool) = &self.scheduler_pool {
            Self::install_scheduler_into_bank(scheduler_pool, mode, bank)
        } else {
            BankWithScheduler::new_without_scheduler(bank)
        };
        let prev = self.banks.insert(bank.slot(), bank.clone_with_scheduler());
        assert!(prev.is_none());
        let slot = bank.slot();
        self.descendants.entry(slot).or_default();
        for parent in bank.proper_ancestors() {
            self.descendants.entry(parent).or_default().insert(slot);
        }

        // Update sharable working bank and cached slot.
        self.working_slot = self.find_highest_slot();
        self.sharable_banks.working_bank.store(self.working_bank());

        bank
    }

    fn install_scheduler_into_bank(
        scheduler_pool: &InstalledSchedulerPoolArc,
        mode: SchedulingMode,
        bank: Arc<Bank>,
    ) -> BankWithScheduler {
        let context = SchedulingContext::new(bank.clone());
        let Some(scheduler) = scheduler_pool.take_scheduler(context) else {
            return BankWithScheduler::new_without_scheduler(bank);
        };
        let bank_with_scheduler = BankWithScheduler::new(bank, Some(scheduler));
        // Skip registering for block production. Both the tvu main loop in the replay stage
        // and PohRecorder don't support _concurrent block production_ at all. It's strongly
        // assumed that block is produced in singleton way and it's actually desired, while
        // ignoring the opportunity cost of (hopefully rare!) fork switching...
        if matches!(mode, SchedulingMode::BlockVerification) {
            scheduler_pool.register_timeout_listener(bank_with_scheduler.create_timeout_listener());
        }
        bank_with_scheduler
    }

    pub fn remove(&mut self, slot: Slot) -> Option<BankWithScheduler> {
        let bank = self.banks.remove(&slot)?;
        for parent in bank.proper_ancestors() {
            let Entry::Occupied(mut entry) = self.descendants.entry(parent) else {
                panic!("this should not happen!");
            };
            entry.get_mut().remove(&slot);
            if entry.get().is_empty() && !self.banks.contains_key(&parent) {
                entry.remove_entry();
            }
        }
        let Entry::Occupied(entry) = self.descendants.entry(slot) else {
            panic!("this should not happen!");
        };
        if entry.get().is_empty() {
            entry.remove_entry();
        }

        // Update sharable working bank and cached slot.
        // The previous working bank (highest slot) may have been removed.
        self.working_slot = self.find_highest_slot();
        self.sharable_banks.working_bank.store(self.working_bank());

        Some(bank)
    }

    pub fn highest_frozen_bank(&self) -> Option<Arc<Bank>> {
        self.banks
            .values()
            .filter_map(|bank| {
                if bank.is_frozen() {
                    Some(bank.slot())
                } else {
                    None
                }
            })
            .max()
            .and_then(|slot| self.get(slot))
    }

    pub fn highest_slot(&self) -> Slot {
        self.working_slot
    }

    fn find_highest_slot(&self) -> Slot {
        self.banks.values().map(|bank| bank.slot()).max().unwrap()
    }

    pub fn working_bank(&self) -> Arc<Bank> {
        self.banks[&self.highest_slot()].clone_without_scheduler()
    }

    pub fn working_bank_with_scheduler(&self) -> BankWithScheduler {
        self.banks[&self.highest_slot()].clone_with_scheduler()
    }

    /// Clears associated banks from BankForks.
    pub fn dump_slots<'a, I>(
        &mut self,
        slots: I,
        write_bank_hash_details: bool,
    ) -> (Vec<(Slot, BankId)>, Vec<BankWithScheduler>)
    where
        I: Iterator<Item = &'a Slot>,
    {
        slots
            .map(|slot| {
                // Clear the banks from BankForks
                let bank = self
                    .remove(*slot)
                    .expect("BankForks should not have been purged yet");
                if write_bank_hash_details {
                    bank_hash_details::write_bank_hash_details_file(&bank)
                        .map_err(|err| {
                            warn!("Unable to write bank hash details file: {err}");
                        })
                        .ok();
                }
                ((*slot, bank.bank_id()), bank)
            })
            .unzip()
    }

    /// Clears a bank from bank forks. Panics if the bank is not present in bank forks.
    ///
    /// Callers must quiesce any scheduler for this bank before calling this
    /// method. ReplayStage does that outside the `BankForks` write lock before
    /// servicing clear-bank controller commands.
    pub fn clear_bank(&mut self, slot: Slot, write_bank_hash_details: bool) {
        let (slots_to_purge, removed_banks) =
            self.dump_slots(std::iter::once(&slot), write_bank_hash_details);

        let root_bank = self.root_bank();

        root_bank.mark_banks_removed(&slots_to_purge);
        drop(removed_banks);

        for (slot, _) in slots_to_purge {
            root_bank.clear_slot_signatures(slot);
            root_bank.prune_program_cache_by_deployment_slot(slot);
        }
    }

    fn do_set_root_return_metrics(
        &mut self,
        root: Slot,
        snapshot_controller: Option<&SnapshotController>,
        highest_super_majority_root: Option<Slot>,
    ) -> (Vec<BankWithScheduler>, SetRootMetrics) {
        let old_epoch = self.sharable_banks.root().epoch();

        let root_bank = &self
            .get(root)
            .expect("root bank didn't exist in bank_forks");

        self.root = root;
        self.sharable_banks.root_bank.store(Arc::clone(root_bank));

        let new_epoch = root_bank.epoch();
        if old_epoch != new_epoch {
            info!(
                "Root entering epoch: {new_epoch}, next_epoch_start_slot: {}, epoch_stakes: {:#?}",
                root_bank
                    .epoch_schedule()
                    .get_first_slot_in_epoch(new_epoch + 1),
                root_bank
                    .epoch_stakes(new_epoch)
                    .unwrap()
                    .node_id_to_vote_accounts()
            );
            // Now we have rooted a bank in a new epoch, there are no needs to
            // keep the epoch rewards cache for current epoch any longer.
            info!(
                "Clearing epoch rewards cache for epoch {old_epoch} after setting root to slot \
                 {root}"
            );
            root_bank.clear_epoch_rewards_cache();

            // If we have rooted a block in the new epoch since Alpenglow has been activated, advance MigrationStatus
            if self.migration_status.is_alpenglow_enabled()
                && !self.migration_status.is_full_alpenglow_epoch()
            {
                self.migration_status.alpenglow_rooted_new_epoch(new_epoch);
            }
        }
        let root_tx_count = root_bank
            .parents_iter()
            .last()
            .map(|bank| bank.transaction_count())
            .unwrap_or(0);
        // Calculate the accounts hash at a fixed interval
        let mut banks = vec![root_bank];
        let parents = root_bank.parents();
        if root_bank
            .pq_finalization_activation_slot()
            .is_some_and(|activation| root >= activation)
        {
            let oldest = root.saturating_sub(ROOTED_SLOTS_TO_KEEP_IN_CACHE);
            self.recent_roots.retain(|slot, _| *slot >= oldest);
            for bank in parents.iter().take_while(|bank| bank.slot() >= oldest) {
                self.recent_roots.insert(bank.slot(), Arc::clone(bank));
            }
        }
        banks.extend(parents.iter());
        let total_parent_banks = banks.len();
        let (is_root_bank_squashed, mut squash_timing, total_snapshot_ms) =
            if let Some(snapshot_controller) = snapshot_controller {
                snapshot_controller.handle_new_roots(root, &banks)
            } else {
                (false, SquashTiming::default(), 0)
            };

        if !is_root_bank_squashed {
            squash_timing += root_bank.squash();
        }
        let new_tx_count = root_bank.transaction_count();
        let accounts_data_len = root_bank.load_accounts_data_size() as i64;
        let mut prune_time = Measure::start("set_root::prune");
        let (removed_banks, prune_slots_ms, prune_remove_ms) =
            self.prune_non_rooted(root, highest_super_majority_root);
        prune_time.stop();
        let dropped_banks_len = removed_banks.len();

        let mut drop_parent_banks_time = Measure::start("set_root::drop_banks");
        drop(parents);
        drop_parent_banks_time.stop();

        (
            removed_banks,
            SetRootMetrics {
                timings: SetRootTimings {
                    total_squash_time: squash_timing,
                    total_snapshot_ms: total_snapshot_ms as i64,
                    prune_non_rooted_ms: prune_time.as_ms() as i64,
                    drop_parent_banks_ms: drop_parent_banks_time.as_ms() as i64,
                    prune_slots_ms: prune_slots_ms as i64,
                    prune_remove_ms: prune_remove_ms as i64,
                },
                total_parent_banks: total_parent_banks as i64,
                tx_count: (new_tx_count - root_tx_count) as i64,
                dropped_banks_len: dropped_banks_len as i64,
                accounts_data_len,
            },
        )
    }

    pub fn root_program_cache(&self, root: Slot) {
        if let Some(root_bank) = self.banks.get(&root) {
            root_bank.root_program_cache(self);
        }
    }

    pub fn set_root(
        &mut self,
        root: Slot,
        snapshot_controller: Option<&SnapshotController>,
        highest_super_majority_root: Option<Slot>,
    ) -> Vec<BankWithScheduler> {
        let program_cache_prune_start = Instant::now();
        let set_root_start = Instant::now();
        let (removed_banks, set_root_metrics) =
            self.do_set_root_return_metrics(root, snapshot_controller, highest_super_majority_root);

        datapoint_info!(
            "bank-forks_set_root",
            (
                "elapsed_ms",
                set_root_start.elapsed().as_millis() as usize,
                i64
            ),
            ("slot", root, i64),
            (
                "total_parent_banks",
                set_root_metrics.total_parent_banks,
                i64
            ),
            ("total_banks", self.banks.len(), i64),
            (
                "total_squash_cache_ms",
                set_root_metrics.timings.total_squash_time.squash_cache_ms,
                i64
            ),
            (
                "total_squash_accounts_ms",
                set_root_metrics
                    .timings
                    .total_squash_time
                    .squash_accounts_ms,
                i64
            ),
            (
                "total_squash_accounts_cache_ms",
                set_root_metrics
                    .timings
                    .total_squash_time
                    .squash_accounts_cache_ms,
                i64
            ),
            (
                "total_snapshot_ms",
                set_root_metrics.timings.total_snapshot_ms,
                i64
            ),
            ("tx_count", set_root_metrics.tx_count, i64),
            (
                "prune_non_rooted_ms",
                set_root_metrics.timings.prune_non_rooted_ms,
                i64
            ),
            (
                "drop_parent_banks_ms",
                set_root_metrics.timings.drop_parent_banks_ms,
                i64
            ),
            (
                "prune_slots_ms",
                set_root_metrics.timings.prune_slots_ms,
                i64
            ),
            (
                "prune_remove_ms",
                set_root_metrics.timings.prune_remove_ms,
                i64
            ),
            (
                "program_cache_prune_ms",
                program_cache_prune_start.elapsed().as_millis() as i64,
                i64
            ),
            ("dropped_banks_len", set_root_metrics.dropped_banks_len, i64),
            ("accounts_data_len", set_root_metrics.accounts_data_len, i64),
        );
        removed_banks
    }

    pub fn root(&self) -> Slot {
        self.root
    }

    /// After setting a new root, prune the banks that are no longer on rooted paths
    ///
    /// Given the following banks and slots...
    ///
    /// ```text
    /// slot 6                   * (G)
    ///                         /
    /// slot 5        (F)  *   /
    ///                    |  /
    /// slot 4    (E) *    | /
    ///               |    |/
    /// slot 3        |    * (D) <-- root, from set_root()
    ///               |    |
    /// slot 2    (C) *    |
    ///                \   |
    /// slot 1          \  * (B)
    ///                  \ |
    /// slot 0             * (A)  <-- highest confirmed root [1]
    /// ```
    ///
    /// ...where (D) is set as root, clean up (C) and (E), since they are not rooted.
    ///
    /// (A) is kept because it is greater-than-or-equal-to the highest confirmed root, and (D) is
    ///     one of its descendants
    /// (B) is kept for the same reason as (A)
    /// (C) is pruned since it is a lower slot than (D), but (D) is _not_ one of its descendants
    /// (D) is kept since it is the root
    /// (E) is pruned since it is not a descendant of (D)
    /// (F) is kept since it is a descendant of (D)
    /// (G) is kept for the same reason as (F)
    ///
    /// and in table form...
    ///
    /// ```text
    ///       |          |  is root a  | is a descendant ||
    ///  slot | is root? | descendant? |    of root?     || keep?
    /// ------+----------+-------------+-----------------++-------
    ///   (A) |     N    |      Y      |        N        ||   Y
    ///   (B) |     N    |      Y      |        N        ||   Y
    ///   (C) |     N    |      N      |        N        ||   N
    ///   (D) |     Y    |      N      |        N        ||   Y
    ///   (E) |     N    |      N      |        N        ||   N
    ///   (F) |     N    |      N      |        Y        ||   Y
    ///   (G) |     N    |      N      |        Y        ||   Y
    /// ```
    ///
    /// [1] RPC has the concept of commitment level, which is based on the highest confirmed root,
    /// i.e. the cluster-confirmed root.  This commitment is stronger than the local node's root.
    /// So (A) and (B) are kept to facilitate RPC at different commitment levels.  Everything below
    /// the highest confirmed root can be pruned.
    fn prune_non_rooted(
        &mut self,
        root: Slot,
        highest_super_majority_root: Option<Slot>,
    ) -> (Vec<BankWithScheduler>, u64, u64) {
        // We want to collect timing separately, and the 2nd collect requires
        // a unique borrow to self which is already borrowed by self.banks
        let mut prune_slots_time = Measure::start("prune_slots");
        let prune_slots: Vec<_> = self
            .get_non_rooted(root, highest_super_majority_root)
            .collect();
        prune_slots_time.stop();

        let mut prune_remove_time = Measure::start("prune_slots");
        let removed_banks = prune_slots
            .into_iter()
            .filter_map(|slot| self.remove(slot))
            .collect();
        prune_remove_time.stop();

        (
            removed_banks,
            prune_slots_time.as_ms(),
            prune_remove_time.as_ms(),
        )
    }

    pub fn get_non_rooted(
        &self,
        root: Slot,
        highest_super_majority_root: Option<Slot>,
    ) -> impl Iterator<Item = Slot> + '_ {
        let highest_super_majority_root = highest_super_majority_root.unwrap_or(root);
        self.banks.keys().copied().filter(move |slot| {
            let keep = *slot == root
                || self.descendants[&root].contains(slot)
                || (*slot < root
                    && *slot >= highest_super_majority_root
                    && self.descendants[slot].contains(&root));
            !keep
        })
    }
}

impl ForkGraph for BankForks {
    fn relationship(&self, a: Slot, b: Slot) -> BlockRelation {
        let known_slot_range = self.root()..=self.highest_slot();
        if known_slot_range.contains(&a) && known_slot_range.contains(&b) {
            {
                (a == b)
                    .then_some(BlockRelation::Equal)
                    .or_else(|| {
                        self.banks.get(&b).and_then(|bank| {
                            bank.ancestors
                                .contains_key(&a)
                                .then_some(BlockRelation::Ancestor)
                        })
                    })
                    .or_else(|| {
                        self.descendants.get(&b).and_then(|slots| {
                            slots.contains(&a).then_some(BlockRelation::Descendant)
                        })
                    })
                    .unwrap_or(BlockRelation::Unrelated)
            }
        } else {
            BlockRelation::Unknown
        }
    }
}

impl Drop for BankForks {
    fn drop(&mut self) {
        info!("BankForks::drop(): started...");
        self.banks.clear();

        if let Some(scheduler_pool) = self.scheduler_pool.take() {
            scheduler_pool.uninstalled_from_bank_forks();
        }
        info!("BankForks::drop(): ...finished");
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            bank::test_utils::update_vote_account_timestamp,
            block_component_processor::vote_reward::epoch_inflation_account_state::EpochInflationAccountState,
            genesis_utils::{
                GenesisConfigInfo, create_genesis_config, create_genesis_config_with_leader,
                create_genesis_config_with_tower_leader,
            },
            installed_scheduler_pool::{
                InstalledScheduler, ResultWithTimings, ScheduleResult, SchedulerId,
                UninstalledScheduler, UninstalledSchedulerBox, initialized_result_with_timings,
            },
        },
        agave_feature_set::FeatureSet,
        agave_transaction_view::resolved_transaction_view::ResolvedTransactionView,
        agave_votor_messages::{
            certificate::{CertSignature, GenesisCert},
            consensus_message::Block,
            migration::{GENESIS_CERTIFICATE_ACCOUNT, MIGRATION_SLOT_OFFSET},
            wire::{WireBlockCertMessage, WireCertSignature},
        },
        crossbeam_channel::{Receiver, Sender, bounded},
        solana_account::{Account, AccountSharedData},
        solana_bls_signatures::{BLS_SIGNATURE_AFFINE_SIZE, Signature as BLSSignature},
        solana_clock::UnixTimestamp,
        solana_epoch_schedule::EpochSchedule,
        solana_keypair::Keypair,
        solana_leader_schedule::SlotLeader,
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_runtime_transaction::runtime_transaction::RuntimeTransaction,
        solana_sdk_ids::system_program,
        solana_signer::Signer,
        solana_transaction_error::TransactionError,
        solana_unified_scheduler_logic::OrderedTaskId,
        solana_vote_program::vote_state::BlockTimestamp,
        std::{assert_matches, fmt::Debug, thread, time::Duration},
    };

    struct BlockingScheduler {
        context: SchedulingContext,
        wait_started_sender: Sender<()>,
        release_receiver: Receiver<()>,
    }

    impl Debug for BlockingScheduler {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("BlockingScheduler")
                .field("slot", &self.context.slot())
                .finish_non_exhaustive()
        }
    }

    impl InstalledScheduler for BlockingScheduler {
        fn id(&self) -> SchedulerId {
            1
        }

        fn context(&self) -> &SchedulingContext {
            &self.context
        }

        fn schedule_execution(
            &self,
            _transaction: RuntimeTransaction<ResolvedTransactionView<bytes::Bytes>>,
            _task_id: OrderedTaskId,
        ) -> ScheduleResult {
            Ok(())
        }

        fn recover_error_after_abort(&mut self) -> TransactionError {
            unreachable!("blocking test scheduler never aborts")
        }

        fn wait_for_termination(
            self: Box<Self>,
            is_dropped: bool,
        ) -> (ResultWithTimings, UninstalledSchedulerBox) {
            assert!(!is_dropped);
            self.wait_started_sender.send(()).unwrap();
            self.release_receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            (
                initialized_result_with_timings(),
                Box::new(NoopUninstalledScheduler),
            )
        }

        fn pause_for_recent_blockhash(&mut self) {}

        fn request_session_ending(&self) {
            unimplemented!()
        }

        fn is_session_ended(&self) -> bool {
            unimplemented!()
        }

        fn unpause_after_taken(&self) {}
    }

    #[derive(Debug)]
    struct NoopUninstalledScheduler;

    impl UninstalledScheduler for NoopUninstalledScheduler {
        fn return_to_pool(self: Box<Self>) {}
    }

    // This test verifies that BankForks::new_rw_arc() doesn't create a reference cycle, i.e. the
    // returned Arc holds the only strong reference.
    #[test]
    fn test_bank_forks_new_rw_arc_memory_leak() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        assert_eq!(Arc::strong_count(&bank_forks), 1);
    }

    #[test]
    fn test_bank_forks_new() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap()[0].clone();
        let child_bank = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        child_bank.register_default_tick_for_test();
        bank_forks.write().unwrap().insert(child_bank);
        let bank_forks = bank_forks.read().unwrap();
        assert_eq!(bank_forks[1u64].tick_height(), 1);
        assert_eq!(bank_forks.working_bank().tick_height(), 1);
    }

    #[test]
    fn test_clear_bank_after_scheduler_wait() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let root_bank = bank_forks.read().unwrap()[0].clone();
        let child_bank = Arc::new(Bank::new_from_parent(root_bank, SlotLeader::default(), 1));
        let (wait_started_sender, wait_started_receiver) = bounded(1);
        let (release_sender, release_receiver) = bounded(1);

        let bank_with_scheduler = BankWithScheduler::new(
            child_bank.clone(),
            Some(Box::new(BlockingScheduler {
                context: SchedulingContext::new(child_bank.clone()),
                wait_started_sender,
                release_receiver,
            })),
        );
        let account_key = Keypair::new().pubkey();
        child_bank.store_account(
            &account_key,
            &AccountSharedData::empty(42, &system_program::ID),
        );
        assert!(child_bank.get_account(&account_key).is_some());

        {
            let mut bank_forks = bank_forks.write().unwrap();
            assert!(bank_forks.banks.insert(1, bank_with_scheduler).is_none());
            bank_forks.descendants.entry(1).or_default();
            for parent in child_bank.proper_ancestors() {
                bank_forks.descendants.entry(parent).or_default().insert(1);
            }
            bank_forks.working_slot = 1;
            bank_forks
                .sharable_banks
                .working_bank
                .store(child_bank.clone());
        }

        let clear_bank_forks = bank_forks.clone();
        let (finish_done_sender, finish_done_receiver) = bounded(1);
        let finish_thread = thread::spawn(move || {
            let bank_to_clear = clear_bank_forks
                .read()
                .unwrap()
                .get_with_scheduler(1)
                .unwrap();
            let _ = bank_to_clear.wait_for_completed_scheduler();
            clear_bank_forks.write().unwrap().clear_bank(1, false);
            finish_done_sender.send(()).unwrap();
        });

        wait_started_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(
            finish_done_receiver
                .recv_timeout(Duration::from_millis(50))
                .is_err()
        );

        // The scheduler drain is blocked, but `BankForks` readers must not be.
        assert!(bank_forks.read().unwrap().get(0).is_some());
        // The removed bank's account state must also remain available until
        // the scheduler workers are done using it.
        assert!(child_bank.get_account(&account_key).is_some());

        release_sender.send(()).unwrap();
        finish_thread.join().unwrap();
        finish_done_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        // A removed bank's write cache stays until the bank drops
        assert!(child_bank.get_account(&account_key).is_some());
    }

    fn make_root_bank_for_migration_status_test(
        root_slot: Slot,
        ff_activation_slot: Option<Slot>,
        genesis_cert: Option<GenesisCert>,
    ) -> Bank {
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_genesis_config_with_tower_leader(10_000, &Pubkey::new_unique(), 0);
        genesis_config.epoch_schedule = EpochSchedule::new(32);

        if let Some(genesis_cert) = genesis_cert {
            let cert = WireBlockCertMessage {
                block: genesis_cert.block,
                signature: WireCertSignature {
                    signature: genesis_cert.signature.signature,
                    bitmap: genesis_cert.signature.bitmap,
                },
            };
            let cert_data = wincode::serialize(&cert).unwrap();
            let lamports = Rent::default().minimum_balance(cert_data.len());
            let cert_account = Account::new_with_data(lamports, cert_data, &system_program::ID);
            genesis_config
                .accounts
                .insert(*GENESIS_CERTIFICATE_ACCOUNT, cert_account);
            EpochInflationAccountState::insert_into_genesis_config(&mut genesis_config);
        }

        let mut feature_set = FeatureSet::default();
        if let Some(ff_activation_slot) = ff_activation_slot {
            feature_set.activate(&agave_feature_set::alpenglow::id(), ff_activation_slot);
        }
        let feature_set = Arc::new(feature_set);

        let mut root_bank = if root_slot == 0 {
            Bank::new_for_tests(&genesis_config)
        } else {
            let mut bank0 = Bank::new_for_tests(&genesis_config);
            bank0.feature_set = feature_set.clone();
            let bank_forks = BankForks::new_rw_arc(bank0);
            let bank0 = bank_forks.read().unwrap()[0].clone();
            bank0.freeze();
            Bank::new_from_parent(bank0, SlotLeader::default(), root_slot)
        };
        root_bank.feature_set = feature_set;

        root_bank.squash();

        root_bank
    }

    #[test]
    fn test_initialize_migration_status() {
        let ff_activation_slot = 5;
        let genesis_cert = GenesisCert {
            block: Block::new_unique(1),
            signature: CertSignature {
                signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
                bitmap: vec![],
            },
        };

        let root_bank = make_root_bank_for_migration_status_test(0, None, None);
        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_pre_feature_activation());

        let root_bank = make_root_bank_for_migration_status_test(0, Some(ff_activation_slot), None);
        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_in_migration());
        assert_eq!(
            migration_status.migration_slot(),
            Some(ff_activation_slot + MIGRATION_SLOT_OFFSET)
        );

        let root_bank = make_root_bank_for_migration_status_test(
            10,
            Some(ff_activation_slot),
            Some(genesis_cert.clone()),
        );
        assert_eq!(
            root_bank.get_alpenglow_genesis_certificate().unwrap(),
            genesis_cert.clone()
        );
        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_alpenglow_enabled());
        assert!(!migration_status.is_full_alpenglow_epoch());

        let root_bank = make_root_bank_for_migration_status_test(
            ff_activation_slot + MIGRATION_SLOT_OFFSET,
            Some(ff_activation_slot),
            Some(genesis_cert.clone()),
        );
        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_alpenglow_enabled());
        assert!(!migration_status.is_full_alpenglow_epoch());

        let root_bank = make_root_bank_for_migration_status_test(
            64,
            Some(ff_activation_slot),
            Some(genesis_cert),
        );
        assert!(root_bank.get_alpenglow_genesis_certificate().is_some());
        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_alpenglow_enabled());
        assert!(migration_status.is_full_alpenglow_epoch());
    }

    /// The offchain address at which the genesis certificate will be stored is known in advance
    /// Make sure that if someone prefunds this address, there is no change to behavior
    #[test]
    fn test_initialize_migration_status_genesis_acct_prefunded() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_tower_leader(10_000, &Pubkey::new_unique(), 0);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let root_bank = bank_forks.read().unwrap().root_bank();

        let prefund_lamports = 100;
        root_bank
            .transfer(
                prefund_lamports,
                &mint_keypair,
                &GENESIS_CERTIFICATE_ACCOUNT,
            )
            .unwrap();

        assert!(
            root_bank
                .get_account(&GENESIS_CERTIFICATE_ACCOUNT)
                .is_some()
        );
        assert_eq!(
            root_bank.get_balance(&GENESIS_CERTIFICATE_ACCOUNT),
            prefund_lamports,
        );

        let migration_status = BankForks::initialize_migration_status(&root_bank);
        assert!(migration_status.is_pre_feature_activation());
        assert!(!migration_status.is_in_migration());
        assert_eq!(migration_status.migration_slot(), None);

        // Migration can still succeed
        let mut bank = Bank::new_from_parent(root_bank, SlotLeader::default(), 10);
        let genesis_cert = GenesisCert {
            block: Block::new_unique(1),
            signature: CertSignature {
                signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
                bitmap: vec![],
            },
        };
        bank.activate_feature(&agave_feature_set::alpenglow::id());
        bank.set_alpenglow_genesis_certificate(&genesis_cert);

        let migration_status = BankForks::initialize_migration_status(&bank);
        assert!(migration_status.is_alpenglow_enabled());
    }

    #[test]
    fn test_bank_forks_descendants() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap()[0].clone();
        let bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank2 = Bank::new_from_parent(bank0, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);
        let bank_forks = bank_forks.read().unwrap();
        let descendants = bank_forks.descendants();
        let children: HashSet<u64> = [1u64, 2u64].iter().copied().collect();
        assert_eq!(children, *descendants.get(&0).unwrap());
        assert!(descendants[&1].is_empty());
        assert!(descendants[&2].is_empty());
    }

    #[test]
    fn test_bank_forks_slots_to_clear() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);

        extend_bank_forks(
            bank_forks.clone(),
            &[(0, 1), (1, 2), (1, 3), (2, 4), (0, 5)],
        );

        let slots = |slots: &[Slot]| {
            let (slots_to_purge, banks_to_clear) = bank_forks
                .read()
                .unwrap()
                .slots_to_clear(slots.iter().copied());
            let bank_slots_to_clear = banks_to_clear
                .iter()
                .map(|bank| bank.slot())
                .collect::<BTreeSet<_>>();
            assert_eq!(banks_to_clear.len(), bank_slots_to_clear.len());
            (slots_to_purge, bank_slots_to_clear)
        };
        assert_eq!(
            slots(&[2]),
            ([2, 4].into_iter().collect(), [2, 4].into_iter().collect())
        );
        assert_eq!(
            slots(&[1]),
            (
                [1, 2, 3, 4].into_iter().collect(),
                [1, 2, 3, 4].into_iter().collect(),
            )
        );
        assert_eq!(
            slots(&[0]),
            (BTreeSet::<Slot>::new(), BTreeSet::<Slot>::new())
        );
        assert_eq!(
            slots(&[6]),
            ([6].into_iter().collect(), BTreeSet::<Slot>::new())
        );
        assert_eq!(
            slots(&[1, 2, 2, 3]),
            (
                [1, 2, 3, 4].into_iter().collect(),
                [1, 2, 3, 4].into_iter().collect(),
            )
        );
    }

    #[test]
    fn test_bank_forks_ancestors() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap()[0].clone();
        let bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank2 = Bank::new_from_parent(bank0, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);
        let bank_forks = bank_forks.read().unwrap();
        let ancestors = bank_forks.ancestors();
        assert!(ancestors[&0].is_empty());
        let parents: Vec<u64> = ancestors[&1].iter().cloned().collect();
        assert_eq!(parents, vec![0]);
        let parents: Vec<u64> = ancestors[&2].iter().cloned().collect();
        assert_eq!(parents, vec![0]);
    }

    #[test]
    fn test_bank_forks_frozen_banks() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap()[0].clone();
        let child_bank = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(child_bank);

        let frozen_slots: HashSet<Slot> = bank_forks
            .read()
            .unwrap()
            .frozen_banks()
            .map(|(slot, _bank)| slot)
            .collect();
        assert!(frozen_slots.contains(&0));
        assert!(!frozen_slots.contains(&1));
    }

    #[test]
    fn test_bank_forks_active_banks() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap()[0].clone();
        let child_bank = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(child_bank);
        assert_eq!(
            bank_forks
                .read()
                .unwrap()
                .active_bank_slots()
                .collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn test_bank_forks_different_set_root() {
        agave_logger::setup();
        let leader_keypair = Keypair::new();
        let GenesisConfigInfo {
            mut genesis_config,
            voting_keypair,
            ..
        } = create_genesis_config_with_leader(10_000, &leader_keypair.pubkey(), 1_000);
        let slots_in_epoch = 32;
        genesis_config.epoch_schedule = EpochSchedule::new(slots_in_epoch);

        let bank0 = Bank::new_for_tests(&genesis_config);
        let bank_forks0 = BankForks::new_rw_arc(bank0);
        bank_forks0.write().unwrap().set_root(0, None, None);

        let bank1 = Bank::new_for_tests(&genesis_config);
        let bank_forks1 = BankForks::new_rw_arc(bank1);

        let additional_timestamp_secs = 2;

        let num_slots = slots_in_epoch + 1; // Advance past first epoch boundary
        for slot in 1..num_slots {
            // Just after the epoch boundary, timestamp a vote that will shift
            // Clock::unix_timestamp from Bank::unix_timestamp_from_genesis()
            let update_timestamp_case = slot == slots_in_epoch;

            let child1 = Bank::new_from_parent(
                bank_forks0.read().unwrap()[slot - 1].clone(),
                SlotLeader::default(),
                slot,
            );
            let child2 = Bank::new_from_parent(
                bank_forks1.read().unwrap()[slot - 1].clone(),
                SlotLeader::default(),
                slot,
            );

            if update_timestamp_case {
                for child in &[&child1, &child2] {
                    let recent_timestamp: UnixTimestamp = child.unix_timestamp_from_genesis();
                    update_vote_account_timestamp(
                        BlockTimestamp {
                            slot: child.slot(),
                            timestamp: recent_timestamp + additional_timestamp_secs,
                        },
                        child,
                        &voting_keypair.pubkey(),
                    );
                }
            }

            // Set root in bank_forks0 to truncate the ancestor history
            let mut bf0 = bank_forks0.write().unwrap();
            bf0.insert(child1);
            bf0.set_root(slot, None, None);
            drop(bf0);

            // Don't set root in bank_forks1 to keep the ancestor history
            bank_forks1.write().unwrap().insert(child2);
        }
        let child1 = bank_forks0.read().unwrap().working_bank();
        let child2 = bank_forks1.read().unwrap().working_bank();

        child1.freeze();
        child2.freeze();

        info!("child0.ancestors: {:?}", child1.ancestors);
        info!("child1.ancestors: {:?}", child2.ancestors);
        assert_eq!(child1.hash(), child2.hash());
    }

    fn make_hash_map(data: Vec<(Slot, Vec<Slot>)>) -> HashMap<Slot, HashSet<Slot>> {
        data.into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect()
    }

    fn extend_bank_forks(bank_forks: Arc<RwLock<BankForks>>, parent_child_pairs: &[(Slot, Slot)]) {
        for (parent, child) in parent_child_pairs.iter() {
            let parent: Arc<Bank> = bank_forks.read().unwrap().banks[parent].clone();
            let child_bank = Bank::new_from_parent(parent, SlotLeader::default(), *child);
            bank_forks.write().unwrap().insert(child_bank);
        }
    }

    #[test]
    fn test_pq_recent_roots_do_not_retain_orphans_or_expired_state() {
        let genesis = create_genesis_config(10_000);
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
        extend_bank_forks(forks.clone(), &[(0, 1), (1, 2), (0, 3)]);
        {
            let mut forks = forks.write().unwrap();
            let bank = forks.get(1).unwrap();
            assert!(forks.get_rooted_bank(1).is_none());
            forks.set_root(2, None, None);
            assert!(forks.get(1).is_none());
            assert_eq!(forks.get_rooted_bank(1).unwrap().bank_id(), bank.bank_id());
            assert!(forks.get_rooted_bank(3).is_none());
        }
        let next_root = 2 + ROOTED_SLOTS_TO_KEEP_IN_CACHE;
        extend_bank_forks(forks.clone(), &[(2, next_root)]);
        let mut forks = forks.write().unwrap();
        forks.set_root(next_root, None, None);
        assert!(forks.get_rooted_bank(1).is_none());
        assert!(forks.get_rooted_bank(2).is_some());
        assert_eq!(forks.get_rooted_bank(next_root).unwrap().slot(), next_root);
    }

    #[test]
    fn test_bank_forks_with_set_root() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);

        let parent_child_pairs = vec![(0, 1), (1, 2), (0, 3), (3, 4)];
        extend_bank_forks(bank_forks.clone(), &parent_child_pairs);

        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![
                (0, vec![]),
                (1, vec![0]),
                (2, vec![0, 1]),
                (3, vec![0]),
                (4, vec![0, 3]),
            ])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![
                (0, vec![1, 2, 3, 4]),
                (1, vec![2]),
                (2, vec![]),
                (3, vec![4]),
                (4, vec![]),
            ])
        );
        bank_forks.write().unwrap().set_root(
            2,    // root
            None, // snapshot_controller
            None, // highest confirmed root
        );
        bank_forks.read().unwrap().get(2).unwrap().squash();
        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![(2, vec![]),])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![(0, vec![2]), (1, vec![2]), (2, vec![]),])
        );

        let parent_child_pairs = vec![(2, 5), (5, 6)];
        extend_bank_forks(bank_forks.clone(), &parent_child_pairs);
        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![(2, vec![]), (5, vec![2]), (6, vec![2, 5])])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![
                (0, vec![2]),
                (1, vec![2]),
                (2, vec![5, 6]),
                (5, vec![6]),
                (6, vec![])
            ])
        );
    }

    #[test]
    fn test_bank_forks_with_highest_super_majority_root() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        assert_eq!(bank.slot(), 0);
        let bank_forks = BankForks::new_rw_arc(bank);

        let parent_child_pairs = vec![(0, 1), (1, 2), (0, 3), (3, 4)];
        extend_bank_forks(bank_forks.clone(), &parent_child_pairs);

        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![
                (0, vec![]),
                (1, vec![0]),
                (2, vec![0, 1]),
                (3, vec![0]),
                (4, vec![0, 3]),
            ])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![
                (0, vec![1, 2, 3, 4]),
                (1, vec![2]),
                (2, vec![]),
                (3, vec![4]),
                (4, vec![]),
            ])
        );
        bank_forks.write().unwrap().set_root(
            2,
            None,    // snapshot_controller
            Some(1), // highest confirmed root
        );
        bank_forks.read().unwrap().get(2).unwrap().squash();
        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![(1, vec![]), (2, vec![]),])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![(0, vec![1, 2]), (1, vec![2]), (2, vec![]),])
        );

        let parent_child_pairs = vec![(2, 5), (5, 6)];
        extend_bank_forks(bank_forks.clone(), &parent_child_pairs);
        assert_eq!(
            bank_forks.read().unwrap().ancestors(),
            make_hash_map(vec![
                (1, vec![]),
                (2, vec![]),
                (5, vec![2]),
                (6, vec![2, 5])
            ])
        );
        assert_eq!(
            bank_forks.read().unwrap().descendants(),
            make_hash_map(vec![
                (0, vec![1, 2]),
                (1, vec![2]),
                (2, vec![5, 6]),
                (5, vec![6]),
                (6, vec![])
            ])
        );
    }

    #[test]
    fn test_fork_graph() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);

        let parent_child_pairs = vec![
            (0, 1),
            (1, 3),
            (3, 8),
            (0, 2),
            (2, 4),
            (4, 5),
            (5, 10),
            (4, 6),
            (6, 12),
        ];
        extend_bank_forks(bank_forks.clone(), &parent_child_pairs);

        // Fork graph created for the test
        //                   0
        //                 /   \
        //                1     2
        //                |     |
        //                3     4
        //                |     | \
        //                8     5  6
        //                      |   |
        //                      10  12
        let mut bank_forks = bank_forks.write().unwrap();
        assert_matches!(bank_forks.relationship(0, 3), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(0, 10), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(0, 12), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(1, 3), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(2, 10), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(2, 12), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(4, 10), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(4, 12), BlockRelation::Ancestor);
        assert_matches!(bank_forks.relationship(6, 10), BlockRelation::Unrelated);
        assert_matches!(bank_forks.relationship(5, 12), BlockRelation::Unrelated);
        assert_matches!(bank_forks.relationship(6, 12), BlockRelation::Ancestor);

        assert_matches!(bank_forks.relationship(6, 2), BlockRelation::Descendant);
        assert_matches!(bank_forks.relationship(10, 2), BlockRelation::Descendant);
        assert_matches!(bank_forks.relationship(8, 3), BlockRelation::Descendant);
        assert_matches!(bank_forks.relationship(6, 3), BlockRelation::Unrelated);
        assert_matches!(bank_forks.relationship(12, 2), BlockRelation::Descendant);
        assert_matches!(bank_forks.relationship(12, 1), BlockRelation::Unrelated);
        assert_matches!(bank_forks.relationship(1, 2), BlockRelation::Unrelated);

        assert_matches!(bank_forks.relationship(1, 13), BlockRelation::Unknown);
        assert_matches!(bank_forks.relationship(13, 2), BlockRelation::Unknown);
        bank_forks.set_root(
            2,
            None,    // snapshot_controller
            Some(1), // highest confirmed root
        );
        assert_matches!(bank_forks.relationship(1, 2), BlockRelation::Unknown);
        assert_matches!(bank_forks.relationship(2, 0), BlockRelation::Unknown);
    }
}
