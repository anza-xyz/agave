//! Only publish proofs on the replayed, rooted chain, in contiguous epochs.
//! Never substitute the BLS root when proof collection stalls.
use {
    super::{descends_from, parent_block, persist_block},
    crate::{
        commitment::{CommitmentAggregationData, CommitmentType, update_commitment_cache},
        common::nonblocking_send,
    },
    agave_votor_messages::consensus_message::Block,
    crossbeam_channel::Sender,
    solana_clock::{Epoch, Slot},
    solana_epoch_schedule::EpochSchedule,
    solana_ledger::blockstore::Blockstore,
    solana_pubkey::Pubkey,
    solana_rpc::optimistically_confirmed_bank_tracker::{
        BankNotification, BankNotificationSenderConfig, SlotNotification, SlotNotificationSender,
    },
    solana_runtime::{bank::BankId, bank_forks::BankForks},
    std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::PathBuf,
        sync::{Arc, RwLock},
    },
};

#[derive(Default)]
struct Progress {
    // Every epoch from activation through this block has a direct proof.
    last: Option<Block>,
    // One rooted direct proof per later epoch suffices to bridge a gap.
    pending: BTreeMap<Epoch, Block>,
}

impl Progress {
    fn insert(&mut self, schedule: &EpochSchedule, block: Block) {
        if self.last.is_some_and(|last| block.slot <= last.slot) {
            return;
        }
        let entry = self
            .pending
            .entry(schedule.get_epoch(block.slot))
            .or_insert(block);
        if entry.slot < block.slot {
            *entry = block;
        }
    }

    fn next(&self, schedule: &EpochSchedule, activation: Slot) -> Option<Block> {
        let (&epoch, &block) = self.pending.first_key_value()?;
        let allowed = self.last.map_or_else(
            || schedule.get_epoch(activation),
            |last| schedule.get_epoch(last.slot).saturating_add(1),
        );
        (epoch <= allowed).then_some(block)
    }
}

pub(super) enum PqNotifier {
    // Follow the bank notification dependencies when the RPC tracker is running.
    Bank(BankNotificationSenderConfig),
    // Geyser without an RPC port has a slot observer but no bank tracker.
    Slot(SlotNotificationSender),
}

impl PqNotifier {
    fn notify(&self, identity: &Pubkey, slot: Slot, parent: Slot, id: BankId) {
        let result = match self {
            Self::Bank(config) => {
                let work = config
                    .dependency_tracker
                    .as_ref()
                    .map(|tracker| tracker.get_current_declared_work());
                nonblocking_send(
                    identity,
                    &config.sender,
                    (BankNotification::PqFinalized(slot, parent, id), work),
                    "bank_notification_sender",
                )
            }
            Self::Slot(sender) => nonblocking_send(
                identity,
                sender,
                SlotNotification::PqFinalized((slot, parent, id)),
                "pq_slot_sender",
            ),
        };
        if let Err(channel) = result {
            info!("{identity} channel {channel} disconnected");
        }
    }
}

pub(super) struct Reporter {
    bank_forks: Arc<RwLock<BankForks>>,
    blockstore: Arc<Blockstore>,
    commitment_sender: Sender<CommitmentAggregationData>,
    notifier: Option<PqNotifier>,
    path: PathBuf,
    checkpoint: Option<Block>,
    progress: Progress,
    // Peers (and our own signer) may send before replay applies the root.
    unrooted: BTreeSet<Block>,
}

impl Reporter {
    pub(super) fn new(
        bank_forks: Arc<RwLock<BankForks>>,
        blockstore: Arc<Blockstore>,
        commitment_sender: Sender<CommitmentAggregationData>,
        notifier: Option<PqNotifier>,
    ) -> Self {
        let path = blockstore.ledger_path().join("pq-finalized.bin");
        let checkpoint = match fs::read(&path) {
            Ok(data) => wincode::deserialize_exact(&data)
                .map_err(|e| error!("Invalid PQ finality checkpoint: {e}"))
                .ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                error!("Cannot load PQ finality checkpoint: {e}");
                None
            }
        };
        Self {
            bank_forks,
            blockstore,
            commitment_sender,
            notifier,
            path,
            checkpoint,
            progress: Progress::default(),
            unrooted: BTreeSet::new(),
        }
    }

    pub(super) fn add_proof(&mut self, block: Block) {
        self.unrooted.insert(block);
        if self.unrooted.len() > 1024 {
            self.unrooted.pop_first();
        }
    }

    /// The current bank ID is process-local. Historical proofs outside the
    /// bank cache can still advance the proven slot for ledger queries.
    fn rooted(&self, block: Block) -> Option<BankId> {
        if let Some(bank) = self.bank_forks.read().unwrap().get_rooted_bank(block.slot) {
            return (bank.is_frozen() && bank.block_id() == Some(block.block_id))
                .then_some(bank.bank_id());
        }
        (self.blockstore.is_root(block.slot)
            && self.blockstore.get_block_id(block.slot).ok()?? == block.block_id.to_hash())
        .then_some(BankId::default())
    }

    /// After verifying the parent links to the previous proof, notify each
    /// newly covered bank in order. Never invent a bank id for a pruned slot.
    fn notify_banks(&self, identity: &Pubkey, block: Block) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        let mut chain = Vec::new();
        {
            let forks = self.bank_forks.read().unwrap();
            let mut slot = block.slot;
            while let Some(bank) = forks.get_rooted_bank(slot) {
                let parent = bank.parent_slot();
                chain.push((slot, parent, bank.bank_id()));
                if self.progress.last.is_none_or(|last| parent <= last.slot) || parent >= slot {
                    break;
                }
                slot = parent;
            }
        }
        for (slot, parent, id) in chain.into_iter().rev() {
            notifier.notify(identity, slot, parent, id);
        }
    }

    /// Return only a newly observed direct proof, never a restored checkpoint,
    /// for recovery of a validator which lost its signing history.
    pub(super) fn advance(&mut self, identity: &Pubkey) -> Option<Block> {
        if self.unrooted.is_empty() && self.checkpoint.is_none() && self.progress.pending.is_empty()
        {
            return None;
        }
        let root = self.bank_forks.read().unwrap().root_bank();
        let activation = root.pq_finalization_activation_slot()?;
        let schedule = root.epoch_schedule();
        if let Some(checkpoint) = self.checkpoint {
            if checkpoint.slot > root.slot() {
                return None;
            }
            if checkpoint.slot < activation {
                self.checkpoint = None;
            } else {
                let bank_id = self.rooted(checkpoint)?;
                self.progress.last = self.checkpoint.take();
                update_commitment_cache(
                    identity,
                    CommitmentType::PqFinalized,
                    checkpoint.slot,
                    bank_id,
                    &self.commitment_sender,
                );
            }
        }
        while let Some(&block) = self.unrooted.first() {
            if block.slot > root.slot() {
                break;
            }
            self.unrooted.pop_first();
            if block.slot >= activation && self.rooted(block).is_some() {
                self.progress.insert(schedule, block);
            }
        }
        let mut latest = None;
        while let Some(block) = self.progress.next(schedule, activation) {
            let Some(bank_id) = self.rooted(block) else {
                break;
            };
            if let Some(last) = self.progress.last
                && !descends_from(block, last, |b| parent_block(&self.blockstore, b))
            {
                warn!("Cannot link PQ proof for {block:?} to {last:?}");
                break;
            }
            if let Err(err) = persist_block(&self.path, block) {
                error!("Cannot save PQ finality checkpoint: {err}");
                break;
            }
            self.notify_banks(identity, block);
            self.progress.last = Some(block);
            self.progress
                .pending
                .remove(&schedule.get_epoch(block.slot));
            update_commitment_cache(
                identity,
                CommitmentType::PqFinalized,
                block.slot,
                bank_id,
                &self.commitment_sender,
            );
            latest = Some(block);
        }
        latest
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crossbeam_channel::unbounded,
        solana_ledger::blockstore_meta::{BlockLocation, SlotMeta},
        solana_runtime::{
            bank::{Bank, SlotLeader},
            genesis_utils::create_genesis_config,
        },
    };

    #[test]
    fn test_pq_reporter_waits_for_root_and_restores_only_the_matching_block() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Blockstore::open(dir.path()).unwrap());
        let genesis = create_genesis_config(1_000_000);
        let (root, forks) = Bank::new_with_bank_forks_for_tests(&genesis.genesis_config);
        let identity = Pubkey::new_unique();
        let (sender, receiver) = unbounded();
        let (bank_tx, bank_rx) = unbounded();
        let new_reporter = || {
            Reporter::new(
                forks.clone(),
                ledger.clone(),
                sender.clone(),
                Some(PqNotifier::Bank(BankNotificationSenderConfig {
                    sender: bank_tx.clone(),
                    should_send_parents: true,
                    dependency_tracker: None,
                })),
            )
        };
        let mut reporter = new_reporter();
        let block = Block::new_unique(1);
        let bank = Bank::new_from_parent(root, SlotLeader::new_unique(), 1);
        bank.set_block_id(Some(block.block_id));
        bank.freeze();
        let bank_id = bank.bank_id();
        forks.write().unwrap().insert(bank);
        reporter.add_proof(block);
        assert_eq!(reporter.advance(&identity), None);
        assert!(receiver.is_empty());

        assert!(bank_rx.is_empty());
        forks.write().unwrap().set_root(1, None, None);
        assert_eq!(reporter.advance(&identity), Some(block));
        let update = CommitmentAggregationData {
            commitment_type: CommitmentType::PqFinalized,
            slot: block.slot,
            bank_id,
        };
        assert_eq!(receiver.try_recv().unwrap(), update);

        assert!(
            matches!(bank_rx.try_recv(), Ok((BankNotification::PqFinalized(1, 0, id), None)) if id == bank_id)
        );

        let mut restored = new_reporter();
        assert_eq!(restored.advance(&identity), None);
        assert_eq!(receiver.try_recv().unwrap(), update);
        restored.add_proof(block);
        assert_eq!(restored.advance(&identity), None);
        assert!(receiver.is_empty());

        persist_block(&restored.path, Block::new_unique(block.slot)).unwrap();
        assert_eq!(new_reporter().advance(&identity), None);
        assert!(bank_rx.is_empty());
        assert!(receiver.is_empty());
    }

    #[test]
    fn test_pq_geyser_without_rpc_notifies_linked_banks_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Blockstore::open(dir.path()).unwrap());
        let genesis = create_genesis_config(1_000_000);
        let (mut root, forks) = Bank::new_with_bank_forks_for_tests(&genesis.genesis_config);
        let identity = Pubkey::new_unique();
        let (sender, _receiver) = unbounded();
        let (slot_tx, slot_rx) = unbounded();
        let mut reporter = Reporter::new(
            forks.clone(),
            ledger.clone(),
            sender,
            Some(PqNotifier::Slot(slot_tx)),
        );
        let mut parent = Block::new_unique(0);
        let mut expected = Vec::new();
        for slot in [1, 3, 4] {
            let block = Block::new_unique(slot);
            let bank = Bank::new_from_parent(root, SlotLeader::new_unique(), slot);
            bank.set_block_id(Some(block.block_id));
            bank.freeze();
            expected.push((slot, parent.slot, bank.bank_id()));
            ledger
                .set_double_merkle_root(slot, BlockLocation::Original, block.block_id.to_hash())
                .unwrap();
            ledger
                .put_meta(
                    slot,
                    &SlotMeta {
                        slot,
                        parent_slot: Some(parent.slot),
                        parent_block_id: parent.block_id,
                        ..SlotMeta::default()
                    },
                )
                .unwrap();
            {
                let mut forks = forks.write().unwrap();
                forks.insert(bank);
                forks.set_root(slot, None, None);
                root = forks.root_bank();
            }
            if slot != 3 {
                reporter.add_proof(block);
                assert_eq!(reporter.advance(&identity), Some(block));
            }
            parent = block;
        }
        for expected_bank in expected {
            assert!(
                matches!(slot_rx.try_recv(), Ok(SlotNotification::PqFinalized(bank)) if bank == expected_bank)
            );
        }
        assert!(slot_rx.is_empty());
    }

    #[test]
    fn test_pq_ancestry_uses_blockstore_parent_markers() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Blockstore::open(dir.path()).unwrap();
        let parent = Block::new_unique(3);
        let child = Block::new_unique(5);
        let lookup = |block| parent_block(&ledger, block);
        assert!(!descends_from(child, parent, lookup));
        ledger
            .set_double_merkle_root(
                child.slot,
                BlockLocation::Original,
                child.block_id.to_hash(),
            )
            .unwrap();
        let meta = SlotMeta {
            slot: child.slot,
            parent_slot: Some(parent.slot),
            parent_block_id: parent.block_id,
            ..SlotMeta::default()
        };
        ledger.put_meta(child.slot, &meta).unwrap();
        assert!(descends_from(child, parent, lookup));
        assert!(!descends_from(
            child,
            Block::new_unique(parent.slot),
            lookup
        ));
        assert!(!descends_from(
            Block::new_unique(child.slot),
            parent,
            lookup
        ));
    }

    #[test]
    fn test_pq_epoch_gap_and_late_proof() {
        let schedule = EpochSchedule::default();
        let block = |epoch| Block::new_unique(schedule.get_first_slot_in_epoch(epoch));
        let activation = block(2).slot;
        let mut progress = Progress::default();
        let (a, b, c) = (block(2), block(3), block(4));
        progress.insert(&schedule, c);
        assert!(progress.next(&schedule, activation).is_none());
        progress.insert(&schedule, a);
        assert_eq!(progress.next(&schedule, activation), Some(a));
        progress.last = progress.pending.remove(&2);
        // A later proof in the same epoch can advance even while E+1 is missing.
        let later = Block::new_unique(a.slot + 1);
        progress.insert(&schedule, later);
        progress.insert(&schedule, a);
        assert_eq!(progress.next(&schedule, activation), Some(later));
        progress.last = progress.pending.remove(&2);
        assert!(progress.next(&schedule, activation).is_none());
        progress.insert(&schedule, b);
        assert_eq!(progress.next(&schedule, activation), Some(b));
        progress.last = progress.pending.remove(&3);
        assert_eq!(progress.next(&schedule, activation), Some(c));
    }
}
