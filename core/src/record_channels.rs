#[cfg(feature = "shuttle-test")]
use shuttle::sync::{Arc, Mutex};
#[cfg(not(feature = "shuttle-test"))]
use std::sync::{Arc, Mutex};
use {
    self::channel_state::{ReservationState, SharedChannelState},
    crossbeam_channel::{Receiver, Sender, TryRecvError, bounded},
    solana_hash::Hash,
    solana_runtime::bank::BankId,
    solana_transaction::versioned::VersionedTransaction,
};

pub struct Record {
    pub mixin: Hash,
    pub transactions: Vec<VersionedTransaction>,
    pub bank_id: BankId,
}

impl Record {
    pub fn new(mixin: Hash, transactions: Vec<VersionedTransaction>, bank_id: BankId) -> Self {
        Self {
            mixin,
            transactions,
            bank_id,
        }
    }
}

/// Create a channel pair for communicating [`Record`]s.
/// Transaction processing threads (workers/vote thread) send records, and
/// the block creation loop receives them.
///
/// The receiver can shutdown the channel, preventing any further sends,
/// and can restart the channel for a new bank id, re-enabling sends.
/// The sender does not wait for the receiver to pick up records, and will return
/// immediately if the channel is full, shutdown, or if the bank id has changed.
///
/// The channel has a bounded capacity based on the maximum number of allowed
/// insertions at a given time. This is for guaranteeing that once shutdown the
/// receiver can always process all sent records correctly without dropping any
/// i.e. once sent records can be guaranteed to be recorded.
pub fn record_channels(track_transaction_indexes: bool) -> (RecordSender, RecordReceiver) {
    const CAPACITY: usize = ReservationState::MAX_ALLOWED_INSERTIONS as usize;
    let (sender, receiver) = bounded(CAPACITY);

    // Begin in a shutdown state.
    let channel_state = SharedChannelState::new_shutdown(CAPACITY as u64);
    let transaction_indexes = if track_transaction_indexes {
        Some(Arc::new(Mutex::new(0)))
    } else {
        None
    };

    (
        RecordSender {
            channel_state: channel_state.clone(),
            sender,
            transaction_indexes: transaction_indexes.clone(),
        },
        RecordReceiver {
            channel_state,
            receiver,
            capacity: CAPACITY as u64,
            transaction_indexes,
        },
    )
}

#[derive(Debug)]
pub enum RecordSenderError {
    /// The channel is full, the record was not sent.
    Full,
    /// The channel is in a shutdown state, it is not valid to
    /// send records for this bank anymore.
    Shutdown,
    /// The record's bank id does not match the current bank id of the channel.
    InactiveBankId,
    /// The receiver has been dropped, the channel is disconnected.
    Disconnected,
}

/// A sender for sending [`Record`]s to the block creation loop.
/// The sender does not wait for the block creation loop to pick up the records, and will return
/// immediately if the channel is full, shutdown, or if the bank id has changed.
#[derive(Clone, Debug)]
pub struct RecordSender {
    channel_state: SharedChannelState,
    sender: Sender<Record>,
    transaction_indexes: Option<Arc<Mutex<usize>>>,
}

impl RecordSender {
    pub fn try_send(&self, record: Record) -> Result<Option<usize>, RecordSenderError> {
        let num_transactions = record.transactions.len();
        assert!(num_transactions > 0);

        // Hold the lock across retries so restart cannot reset the indexes
        // between observing a bank's state and using its transaction index.
        let transaction_indexes = self
            .transaction_indexes
            .as_ref()
            .map(|transaction_indexes| transaction_indexes.lock().unwrap());

        self.channel_state.reserve(&record)?;
        match self.sender.try_send(record) {
            Ok(_) => Ok(transaction_indexes.map(|mut transaction_indexes| {
                let transaction_starting_index = *transaction_indexes;
                *transaction_indexes += num_transactions;
                transaction_starting_index
            })),
            Err(err) => {
                assert!(err.is_disconnected());
                self.channel_state.release_insertion();
                Err(RecordSenderError::Disconnected)
            }
        }
    }
}

/// A receiver for receiving [`Record`]s in the block creation loop.
/// The receiver can shutdown the channel, preventing any further sends,
/// and can restart the channel for a new bank id, re-enabling sends.
pub struct RecordReceiver {
    /// Maximum number of records that may be reserved for the active bank.
    capacity: u64,
    channel_state: SharedChannelState,
    /// Bounded channel carrying reserved records.
    receiver: Receiver<Record>,
    /// Optional monotonic transaction index shared with senders.
    transaction_indexes: Option<Arc<Mutex<usize>>>,
}

impl RecordReceiver {
    /// Returns a reference to the inner receiver for use in `select!` macros.
    /// After receiving from this, you must call `on_received_record` manually.
    pub fn inner(&self) -> &Receiver<Record> {
        &self.receiver
    }

    /// Shutdown the channel immediately.
    pub fn shutdown(&mut self) {
        self.channel_state.shutdown();
    }

    /// Check if the channel is shutdown.
    pub fn is_shutdown(&self) -> bool {
        self.channel_state.load().is_shutdown()
    }

    /// Re-enable the channel after a shutdown.
    pub fn restart(&mut self, bank_id: BankId) {
        let transaction_indexes_lock = self
            .transaction_indexes
            .as_ref()
            .map(|transaction_indexes| transaction_indexes.lock().unwrap());

        self.channel_state.restart(bank_id, self.capacity);

        if let Some(mut transaction_indexes) = transaction_indexes_lock {
            *transaction_indexes = 0;
        }
    }

    /// Re-enable sends for the same bank after shutdown and drain, preserving transaction indexes.
    pub fn resume(&mut self, bank_id: BankId) {
        assert!(self.is_shutdown());
        self.channel_state.restart(bank_id, self.capacity);
    }

    /// Drain all records that have been enqueued or reserved.
    pub fn drain(&self) -> impl Iterator<Item = Record> + '_ {
        core::iter::from_fn(|| self.try_recv().ok())
    }

    /// Drain all records that were already reserved by senders before shutdown.
    ///
    pub fn drain_after_shutdown(&self) -> impl Iterator<Item = Record> + '_ {
        self.drain()
    }

    /// All reserved records have been received.
    pub fn is_safe_to_restart(&self) -> bool {
        self.channel_state.load().allowed_insertions() == self.capacity
    }

    /// Try to receive a record from the channel.
    ///
    /// If a sender has already reserved capacity for this bank, do not report
    /// `Empty` until that sender either enqueues its record or fails. The block creation loop uses
    /// this to avoid completing a block before processing a record that was already admitted.
    pub fn try_recv(&self) -> Result<Record, TryRecvError> {
        loop {
            match self.receiver.try_recv() {
                Ok(record) => {
                    self.on_received_record();
                    return Ok(record);
                }

                Err(TryRecvError::Empty) if !self.is_safe_to_restart() => {
                    // A reservation may still be waiting for its record to reach the queue.
                    core::hint::spin_loop();
                }

                Err(e) => return Err(e),
            }
        }
    }

    /// Notify that a record has been received.
    /// Must be called after receiving a record from `inner()` directly.
    pub fn on_received_record(&self) {
        // The record has been received and processed, so increment the number
        // of allowed insertions, so that new records can be sent.
        self.channel_state.release_insertion();
    }
}

mod channel_state {
    #[cfg(feature = "shuttle-test")]
    use shuttle::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    #[cfg(not(feature = "shuttle-test"))]
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use {
        super::{Record, RecordSenderError},
        solana_runtime::bank::BankId,
    };

    #[derive(Clone, Debug)]
    pub(super) struct SharedChannelState(Arc<ChannelState>);

    #[derive(Debug)]
    struct ChannelState {
        bank_id: AtomicU64,
        reservations: AtomicU64,
        // Senders that may hold a reservation snapshot.
        active_senders: AtomicU64,
    }

    struct ActiveSender<'a>(&'a AtomicU64);

    impl Drop for ActiveSender<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl SharedChannelState {
        pub(super) fn new_shutdown(capacity: u64) -> Self {
            Self(Arc::new(ChannelState {
                bank_id: AtomicU64::new(0),
                reservations: AtomicU64::new(ReservationState::new(capacity).closed().0),
                active_senders: AtomicU64::new(0),
            }))
        }

        fn enter(&self) -> ActiveSender<'_> {
            self.0.active_senders.fetch_add(1, Ordering::AcqRel);
            ActiveSender(&self.0.active_senders)
        }

        pub(super) fn reserve(&self, record: &Record) -> Result<(), RecordSenderError> {
            let _active = self.enter();
            let mut state = self.load();
            loop {
                if state.is_shutdown() {
                    return Err(RecordSenderError::Shutdown);
                }
                if self.0.bank_id.load(Ordering::Acquire) != u64::from(record.bank_id) {
                    return Err(RecordSenderError::InactiveBankId);
                }
                let next = state.reserve_next(record)?;
                match self.try_update(state, next) {
                    Ok(()) => return Ok(()),
                    Err(observed) => state = observed,
                }
            }
        }

        pub(super) fn load(&self) -> ReservationState {
            ReservationState(self.0.reservations.load(Ordering::Acquire))
        }

        pub(super) fn shutdown(&self) {
            self.0
                .reservations
                .fetch_or(ReservationState::SHUTDOWN_BIT, Ordering::AcqRel);
        }

        pub(super) fn restart(&self, bank_id: BankId, capacity: u64) {
            let current = self.load();
            assert_eq!(current.allowed_insertions(), capacity);

            // Close admission before changing the bank ID. If the channel was
            // open, a concurrent reservation must not lose its credit.
            self.try_update(current, current.closed())
                .expect("channel must have no outstanding records when restarted");

            // At zero all previous snapshot holders have left. The release RMW
            // also publishes closure to any later sender's acquire increment:
            // its snapshot must see the closed state or the reopened bank.
            while self.0.active_senders.fetch_add(0, Ordering::AcqRel) != 0 {
                core::hint::spin_loop();
            }
            self.0.bank_id.store(u64::from(bank_id), Ordering::Release);
            self.0
                .reservations
                .store(ReservationState::new(capacity).0, Ordering::Release);
        }

        /// Replace the state if it matches `current`, or return the observed state.
        fn try_update(
            &self,
            current: ReservationState,
            next: ReservationState,
        ) -> Result<(), ReservationState> {
            self.0
                .reservations
                .compare_exchange(current.0, next.0, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| ())
                .map_err(ReservationState)
        }

        pub(super) fn release_insertion(&self) {
            self.0.reservations.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Packs the shutdown flag and the remaining insertion budget.
    ///
    /// ```text
    /// +----------+-------------+--------------------+
    /// | bit 63   | bits 62..10 | bits 9..0          |
    /// | shutdown | unused      | allowed insertions |
    /// +----------+-------------+--------------------+
    /// ```
    #[derive(Clone, Copy, Debug)]
    pub(super) struct ReservationState(u64);

    impl ReservationState {
        const ALLOWED_INSERTIONS_BITS: u32 = 10;
        pub(super) const MAX_ALLOWED_INSERTIONS: u64 = (1 << Self::ALLOWED_INSERTIONS_BITS) - 1;
        const SHUTDOWN_BIT: u64 = 1 << 63;

        fn new(allowed_insertions: u64) -> Self {
            assert!(allowed_insertions <= Self::MAX_ALLOWED_INSERTIONS);
            Self(allowed_insertions)
        }

        pub(super) fn allowed_insertions(self) -> u64 {
            self.0 & Self::MAX_ALLOWED_INSERTIONS
        }

        /// Return the snapshot after spending one insertion from the budget.
        fn reserve_next(self, _record: &Record) -> Result<Self, RecordSenderError> {
            let remaining = self
                .allowed_insertions()
                .checked_sub(1)
                .ok_or(RecordSenderError::Full)?;
            Ok(Self((self.0 & !Self::MAX_ALLOWED_INSERTIONS) | remaining))
        }

        pub(super) fn is_shutdown(self) -> bool {
            self.0 & Self::SHUTDOWN_BIT != 0
        }

        fn closed(self) -> Self {
            Self(self.0 | Self::SHUTDOWN_BIT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_record(bank_id: BankId, num_transactions: usize) -> Record {
        Record {
            bank_id,
            transactions: vec![VersionedTransaction::default(); num_transactions],
            mixin: Hash::default(),
        }
    }

    #[test]
    fn test_record_channels() {
        let (sender, mut receiver) = record_channels(false);

        // Initially shutdown.
        assert!(receiver.is_safe_to_restart());
        assert!(matches!(
            sender.try_send(test_record(BankId::new(0), 1)),
            Err(RecordSenderError::Shutdown)
        ));

        // Restart for bank_id 1.
        receiver.restart(BankId::new(1));

        // Record for bank_id 0 fails.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(0), 1)),
            Err(RecordSenderError::InactiveBankId)
        ));

        // Record for bank_id 1 succeeds.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(1), 1)),
            Ok(None)
        ));

        // Fill the rest of the channel.
        for _ in 1..ReservationState::MAX_ALLOWED_INSERTIONS {
            assert!(matches!(
                sender.try_send(test_record(BankId::new(1), 1)),
                Ok(None)
            ));
        }

        // Another record for bank_id 1 fails because the channel is full.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(1), 1)),
            Err(RecordSenderError::Full)
        ));

        receiver.shutdown();
        assert!(!receiver.is_safe_to_restart());
        for _ in 0..ReservationState::MAX_ALLOWED_INSERTIONS {
            assert!(receiver.try_recv().is_ok());
        }
        receiver.shutdown();
        assert!(receiver.is_shutdown());
        assert!(receiver.is_safe_to_restart());
    }

    #[test]
    fn test_record_channels_track_indexes() {
        let (sender, mut receiver) = record_channels(true);

        // Initially shutdown.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(0), 1)),
            Err(RecordSenderError::Shutdown)
        ));

        // Restart for bank_id 1.
        receiver.restart(BankId::new(1));

        // Record for bank_id 0 fails.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(0), 1)),
            Err(RecordSenderError::InactiveBankId)
        ));

        // Record for bank_id 1 with 1 transaction succeeds.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(1), 1)),
            Ok(Some(0))
        ));

        // Record for bank_id 1 with 3 transactions succeeds.
        assert!(matches!(
            sender.try_send(test_record(BankId::new(1), 3)),
            Ok(Some(1))
        ));

        assert!(*sender.transaction_indexes.as_ref().unwrap().lock().unwrap() == 4);

        receiver.shutdown();
        assert_eq!(receiver.drain_after_shutdown().count(), 2);
        receiver.resume(BankId::new(1));
        assert!(matches!(
            sender.try_send(test_record(BankId::new(1), 1)),
            Ok(Some(4))
        ));
    }
}

#[cfg(all(test, feature = "shuttle-test"))]
mod shuttle_tests {
    use {
        super::{tests::test_record, *},
        solana_runtime::bank::BankIdGenerator,
    };

    #[test]
    fn test_sender_shutdown_safety_race() {
        const NUM_TEST_RUNS: usize = 100;
        shuttle::check_random(
            || {
                let (sender, mut receiver) = record_channels(false);

                const ITERATIONS_PER_RUN: usize = 1024;

                shuttle::thread::spawn(move || {
                    let mut successful_sends = 0;
                    let bank_ids = BankIdGenerator::default();
                    let mut bank_id = bank_ids.next();
                    let mut had_successful_send = false;
                    while successful_sends < ITERATIONS_PER_RUN {
                        if sender.try_send(test_record(bank_id, 1)).is_ok() {
                            had_successful_send = true;
                            successful_sends += 1;
                        } else if had_successful_send {
                            bank_id = bank_ids.next();
                            had_successful_send = false;
                        }
                    }
                });

                // If receiver/sender interaction is buggy there is a race where
                // the receiver can receive a record after shutdown is called.
                // This can cause PoH to panic because it may receive a record
                // for a bank_id that has already been completed.
                let bank_ids = BankIdGenerator::default();
                let mut current_bank_id = bank_ids.next();
                receiver.restart(current_bank_id);
                let mut receives = 0;
                while receives < ITERATIONS_PER_RUN {
                    if receiver.is_shutdown() && receiver.is_safe_to_restart() {
                        current_bank_id = bank_ids.next();
                        receiver.restart(current_bank_id);
                    }

                    if let Ok(record) = receiver.try_recv() {
                        assert!(record.bank_id == current_bank_id, "bank_id mismatch!");
                        receives += 1;
                        receiver.shutdown();
                    }
                }
            },
            NUM_TEST_RUNS,
        )
    }

    #[test]
    fn test_try_recv_waits_for_reservation() {
        const NUM_TEST_RUNS: usize = 100_000;
        shuttle::check_random(
            || {
                let (sender, mut receiver) = record_channels(false);
                receiver.restart(BankId::new(0));

                {
                    let sender = sender.clone();
                    shuttle::thread::spawn(move || {
                        let _ = sender.try_send(test_record(BankId::new(0), 1));
                    });
                }

                let reservation_at_start = !receiver.is_safe_to_restart();
                let result = receiver.try_recv();
                assert!(
                    !reservation_at_start || result.is_ok(),
                    "try_recv missed a record reserved before the call"
                );
            },
            NUM_TEST_RUNS,
        )
    }

    #[test]
    fn test_drain_shutdown_waits_for_reservation() {
        const NUM_TEST_RUNS: usize = 100_000;
        shuttle::check_random(
            || {
                let (sender, mut receiver) = record_channels(false);
                receiver.restart(BankId::new(0));

                // Model a sender that reserved capacity before shutdown but
                // has not yet enqueued its record on the inner channel.
                let record = test_record(BankId::new(0), 1);
                sender.channel_state.reserve(&record).unwrap();
                assert!(receiver.inner().is_empty());
                assert!(!receiver.is_safe_to_restart());

                let inner_sender = sender.sender.clone();
                shuttle::thread::spawn(move || {
                    inner_sender.try_send(record).unwrap();
                });

                receiver.shutdown();
                assert!(!receiver.is_safe_to_restart());
                let records: Vec<_> = receiver.drain_after_shutdown().collect();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].bank_id, BankId::new(0));
                assert!(receiver.is_safe_to_restart());
            },
            NUM_TEST_RUNS,
        )
    }
}
