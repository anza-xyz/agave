#[cfg(feature = "shuttle-test")]
use shuttle::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
#[cfg(not(feature = "shuttle-test"))]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use {
    self::bank_id_allowed_insertions::{
        BankIdAllowedInsertions, EncodedBankId, SharedBankIdAllowedInsertions,
    },
    crate::poh_recorder::Record,
    crossbeam_channel::{Receiver, Sender, TryRecvError, bounded},
    solana_runtime::bank::BankId,
};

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
    const CAPACITY: usize = BankIdAllowedInsertions::MAX_ALLOWED_INSERTIONS as usize;
    let (sender, receiver) = bounded(CAPACITY);

    // Begin in a shutdown state.
    let bank_id_allowed_insertions = SharedBankIdAllowedInsertions::new_shutdown();
    let transaction_indexes = if track_transaction_indexes {
        Some(Arc::new(Mutex::new(0)))
    } else {
        None
    };

    let active_senders = Arc::new(AtomicU64::new(0));
    (
        RecordSender {
            active_senders: active_senders.clone(),
            bank_id_allowed_insertions: bank_id_allowed_insertions.clone(),
            sender,
            transaction_indexes: transaction_indexes.clone(),
        },
        RecordReceiver {
            active_senders,
            bank_id_allowed_insertions,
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
    /// Used to track active senders for the current bank id. Used so that the receiver
    /// side can determine that no more sends are in-flight while shutting down.
    active_senders: Arc<AtomicU64>,
    bank_id_allowed_insertions: SharedBankIdAllowedInsertions,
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

        let mut state = self.bank_id_allowed_insertions.load();
        loop {
            if state.is_shutdown() {
                return Err(RecordSenderError::Shutdown);
            }
            if state.bank_id() != EncodedBankId::new(record.bank_id) {
                return Err(RecordSenderError::InactiveBankId);
            }
            let next = state.reserve_next()?;

            // Increment this before CAS so the receiver can see this send is in-flight.
            self.active_senders.fetch_add(1, Ordering::AcqRel);

            if let Err(observed) = self.bank_id_allowed_insertions.try_update(state, next) {
                self.active_senders.fetch_sub(1, Ordering::AcqRel);
                state = observed;
                continue;
            }

            match self.sender.try_send(record) {
                Ok(_) => {
                    self.active_senders.fetch_sub(1, Ordering::AcqRel);
                    return Ok(transaction_indexes.map(|mut transaction_indexes| {
                        let transaction_starting_index = *transaction_indexes;
                        *transaction_indexes += num_transactions;
                        transaction_starting_index
                    }));
                }
                Err(err) => {
                    assert!(err.is_disconnected());
                    self.active_senders.fetch_sub(1, Ordering::AcqRel);
                    return Err(RecordSenderError::Disconnected);
                }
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
    /// Number of senders between reservation and channel insertion.
    active_senders: Arc<AtomicU64>,
    /// Packed active bank id and remaining insertions, or disabled when shut down.
    bank_id_allowed_insertions: SharedBankIdAllowedInsertions,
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
        self.bank_id_allowed_insertions.shutdown();
    }

    /// Check if the channel is shutdown.
    pub fn is_shutdown(&self) -> bool {
        self.bank_id_allowed_insertions.load().is_shutdown()
    }

    /// Re-enable the channel after a shutdown.
    pub fn restart(&mut self, bank_id: BankId) {
        let bank_id = EncodedBankId::new(bank_id);
        assert!(self.receiver.is_empty()); // Should be empty before restarting.

        // Reset transaction indexes if tracking them - BEFORE allowing new insertions.
        let transaction_indexes_lock =
            self.transaction_indexes
                .as_ref()
                .map(|transaction_indexes| {
                    let mut lock = transaction_indexes.lock().unwrap();
                    *lock = 0;
                    lock
                });

        self.bank_id_allowed_insertions
            .store(BankIdAllowedInsertions::new(bank_id, self.capacity));

        // Publish the new bank before senders can acquire the index lock.
        drop(transaction_indexes_lock);
    }

    /// Drain all records that have been enqueued or reserved by active senders.
    pub fn drain(&self) -> impl Iterator<Item = Record> + '_ {
        core::iter::from_fn(|| self.try_recv().ok())
    }

    /// Drain all records that were already reserved by senders before shutdown.
    ///
    /// This names the shutdown use case explicitly, while sharing `try_recv()`'s
    /// active-sender guarantee.
    pub fn drain_after_shutdown(&self) -> impl Iterator<Item = Record> + '_ {
        self.drain()
    }

    /// Channel is empty and there are no active threads attempting to send.
    pub fn is_safe_to_restart(&self) -> bool {
        // The order here is important. active_senders must be checked first.
        // If checked after is_empty, we could have a race:
        // 1) sender has not sent yet, active_senders = 1. is_empty = true.
        // 2) sender sends, decrements active_senders = 0.
        // 3) receiver checks active_senders == 0 && is_empty == true,
        //    thinks the channel is empty with no active senders, but there is
        //    actually a record in the channel now!
        self.active_senders.load(Ordering::Acquire) == 0 && self.receiver.is_empty()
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

                Err(TryRecvError::Empty) => {
                    // If any sender is still in-flight, we are not allowed to conclude "done".
                    if self.active_senders.load(Ordering::Acquire) != 0 {
                        core::hint::spin_loop();
                        continue;
                    }

                    // No in-flight senders observed, but re-check the channel once more.
                    // a sender could have enqueued right after the previous Empty observation
                    // and then dropped active_senders back to 0. Re-check once.
                    match self.receiver.try_recv() {
                        Ok(record) => {
                            self.on_received_record();
                            return Ok(record);
                        }
                        Err(TryRecvError::Empty) => return Err(TryRecvError::Empty),
                        Err(e) => return Err(e),
                    }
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
        self.bank_id_allowed_insertions.release_insertion();
    }
}

mod bank_id_allowed_insertions {
    use super::{Arc, AtomicU64, BankId, Ordering, RecordSenderError};

    #[derive(Clone, Debug)]
    pub(super) struct SharedBankIdAllowedInsertions(Arc<AtomicU64>);

    impl SharedBankIdAllowedInsertions {
        pub(super) fn new_shutdown() -> Self {
            Self(Arc::new(AtomicU64::new(
                BankIdAllowedInsertions::SHUTDOWN.0,
            )))
        }

        pub(super) fn load(&self) -> BankIdAllowedInsertions {
            BankIdAllowedInsertions(self.0.load(Ordering::Acquire))
        }

        pub(super) fn store(&self, state: BankIdAllowedInsertions) {
            self.0.store(state.0, Ordering::Release);
        }

        pub(super) fn shutdown(&self) {
            self.store(BankIdAllowedInsertions::SHUTDOWN);
        }

        /// Replace the state if it matches `current`, or return the observed state.
        pub(super) fn try_update(
            &self,
            current: BankIdAllowedInsertions,
            next: BankIdAllowedInsertions,
        ) -> Result<(), BankIdAllowedInsertions> {
            self.0
                .compare_exchange(current.0, next.0, Ordering::AcqRel, Ordering::Acquire)
                .map(|_| ())
                .map_err(BankIdAllowedInsertions)
        }

        pub(super) fn release_insertion(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The packed bank ID field, including its shutdown sentinel.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct EncodedBankId(u64);

    impl EncodedBankId {
        const DISABLED: Self = Self(u64::MAX >> BankIdAllowedInsertions::ALLOWED_INSERTIONS_BITS);

        pub(super) fn new(bank_id: BankId) -> Self {
            let bank_id = u64::from(bank_id);
            assert!(bank_id < Self::DISABLED.0);
            Self(bank_id)
        }
    }

    /// A packed snapshot with the bank ID in the upper 54 bits and the remaining
    /// insertion budget in the lower 10 bits. Each reserved record consumes one
    /// PoH hash. The budget is decremented on reservation and incremented on receipt.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct BankIdAllowedInsertions(u64);

    impl BankIdAllowedInsertions {
        const ALLOWED_INSERTIONS_BITS: u32 = 10;
        pub(super) const MAX_ALLOWED_INSERTIONS: u64 = (1 << Self::ALLOWED_INSERTIONS_BITS) - 1;
        const SHUTDOWN: Self = Self::new(EncodedBankId::DISABLED, 0);

        pub(super) const fn new(bank_id: EncodedBankId, allowed_insertions: u64) -> Self {
            assert!(allowed_insertions <= Self::MAX_ALLOWED_INSERTIONS);
            Self((bank_id.0 << Self::ALLOWED_INSERTIONS_BITS) | allowed_insertions)
        }

        pub(super) fn bank_id(self) -> EncodedBankId {
            EncodedBankId(self.0 >> Self::ALLOWED_INSERTIONS_BITS)
        }

        pub(super) fn allowed_insertions(self) -> u64 {
            self.0 & Self::MAX_ALLOWED_INSERTIONS
        }

        /// Return the snapshot after spending one insertion from the budget.
        pub(super) fn reserve_next(self) -> Result<Self, RecordSenderError> {
            let remaining = self
                .allowed_insertions()
                .checked_sub(1)
                .ok_or(RecordSenderError::Full)?;
            Ok(Self::new(self.bank_id(), remaining))
        }

        pub(super) fn is_shutdown(self) -> bool {
            self.bank_id() == EncodedBankId::DISABLED
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, solana_hash::Hash, solana_transaction::versioned::VersionedTransaction};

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
        for _ in 1..BankIdAllowedInsertions::MAX_ALLOWED_INSERTIONS {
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

        assert!(!receiver.is_safe_to_restart());
        for _ in 0..BankIdAllowedInsertions::MAX_ALLOWED_INSERTIONS {
            assert!(receiver.try_recv().is_ok());
        }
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
    fn test_try_recv_waits_active() {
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

                let active_at_start = sender.active_senders.load(Ordering::Acquire);
                let result = receiver.try_recv();
                if result.is_err() && active_at_start > 0 {
                    panic!(
                        "try_recv returned Empty while a sender was active at start of call \
                         (active_senders={active_at_start})"
                    );
                }
            },
            NUM_TEST_RUNS,
        )
    }

    #[test]
    fn test_drain_shutdown_waits_active() {
        const NUM_TEST_RUNS: usize = 100_000;
        shuttle::check_random(
            || {
                let (sender, mut receiver) = record_channels(false);
                receiver.restart(BankId::new(0));

                // Model a sender that reserved capacity before shutdown but
                // has not yet enqueued its record on the inner channel.
                sender.active_senders.fetch_add(1, Ordering::AcqRel);
                let active_senders = sender.active_senders.clone();
                let inner_sender = sender.sender.clone();
                shuttle::thread::spawn(move || {
                    inner_sender
                        .try_send(test_record(BankId::new(0), 1))
                        .unwrap();
                    active_senders.fetch_sub(1, Ordering::AcqRel);
                });

                receiver.shutdown();
                let records: Vec<_> = receiver.drain_after_shutdown().collect();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].bank_id, BankId::new(0));
                assert!(receiver.is_safe_to_restart());
            },
            NUM_TEST_RUNS,
        )
    }
}
