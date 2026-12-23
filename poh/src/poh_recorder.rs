//! Records entries and markers for block production.
//!
//! [`PohRecorder`] tracks the working bank and next leader slot range. It hashes transaction
//! entries and sends them and block markers to broadcast. To finish a block, it registers the
//! final tick with the bank, waits for the bank to freeze, and sends the footer followed by the
//! final tick to broadcast.
#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
use {
    agave_votor_messages::reward_certificate::BuildRewardCertsRespError,
    arc_swap::ArcSwap,
    crossbeam_channel::{Receiver, SendError, Sender, TrySendError, bounded},
    log::*,
    solana_clock::Slot,
    solana_entry::{
        block_component::{BlockFooterV1, VersionedBlockMarker},
        entry::Entry,
        recorder_message::RecorderMessage,
    },
    solana_hash::Hash,
    solana_leader_schedule::NUM_CONSECUTIVE_LEADER_SLOTS,
    solana_ledger::{blockstore::Blockstore, leader_schedule_cache::LeaderScheduleCache},
    solana_measure::measure_us,
    solana_runtime::{
        bank::{Bank, BankId},
        block_component_processor::BankFooterError,
        installed_scheduler_pool::BankWithScheduler,
        transaction_execution::TransactionStatusSenderError,
        validated_reward_certificate::Error as ValidatedRewardCertError,
    },
    solana_sha256_hasher::{hash, hashv},
    solana_transaction::versioned::VersionedTransaction,
    std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    },
    thiserror::Error,
};

/// Maximum number of messages waiting to be consumed by the broadcast pipeline.
///
/// Sending is intentionally blocking: once a record has been mixed into PoH, its message must not
/// be dropped. This capacity absorbs transient downstream stalls;
/// a sustained stall applies backpressure instead of growing memory without bound.
pub const WORKING_BANK_CHANNEL_CAPACITY: usize = 2048;

/// Try the nonblocking fast path first so saturation is observable, then block
/// rather than dropping a message that has already been mixed into PoH.
fn send_working_bank_message(
    sender: &Sender<WorkingBankMessage>,
    message: WorkingBankMessage,
) -> std::result::Result<(), Box<SendError<WorkingBankMessage>>> {
    match sender.try_send(message) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(message)) => {
            error!(
                "PohRecorder output channel is full (capacity {WORKING_BANK_CHANNEL_CAPACITY}); \
                 blocking to preserve the message"
            );
            sender.send(message).map_err(Box::new)
        }
        Err(TrySendError::Disconnected(message)) => Err(Box::new(SendError(message))),
    }
}

#[derive(Debug, Error)]
pub enum PohRecorderError {
    #[error("block cannot accept this record")]
    RecordRejected,

    #[error("send WorkingBankMessage error")]
    SendError(#[from] Box<SendError<WorkingBankMessage>>),

    #[error("channel full")]
    ChannelFull,

    #[error("channel disconnected")]
    ChannelDisconnected,

    #[error("producing reward certs failed with {0}")]
    BuildRewardCerts(#[from] BuildRewardCertsRespError),

    #[error("constructing validated reward cert failed with {0}")]
    ValidatedRewardCert(#[from] ValidatedRewardCertError),

    #[error("updating bank footer failed with \"{0}\"")]
    UpdateBankFooter(#[from] BankFooterError),

    #[error("bank {0} did not freeze before block footer timeout")]
    BankFreezeTimeout(Slot),

    #[error("couldn't reset bank during fast leader handover slot {0} -> slot {1}")]
    ResetBankError(Slot, Slot),

    #[error("couldn't reschedule pre-UpdateParent transactions for slot {0}")]
    RescheduleTransactionsError(Slot),

    #[error("failed to enqueue transaction-history purge for slot {0}: {1}")]
    PurgeTransactionHistory(Slot, #[source] TransactionStatusSenderError),

    #[error("leader window moved past slot {0}")]
    WindowMovedOn(Slot),
}

pub(crate) type Result<T> = std::result::Result<T, PohRecorderError>;

/// A message for the broadcast pipeline, produced by `PohRecorder` for a working bank.
#[derive(Clone, Debug)]
pub struct WorkingBankMessage {
    pub bank: Arc<Bank>,
    pub message: RecorderMessage,
    /// True only for the final tick, which completes the bank's slot.
    pub is_last_in_slot: bool,
}

pub struct WorkingBank {
    pub bank: BankWithScheduler,
    pub start: Arc<Instant>,
}

struct PohRecorderMetrics {
    record_us: u64,
    report_metrics_us: u64,
    send_entry_us: u64,
    last_metric: Instant,
}

impl Default for PohRecorderMetrics {
    fn default() -> Self {
        Self {
            record_us: 0,
            report_metrics_us: 0,
            send_entry_us: 0,
            last_metric: Instant::now(),
        }
    }
}

impl PohRecorderMetrics {
    fn report(&mut self, bank_slot: Slot) {
        if self.last_metric.elapsed().as_millis() > 1000 {
            datapoint_info!(
                "poh_recorder",
                ("slot", bank_slot, i64),
                ("record_us", self.record_us, i64),
                ("report_metrics_us", self.report_metrics_us, i64),
                ("send_entry_us", self.send_entry_us, i64),
            );

            *self = Self::default();
        }
    }
}

pub struct PohRecorder {
    /// Hash of the last entry produced. Each new entry is one hash on top of it:
    /// `hashv(last, mixin)` for a record, `hash(last)` for a tick. The tick that
    /// ends a block becomes that bank's blockhash.
    last_entry_hash: Hash,
    tick_height: u64,
    clear_bank_signal: Option<Sender<()>>,
    // Cached from the bank PoH was last reset to (the parent slot). PoH does not hold the bank, so
    // it never keeps a bank alive after `BankForks` prunes it.
    start_slot: Slot,
    start_bank_id: BankId,
    /// This stores the current working bank + scheduler and other metadata,
    /// if they exist.
    /// This field MUST be kept consistent with the `shared_leader_state` field.
    working_bank: Option<WorkingBank>,
    shared_leader_state: SharedLeaderState,
    working_bank_sender: Sender<WorkingBankMessage>,
    blockstore: Arc<Blockstore>,
    leader_schedule_cache: Arc<LeaderScheduleCache>,
    ticks_per_slot: u64,
    metrics: PohRecorderMetrics,
    pub is_exited: Arc<AtomicBool>,
}

impl PohRecorder {
    /// A recorder to synchronize PoH with the following data structures
    /// * bank - the LastId's queue is updated on `tick` and `record` events
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tick_height: u64,
        last_entry_hash: Hash,
        start_bank: Arc<Bank>,
        next_leader_slot: Option<(Slot, Slot)>,
        ticks_per_slot: u64,
        blockstore: Arc<Blockstore>,
        leader_schedule_cache: &Arc<LeaderScheduleCache>,
        is_exited: Arc<AtomicBool>,
    ) -> (Self, Receiver<WorkingBankMessage>) {
        Self::new_with_clear_signal(
            tick_height,
            last_entry_hash,
            start_bank,
            next_leader_slot,
            ticks_per_slot,
            blockstore,
            None,
            leader_schedule_cache,
            is_exited,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_clear_signal(
        tick_height: u64,
        last_entry_hash: Hash,
        start_bank: Arc<Bank>,
        next_leader_slot: Option<(Slot, Slot)>,
        ticks_per_slot: u64,
        blockstore: Arc<Blockstore>,
        clear_bank_signal: Option<Sender<()>>,
        leader_schedule_cache: &Arc<LeaderScheduleCache>,
        is_exited: Arc<AtomicBool>,
    ) -> (Self, Receiver<WorkingBankMessage>) {
        let (working_bank_sender, working_bank_receiver) = bounded(WORKING_BANK_CHANNEL_CAPACITY);
        (
            Self {
                last_entry_hash,
                tick_height,
                working_bank: None,
                shared_leader_state: SharedLeaderState::new(next_leader_slot),
                working_bank_sender,
                clear_bank_signal,
                start_slot: start_bank.slot(),
                start_bank_id: start_bank.bank_id(),
                blockstore,
                leader_schedule_cache: leader_schedule_cache.clone(),
                ticks_per_slot,
                metrics: PohRecorderMetrics::default(),
                is_exited,
            },
            working_bank_receiver,
        )
    }

    // synchronize PoH with a bank
    pub fn reset(&mut self, reset_bank: Arc<Bank>, next_leader_slot: Option<(Slot, Slot)>) {
        self.clear_bank(false);
        let blockhash = reset_bank.last_blockhash();
        info!(
            "reset poh from: {},{},{} to: {},{}",
            self.last_entry_hash,
            self.tick_height(),
            self.start_slot(),
            blockhash,
            reset_bank.slot()
        );

        self.last_entry_hash = blockhash;
        self.set_start_bank(&reset_bank);
        self.tick_height = (self.start_slot() + 1) * self.ticks_per_slot;

        // Publish the cleared working bank and leader range together.
        self.shared_leader_state
            .store(Arc::new(LeaderState::new(None, next_leader_slot)));
    }

    pub fn update_next_leader_slot(&mut self, next_leader_slot: Option<(Slot, Slot)>) {
        let state = self.shared_leader_state.load();
        let new_state = Arc::new(LeaderState::new(
            state.working_bank().cloned(),
            next_leader_slot,
        ));
        drop(state);

        self.shared_leader_state.store(new_state);
    }

    /// Flush entries already sent to broadcast at a boundary sealed by the record channel.
    pub fn end_batch(&self) -> Result<()> {
        self.send_recorder_message(RecorderMessage::EndBatch)
    }

    /// Send the block marker to be broadcast
    pub fn send_marker(&mut self, marker: VersionedBlockMarker) -> Result<()> {
        self.send_recorder_message(RecorderMessage::Marker(marker))
    }

    fn send_recorder_message(&self, message: RecorderMessage) -> Result<()> {
        let working_bank = self
            .working_bank
            .as_ref()
            .ok_or(PohRecorderError::RecordRejected)?;

        send_working_bank_message(
            &self.working_bank_sender,
            WorkingBankMessage {
                bank: working_bank.bank.clone(),
                message,
                is_last_in_slot: false,
            },
        )?;

        Ok(())
    }

    /// Records a transaction entry with the FEC batch decision from the record channel.
    pub fn record(
        &mut self,
        bank_id: BankId,
        mixin: Hash,
        transactions: Vec<VersionedTransaction>,
        ends_batch: bool,
    ) -> Result<()> {
        // Entries without transactions are used to track real-time passing in the ledger and
        // cannot be generated by `record()`
        assert!(!transactions.is_empty(), "No transactions provided");

        if let Some(working_bank) = self.working_bank.as_ref() {
            let ((), report_metrics_us) =
                measure_us!(self.metrics.report(working_bank.bank.slot()));
            self.metrics.report_metrics_us += report_metrics_us;
        }

        let working_bank = self
            .working_bank
            .as_ref()
            .ok_or(PohRecorderError::RecordRejected)?;
        if bank_id != working_bank.bank.bank_id() {
            return Err(PohRecorderError::RecordRejected);
        }

        let (entry_hash, record_us) =
            measure_us!(hashv(&[self.last_entry_hash.as_ref(), mixin.as_ref()]));
        self.last_entry_hash = entry_hash;
        self.metrics.record_us += record_us;

        let (send_entry_res, send_entry_us) = measure_us!(send_working_bank_message(
            &self.working_bank_sender,
            WorkingBankMessage {
                bank: working_bank.bank.clone(),
                message: RecorderMessage::Entry {
                    entry: Entry {
                        num_hashes: 1,
                        hash: entry_hash,
                        transactions,
                    },
                    ends_batch,
                },
                is_last_in_slot: false,
            },
        ));
        self.metrics.send_entry_us += send_entry_us;
        send_entry_res?;
        Ok(())
    }

    /// Installs a working bank and notifies broadcast that its slot has started.
    pub fn set_bank_and_send_slot_start(&mut self, bank: BankWithScheduler) -> Result<()> {
        self.set_bank(bank);
        self.send_recorder_message(RecorderMessage::SlotStart)
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn set_bank_for_test(&mut self, bank: Arc<Bank>) {
        self.set_bank(BankWithScheduler::new_without_scheduler(bank))
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn clear_bank_for_test(&mut self) {
        self.clear_bank(true);
    }

    fn set_bank(&mut self, bank: BankWithScheduler) {
        assert!(self.working_bank.is_none());
        let working_bank = WorkingBank {
            bank,
            start: Arc::new(Instant::now()),
        };
        trace!("new working bank");
        assert_eq!(working_bank.bank.ticks_per_slot(), self.ticks_per_slot);

        let leader_state = self.shared_leader_state.load();
        let next_leader_slot = leader_state.next_leader_slot_range();
        drop(leader_state);
        self.shared_leader_state.store(Arc::new(LeaderState::new(
            Some(working_bank.bank.clone_without_scheduler()),
            next_leader_slot,
        )));
        self.working_bank = Some(working_bank);
    }

    fn notify_replay_wakeup(&self) {
        if let Some(signal) = &self.clear_bank_signal {
            match signal.try_send(()) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    trace!("replay wake up signal channel is full.")
                }
                Err(TrySendError::Disconnected(_)) => {
                    trace!("replay wake up signal channel is disconnected.")
                }
            }
        }
    }

    /// Clears the working bank.
    /// Updates [`Self::shared_leader_state`] if `set_shared_state` is true.
    /// Otherwise the caller is responsible for setting the state before
    /// releasing the lock.
    pub fn clear_bank(&mut self, set_shared_state: bool) {
        if let Some(WorkingBank { bank, start, .. }) = self.working_bank.take() {
            let next_leader_slot = self.leader_schedule_cache.next_leader_slot(
                bank.leader_id(),
                bank.slot(),
                &bank,
                Some(&self.blockstore),
                NUM_CONSECUTIVE_LEADER_SLOTS.get() as u64,
            );
            assert_eq!(self.ticks_per_slot, bank.ticks_per_slot());
            // Only update if `set_shared_state` is true.
            // If `false` it is the caller's responsibility to set the shared state.
            if set_shared_state {
                self.shared_leader_state
                    .store(Arc::new(LeaderState::new(None, next_leader_slot)));
            }

            datapoint_info!(
                "leader-slot-start-to-cleared-elapsed-ms",
                ("slot", bank.slot(), i64),
                ("elapsed", start.elapsed().as_millis(), i64),
            );
        }

        self.notify_replay_wakeup();
    }

    fn set_start_bank(&mut self, bank: &Bank) {
        self.start_slot = bank.slot();
        self.start_bank_id = bank.bank_id();
    }

    /// Waits for the bank to freeze and sends the block footer with the bank hash.
    /// Returns once the footer has been handed to broadcast, or errors if the
    /// bank cannot freeze quickly enough to populate the footer's bank hash.
    fn wait_for_freeze_and_send_footer(
        &self,
        mut footer: BlockFooterV1,
        working_bank: &WorkingBank,
    ) -> Result<()> {
        // Wake replay as soon as the slot reaches max tick height so it can freeze the bank
        // before we block on the footer/bank-hash handoff.
        self.notify_replay_wakeup();

        // Wait for the bank to be frozen with timeout
        let start = Instant::now();
        let delta_block = Duration::from_nanos_u128(working_bank.bank.ns_per_slot);
        while !working_bank.bank.is_frozen() && !self.is_exited.load(Ordering::Relaxed) {
            if start.elapsed() > delta_block {
                break;
            }
            std::hint::spin_loop();
        }

        // If the bank still isn't frozen, we've timed out
        if !working_bank.bank.is_frozen() {
            if self.is_exited.load(Ordering::Relaxed) {
                return Err(PohRecorderError::ChannelDisconnected);
            }
            error!(
                "slot = {} block production failure. bank freezing timed out.",
                working_bank.bank.slot()
            );
            return Err(PohRecorderError::BankFreezeTimeout(
                working_bank.bank.slot(),
            ));
        }

        // Send out the block footer - we now have the bank hash
        footer.bank_hash = working_bank.bank.hash();

        let footer = VersionedBlockMarker::from_block_footer(footer);
        // The footer precedes the final tick, so it does not complete the slot.
        send_working_bank_message(
            &self.working_bank_sender,
            WorkingBankMessage {
                bank: working_bank.bank.clone(),
                message: RecorderMessage::Marker(footer),
                is_last_in_slot: false,
            },
        )
        .map_err(|err| {
            error!(
                "slot = {} block production failure. failed to broadcast footer",
                working_bank.bank.slot()
            );
            PohRecorderError::SendError(err)
        })
    }

    pub fn shared_leader_state(&self) -> SharedLeaderState {
        self.shared_leader_state.clone()
    }

    pub fn bank(&self) -> Option<Arc<Bank>> {
        self.working_bank.as_ref().map(|w| w.bank.clone())
    }

    pub fn has_bank(&self) -> bool {
        self.working_bank.is_some()
    }

    pub fn tick_height(&self) -> u64 {
        self.tick_height
    }

    pub fn ticks_per_slot(&self) -> u64 {
        self.ticks_per_slot
    }

    pub fn start_slot(&self) -> Slot {
        self.start_slot
    }

    /// Returns the unique identity of the bank on which the current PoH state is based.
    pub fn start_bank_id(&self) -> BankId {
        self.start_bank_id
    }

    pub fn tick_alpenglow(&mut self, footer: BlockFooterV1) -> Result<()> {
        self.last_entry_hash = hash(self.last_entry_hash.as_ref());

        let working_bank = self
            .working_bank
            .as_ref()
            .ok_or(PohRecorderError::RecordRejected)?;
        working_bank.bank.register_tick(&self.last_entry_hash);
        self.wait_for_freeze_and_send_footer(footer, working_bank)?;

        let tick = RecorderMessage::Entry {
            entry: Entry {
                num_hashes: 1,
                hash: self.last_entry_hash,
                transactions: vec![],
            },
            ends_batch: true,
        };
        send_working_bank_message(
            &self.working_bank_sender,
            WorkingBankMessage {
                bank: working_bank.bank.clone(),
                message: tick,
                is_last_in_slot: true,
            },
        )?;

        info!(
            "poh_record: max_tick_height {} reached, clearing working_bank {}",
            working_bank.bank.max_tick_height(),
            working_bank.bank.slot()
        );
        let completed_bank = working_bank.bank.clone_without_scheduler();
        self.set_start_bank(&completed_bank);
        self.clear_bank(true);
        Ok(())
    }
}

/// A shareable leader status that can be used to
/// determine the current leader status of the
/// `PohRecorder`.
#[derive(Clone)]
pub struct SharedLeaderState(Arc<ArcSwap<LeaderState>>);

impl SharedLeaderState {
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    fn new(next_leader_slot_range: Option<(Slot, Slot)>) -> Self {
        let inner = LeaderState::new(None, next_leader_slot_range);
        Self(Arc::new(ArcSwap::from_pointee(inner)))
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<LeaderState>> {
        self.0.load()
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    fn store(&mut self, state: Arc<LeaderState>) {
        self.0.store(state)
    }
}

pub struct LeaderState {
    working_bank: Option<Arc<Bank>>,
    next_leader_slot_range: Option<(Slot, Slot)>,
}

impl LeaderState {
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    fn new(working_bank: Option<Arc<Bank>>, next_leader_slot_range: Option<(Slot, Slot)>) -> Self {
        Self {
            working_bank,
            next_leader_slot_range,
        }
    }

    pub fn working_bank(&self) -> Option<&Arc<Bank>> {
        self.working_bank.as_ref()
    }

    /// Returns [first_slot, last_slot] inclusive range for the next
    /// leader slots.
    pub fn next_leader_slot_range(&self) -> Option<(Slot, Slot)> {
        self.next_leader_slot_range
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crossbeam_channel::{TryRecvError, bounded},
        solana_entry::{
            block_component::VersionedBlockFooter,
            entry::{self, EntrySlice},
        },
        solana_leader_schedule::SlotLeader,
        solana_ledger::{
            blockstore::Blockstore,
            genesis_utils::{GenesisConfigInfo, create_genesis_config},
            get_tmp_ledger_path_auto_delete,
        },
        solana_perf::test_tx::test_tx,
        std::{assert_matches, thread::JoinHandle},
    };

    #[test]
    fn test_poh_recorder_clear() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let prev_hash = bank.last_blockhash();
        let (mut poh_recorder, _entry_receiver) = PohRecorder::new(
            0,
            prev_hash,
            bank.clone(),
            Some((4, 4)),
            bank.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank)),
            Arc::new(AtomicBool::default()),
        );

        poh_recorder.set_bank_for_test(bank);
        assert!(poh_recorder.working_bank.is_some());
        poh_recorder.clear_bank_for_test();
        assert!(poh_recorder.working_bank.is_none());
    }

    #[test]
    fn test_send_marker_error() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let prev_hash = bank.last_blockhash();
        let (mut poh_recorder, entry_receiver) = PohRecorder::new(
            0,
            prev_hash,
            bank.clone(),
            Some((4, 4)),
            bank.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank)),
            Arc::new(AtomicBool::default()),
        );
        poh_recorder.set_bank_for_test(bank);
        drop(entry_receiver);

        let marker = VersionedBlockMarker::from_block_footer(BlockFooterV1 {
            bank_hash: Hash::new_unique(),
            block_producer_time_nanos: 0,
            block_user_agent: vec![],
            block_final_cert: None,
            skip_reward_cert: None,
            notar_reward_cert: None,
        });
        let err = poh_recorder.send_marker(marker).unwrap_err();
        assert!(matches!(err, PohRecorderError::SendError(_)));
        assert!(poh_recorder.has_bank());
    }

    fn test_footer() -> BlockFooterV1 {
        BlockFooterV1 {
            bank_hash: Hash::default(),
            block_producer_time_nanos: 0,
            block_user_agent: vec![],
            block_final_cert: None,
            skip_reward_cert: None,
            notar_reward_cert: None,
        }
    }

    const BLOCK_COMPLETION_SLOT_DURATION: Duration = Duration::from_secs(10);

    /// Genesis for tests that expect replay to freeze the bank before the timeout.
    fn create_genesis_config_for_block_completion() -> GenesisConfigInfo {
        let mut genesis_config_info = create_genesis_config(2);
        let genesis_config = &mut genesis_config_info.genesis_config;
        genesis_config.poh_config.target_tick_duration =
            BLOCK_COMPLETION_SLOT_DURATION / genesis_config.ticks_per_slot as u32;
        genesis_config_info
    }

    /// Stands in for replay: freezes `bank` once it reaches its max tick height.
    /// Dropping the `Freezer` (e.g. when the test panics) stops the thread without
    /// freezing, so a failing test does not leave it spinning.
    struct Freezer {
        cancel: Sender<()>,
        handle: JoinHandle<()>,
    }

    impl Freezer {
        fn spawn(bank: &Arc<Bank>) -> Self {
            assert!(
                bank.ns_per_slot >= BLOCK_COMPLETION_SLOT_DURATION.as_nanos(),
                "create the genesis with create_genesis_config_for_block_completion()",
            );
            let (cancel, cancelled) = bounded::<()>(0);
            let bank = bank.clone();
            let handle = std::thread::spawn(move || {
                while bank.tick_height() < bank.max_tick_height() {
                    if matches!(cancelled.try_recv(), Err(TryRecvError::Disconnected)) {
                        return;
                    }
                    std::hint::spin_loop();
                }
                bank.freeze();
            });
            Self { cancel, handle }
        }

        /// Stops the thread and waits for it. If the bank already reached its max
        /// tick height, the thread freezes it before exiting.
        fn join(self) {
            drop(self.cancel);
            self.handle.join().unwrap();
        }
    }

    /// Finishes `bank` the way `BlockCreationLoop` does: moves the bank to its
    /// last tick, then writes the single Alpenglow tick. A `Freezer` stands in
    /// for replay and freezes the bank once it reaches its max tick height.
    fn complete_alpenglow_block(poh_recorder: &mut PohRecorder, bank: &Arc<Bank>) {
        bank.set_tick_height(bank.max_tick_height() - 1);
        let freezer = Freezer::spawn(bank);
        poh_recorder.tick_alpenglow(test_footer()).unwrap();
        freezer.join();
    }

    fn new_test_recorder(
        bank: &Arc<Bank>,
        blockstore: Arc<Blockstore>,
    ) -> (PohRecorder, Receiver<WorkingBankMessage>) {
        PohRecorder::new(
            bank.tick_height(),
            bank.last_blockhash(),
            bank.clone(),
            Some((4, 7)),
            bank.ticks_per_slot(),
            blockstore,
            &Arc::new(LeaderScheduleCache::new_from_bank(bank)),
            Arc::default(),
        )
    }

    #[test]
    fn test_alpenglow_tick_send_error() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(
            Blockstore::open(ledger_path.path()).expect("Expected to be able to open ledger"),
        );
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_for_block_completion();
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, entry_receiver) = new_test_recorder(&bank, blockstore);
        bank.set_tick_height(bank.max_tick_height() - 1);
        poh_recorder.set_bank_for_test(bank.clone());
        drop(entry_receiver);

        let freezer = Freezer::spawn(&bank);
        let err = poh_recorder.tick_alpenglow(test_footer()).unwrap_err();
        freezer.join();

        assert!(matches!(err, PohRecorderError::SendError(_)));
        assert!(poh_recorder.has_bank());
    }

    #[test]
    fn test_alpenglow_tick_timeout() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(
            Blockstore::open(ledger_path.path()).expect("Expected to be able to open ledger"),
        );
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, _entry_receiver) = new_test_recorder(&bank, blockstore);
        bank.set_tick_height(bank.max_tick_height() - 1);
        poh_recorder.set_bank_for_test(bank.clone());

        let err = poh_recorder.tick_alpenglow(test_footer()).unwrap_err();

        assert!(matches!(
            err,
            PohRecorderError::BankFreezeTimeout(slot) if slot == bank.slot()
        ));
        assert!(poh_recorder.has_bank());
    }

    #[test]
    fn test_poh_recorder_block_entries_verify() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_for_block_completion();
        let bank0 = Arc::new(Bank::new_for_tests(&genesis_config));
        let prev_hash = bank0.last_blockhash();
        let (mut poh_recorder, entry_receiver) = PohRecorder::new(
            0,
            prev_hash,
            bank0.clone(),
            Some((4, 4)),
            bank0.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank0)),
            Arc::new(AtomicBool::default()),
        );
        poh_recorder.set_bank_for_test(bank0.clone());

        // Record a few transaction entries, then finish the block with its single tick.
        let num_records = 3;
        for index in 0..num_records {
            let txs: Vec<VersionedTransaction> = vec![test_tx().into()];
            poh_recorder
                .record(
                    bank0.bank_id(),
                    entry::hash_transactions(&txs),
                    txs,
                    index == 1,
                )
                .unwrap();
        }
        complete_alpenglow_block(&mut poh_recorder, &bank0);
        assert!(!poh_recorder.has_bank());

        // Collect what was sent to broadcast. For each marker, note how many entries preceded it.
        let mut entries = vec![];
        let mut markers = vec![];
        while let Ok(WorkingBankMessage { message, .. }) = entry_receiver.try_recv() {
            match message {
                RecorderMessage::Entry { entry, ends_batch } => {
                    assert_eq!(ends_batch, entries.len() == 1 || entry.is_tick());
                    entries.push(entry);
                }
                RecorderMessage::Marker(marker) => markers.push((entries.len(), marker)),
                RecorderMessage::SlotStart | RecorderMessage::EndBatch => {
                    panic!("unexpected control message")
                }
            }
        }

        // The block footer is the only marker. It is sent after the transaction entries and
        // before the tick, and carries the hash of the frozen bank.
        let [(entries_before_footer, VersionedBlockMarker::V1(marker))] = markers.as_slice() else {
            panic!("expected exactly one marker, got {}", markers.len());
        };
        assert_eq!(*entries_before_footer, num_records);
        let Some(VersionedBlockFooter::V1(footer)) = marker.as_block_footer() else {
            panic!("expected a block footer, got {marker:?}");
        };
        assert_eq!(footer.bank_hash, bank0.hash());

        // The transaction entries, followed by the block's only tick.
        assert_eq!(entries.len(), num_records + 1);
        let (tick, records) = entries.split_last().unwrap();
        assert!(tick.is_tick());
        assert!(records.iter().all(|entry| !entry.is_tick()));
        assert!(entries.iter().all(|entry| entry.num_hashes == 1));

        // The entries chain from the hash PoH started from...
        assert!(
            entries
                .verify(&prev_hash, &entry::thread_pool_for_tests())
                .status()
        );
        // ...and the tick's hash becomes the bank's blockhash.
        assert_eq!(tick.hash, bank0.last_blockhash());
    }

    #[test]
    fn test_poh_recorder_record_bad_slot() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let prev_hash = bank.last_blockhash();
        let (mut poh_recorder, _entry_receiver) = PohRecorder::new(
            0,
            prev_hash,
            bank.clone(),
            Some((4, 4)),
            bank.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank)),
            Arc::new(AtomicBool::default()),
        );

        poh_recorder.set_bank_for_test(bank.clone());
        let tx = test_tx();
        let h1 = hash(b"hello world!");

        // A record for a different bank must fail.
        assert_matches!(
            poh_recorder.record(bank.bank_id_generator().next(), h1, vec![tx.into()], false),
            Err(PohRecorderError::RecordRejected)
        );
    }

    #[test]
    fn test_poh_recorder_record_after_block_complete_fails() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_for_block_completion();
        let (bank0, bank_forks) =
            Bank::new_for_tests(&genesis_config).wrap_with_bank_forks_for_tests();
        let (mut poh_recorder, _entry_receiver) = PohRecorder::new(
            0,
            bank0.last_blockhash(),
            bank0.clone(),
            Some((4, 4)),
            bank0.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank0)),
            Arc::new(AtomicBool::default()),
        );
        let bank1 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank0,
            SlotLeader::default(),
            1,
        );
        poh_recorder.set_bank_for_test(bank1.clone());

        let txs: Vec<VersionedTransaction> = vec![test_tx().into()];
        let mixin = entry::hash_transactions(&txs);
        poh_recorder
            .record(bank1.bank_id(), mixin, txs.clone(), false)
            .unwrap();
        complete_alpenglow_block(&mut poh_recorder, &bank1);

        // Completing the block clears the working bank, so later records fail.
        assert!(!poh_recorder.has_bank());
        assert_matches!(
            poh_recorder.record(bank1.bank_id(), mixin, txs, false),
            Err(PohRecorderError::RecordRejected)
        );

        // The completed bank becomes the bank PoH is based on.
        assert_eq!(poh_recorder.start_slot(), bank1.slot());
        assert_eq!(poh_recorder.start_bank_id(), bank1.bank_id());
    }

    #[test]
    fn test_reset_clear_bank() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, _entry_receiver) = PohRecorder::new(
            0,
            Hash::default(),
            bank.clone(),
            Some((4, 4)),
            bank.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank)),
            Arc::new(AtomicBool::default()),
        );

        poh_recorder.set_bank_for_test(bank.clone());
        assert_eq!(bank.slot(), 0);
        poh_recorder.reset(bank, Some((4, 4)));
        assert!(poh_recorder.working_bank.is_none());
    }

    #[test]
    pub fn test_clear_signal() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (sender, receiver) = bounded(1);
        let (mut poh_recorder, _entry_receiver) = PohRecorder::new_with_clear_signal(
            0,
            Hash::default(),
            bank.clone(),
            None,
            bank.ticks_per_slot(),
            Arc::new(blockstore),
            Some(sender),
            &Arc::new(LeaderScheduleCache::default()),
            Arc::new(AtomicBool::default()),
        );
        poh_recorder.set_bank_for_test(bank);
        let shared_leader_state = poh_recorder.shared_leader_state();
        assert!(shared_leader_state.load().working_bank().is_some());
        poh_recorder.clear_bank_for_test();
        assert!(shared_leader_state.load().working_bank().is_none());
        assert!(receiver.try_recv().is_ok());
    }

    #[test]
    fn test_poh_recorder_does_not_keep_start_bank_alive() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path())
            .expect("Expected to be able to open database ledger");
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_for_block_completion();
        let (bank0, bank_forks) =
            Bank::new_for_tests(&genesis_config).wrap_with_bank_forks_for_tests();
        let (mut poh_recorder, entry_receiver) = PohRecorder::new(
            0,
            bank0.last_blockhash(),
            bank0.clone(),
            Some((4, 4)),
            bank0.ticks_per_slot(),
            Arc::new(blockstore),
            &Arc::new(LeaderScheduleCache::new_from_bank(&bank0)),
            Arc::new(AtomicBool::default()),
        );

        let new_bank = |slot| {
            Bank::new_from_parent_with_bank_forks(
                bank_forks.as_ref(),
                bank0.clone(),
                SlotLeader::default(),
                slot,
            )
        };
        // Once a start bank is pruned and its other holders are gone, it is freed. PoH still
        // reports its slot and id.
        let assert_freed_after_prune = |bank: Arc<Bank>| {
            let (slot, bank_id) = (bank.slot(), bank.bank_id());
            let weak_bank = Arc::downgrade(&bank);
            drop(bank);
            // The ticks sent to broadcast hold the working bank.
            entry_receiver.try_iter().for_each(drop);
            bank_forks.write().unwrap().remove(slot);
            assert!(weak_bank.upgrade().is_none());
            (slot, bank_id)
        };

        // A completed working bank becomes the start bank.
        let bank1 = new_bank(1);
        poh_recorder.set_bank_for_test(bank1.clone());
        complete_alpenglow_block(&mut poh_recorder, &bank1);
        assert!(poh_recorder.working_bank.is_none());
        assert_eq!(
            assert_freed_after_prune(bank1),
            (poh_recorder.start_slot(), poh_recorder.start_bank_id())
        );

        // So does a bank PoH is reset to.
        let bank2 = new_bank(2);
        poh_recorder.reset(bank2.clone(), None);
        assert_eq!(
            assert_freed_after_prune(bank2),
            (poh_recorder.start_slot(), poh_recorder.start_bank_id())
        );
    }

    #[test]
    fn test_record_and_slot_start() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, receiver) = new_test_recorder(&bank, blockstore);

        poh_recorder
            .set_bank_and_send_slot_start(BankWithScheduler::new_without_scheduler(bank.clone()))
            .unwrap();
        let slot_start = receiver.recv().unwrap();
        assert!(matches!(slot_start.message, RecorderMessage::SlotStart));
        assert!(!slot_start.is_last_in_slot);

        poh_recorder
            .record(
                bank.bank_id(),
                Hash::new_unique(),
                vec![VersionedTransaction::default()],
                true,
            )
            .unwrap();
        let WorkingBankMessage {
            bank: message_bank,
            message,
            is_last_in_slot,
        } = receiver.recv().unwrap();
        assert_eq!(message_bank.bank_id(), bank.bank_id());
        assert!(!is_last_in_slot);
        assert!(matches!(
            message,
            RecorderMessage::Entry { entry: Entry { transactions, .. }, ends_batch: true } if transactions.len() == 1
        ));
    }

    #[test]
    fn test_reset_uses_low_power_poh_and_updates_leader_range() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(2);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, _receiver) = new_test_recorder(&bank, blockstore);

        poh_recorder.reset(bank.clone(), Some((8, 11)));

        assert_eq!(
            poh_recorder.tick_height(),
            (bank.slot() + 1) * bank.ticks_per_slot()
        );
        assert_eq!(
            poh_recorder
                .shared_leader_state()
                .load()
                .next_leader_slot_range(),
            Some((8, 11))
        );
        poh_recorder.update_next_leader_slot(Some((12, 15)));
        assert_eq!(
            poh_recorder
                .shared_leader_state()
                .load()
                .next_leader_slot_range(),
            Some((12, 15))
        );
    }

    #[test]
    fn test_alpenglow_tick_sends_footer_then_tick_and_clears_bank() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_for_block_completion();
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let (mut poh_recorder, receiver) = new_test_recorder(&bank, blockstore);
        poh_recorder.set_bank_for_test(bank.clone());

        complete_alpenglow_block(&mut poh_recorder, &bank);

        let footer = receiver.recv().unwrap();
        assert!(matches!(footer.message, RecorderMessage::Marker(_)));
        assert!(!footer.is_last_in_slot);
        let tick = receiver.recv().unwrap();
        assert!(matches!(
            tick.message,
            RecorderMessage::Entry { entry: Entry { transactions, .. }, ends_batch: true } if transactions.is_empty()
        ));
        assert!(tick.is_last_in_slot);
        assert!(!poh_recorder.has_bank());
        assert_eq!(poh_recorder.start_bank_id(), bank.bank_id());
    }
}
