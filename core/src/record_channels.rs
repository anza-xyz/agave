#[cfg(feature = "shuttle-test")]
use shuttle::sync::{Arc, Mutex};
#[cfg(not(feature = "shuttle-test"))]
use std::sync::{Arc, Mutex};
use {
    self::channel_state::{ReservationState, SharedChannelState},
    agave_shred_wire_format::constants::{CODING_SHREDS_PER_FEC_BLOCK, DATA_SHREDS_PER_FEC_BLOCK},
    crossbeam_channel::{Receiver, Sender, TryRecvError, bounded},
    solana_clock::Slot,
    solana_hash::Hash,
    solana_runtime::bank::{Bank, BankId},
    solana_transaction::versioned::VersionedTransaction,
};

pub struct Record {
    pub mixin: Hash,
    pub transactions: Vec<VersionedTransaction>,
    pub bank_id: BankId,
    /// Serialized entry size, including its header and excluding the batch length prefix.
    pub entry_bytes: u64,
}

impl Record {
    pub fn new(
        mixin: Hash,
        transactions: Vec<VersionedTransaction>,
        bank_id: BankId,
        entry_bytes: u64,
    ) -> Self {
        Self {
            mixin,
            transactions,
            bank_id,
            entry_bytes,
        }
    }
}

/// A sequence is unique among outstanding reservations: its modulus is one larger
/// than the maximum number of credits, and buffered records retain their credits.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Sequence(usize);

impl Sequence {
    const COUNT: usize = ReservationState::MAX_ALLOWED_INSERTIONS as usize + 1;

    fn next(self) -> Self {
        Self(self.0.wrapping_add(1) % Self::COUNT)
    }
}

/// A record in reservation order, with its FEC batch boundary.
pub struct ReservedRecord {
    sequence: Sequence,
    pub record: Record,
    /// True when this entry closes the current FEC batch.
    pub ends_batch: bool,
}

// Slot header, optional UpdateParent, footer, and final tick.
const RESERVED_FEC_SETS: u32 = 4;

// Maximum padding in the last FEC set, in percent, for batches of 1, 2, ... sets.
// The first set beyond the table forces a flush.
const MAX_TAIL_PADDING_PCT: &[u64] = &[5, 10, 15];

fn fec_sets_per_slot(bank: &Bank) -> u32 {
    let data_sets = bank.max_data_shreds_per_slot() / DATA_SHREDS_PER_FEC_BLOCK as u32;
    let code_sets = bank.max_code_shreds_per_slot() / CODING_SHREDS_PER_FEC_BLOCK as u32;
    data_sets.min(code_sets)
}

/// Entry capacity used for priority before batch padding.
pub(crate) fn max_entry_bytes_per_slot(bank: &Bank) -> u64 {
    u64::from(fec_sets_per_slot(bank).saturating_sub(RESERVED_FEC_SETS))
        * solana_ledger::shred::get_data_shred_bytes_per_batch_typical()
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
            pending: std::iter::repeat_with(|| None)
                .take(Sequence::COUNT)
                .collect(),
            next_sequence: Sequence::default(),
            flush_boundary: None,
            capacity: CAPACITY as u64,
            slot: None,
            transaction_indexes,
        },
    )
}

#[derive(Debug)]
pub enum RecordSenderError {
    /// The channel is full, the record was not sent.
    Full,
    /// The entry would exceed the FEC set budget for the slot.
    FecLimitReached,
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
    sender: Sender<ReservedRecord>,
    transaction_indexes: Option<Arc<Mutex<usize>>>,
}

/// Entry capacity at bank restart and the bytes still available for scheduling.
#[derive(Clone, Copy)]
pub(crate) struct EntryByteBudget {
    pub initial: u64,
    pub remaining: u64,
}

impl RecordSender {
    /// Read both pacing values from the same reservation snapshot across bank restarts.
    pub(crate) fn entry_byte_budget(&self) -> EntryByteBudget {
        self.channel_state.load().entry_byte_budget()
    }

    pub fn try_send(&self, record: Record) -> Result<Option<usize>, RecordSenderError> {
        let num_transactions = record.transactions.len();
        assert!(num_transactions > 0);

        // Hold the lock across retries so restart cannot reset the indexes
        // between observing a bank's state and using its transaction index.
        let transaction_indexes = self
            .transaction_indexes
            .as_ref()
            .map(|transaction_indexes| transaction_indexes.lock().unwrap());

        let reserved = self.channel_state.reserve(record)?;
        match self.sender.try_send(reserved) {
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
    slot: Option<Slot>,
    channel_state: SharedChannelState,
    /// Bounded channel carrying reserved records.
    receiver: Receiver<ReservedRecord>,
    pending: Box<[Option<ReservedRecord>]>,
    next_sequence: Sequence,
    /// First sequence after a batch sealed with reservations still outstanding.
    flush_boundary: Option<Sequence>,
    /// Optional monotonic transaction index shared with senders.
    transaction_indexes: Option<Arc<Mutex<usize>>>,
}

impl RecordReceiver {
    /// Try to seal the partial FEC set. Return true if broadcast needs a
    /// standalone end-of-batch message because its last record was already delivered.
    pub(crate) fn end_open_batch(&mut self) -> bool {
        let Some(boundary) = self.channel_state.end_batch(self.flush_boundary.is_some()) else {
            return false;
        };
        if boundary == self.next_sequence {
            return true;
        }
        self.flush_boundary = Some(boundary);
        false
    }

    /// Returns a reference to the inner receiver for use in `select!` macros.
    /// Pass each arrival to `receive` for delivery in reservation order.
    pub(crate) fn inner(&self) -> &Receiver<ReservedRecord> {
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
    pub fn restart(&mut self, bank: &Bank) {
        self.restart_for_slot(bank.slot(), bank.bank_id(), fec_sets_per_slot(bank));
    }

    fn restart_for_slot(&mut self, slot: Slot, bank_id: BankId, fec_sets: u32) {
        let transaction_indexes_lock = self
            .transaction_indexes
            .as_ref()
            .map(|transaction_indexes| transaction_indexes.lock().unwrap());

        // A replacement bank starts a new batch in the same slot. Its predecessor's
        // batches, including any partially filled set, still occupy shreds.
        let new_budget = (self.slot != Some(slot))
            .then_some(u64::from(fec_sets.saturating_sub(RESERVED_FEC_SETS)));
        self.channel_state
            .restart(bank_id, self.capacity, new_budget);
        self.next_sequence = Sequence::default();
        self.flush_boundary = None;
        self.slot = Some(slot);

        if let Some(mut transaction_indexes) = transaction_indexes_lock {
            *transaction_indexes = 0;
        }
    }

    /// Drain all records that have been enqueued or reserved.
    pub fn drain(&mut self) -> impl Iterator<Item = ReservedRecord> + '_ {
        core::iter::from_fn(|| self.try_recv().ok())
    }

    /// Drain all records that were already reserved by senders before shutdown.
    ///
    pub fn drain_after_shutdown(&mut self) -> impl Iterator<Item = ReservedRecord> + '_ {
        self.drain()
    }

    /// All reserved records have been delivered in order.
    pub fn is_safe_to_restart(&self) -> bool {
        self.channel_state.load().allowed_insertions() == self.capacity
    }

    /// Try to receive a record from the channel.
    ///
    /// If a sender has already reserved capacity for this bank, do not report
    /// `Empty` until that sender either enqueues its record or fails. The block creation loop uses
    /// this to avoid completing a block before processing a record that was already admitted.
    pub fn try_recv(&mut self) -> Result<ReservedRecord, TryRecvError> {
        if let Some(record) = self.take_ready() {
            return Ok(record);
        }
        loop {
            match self.receiver.try_recv() {
                Ok(arrival) => {
                    if let Some(record) = self.receive(arrival) {
                        return Ok(record);
                    }
                }

                Err(TryRecvError::Empty) if !self.is_safe_to_restart() => {
                    // A reservation may still be waiting for its record to reach the queue.
                    core::hint::spin_loop();
                }

                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn has_ready_record(&self) -> bool {
        self.pending[self.next_sequence.0].is_some()
    }

    /// Accept an arrival from the inner channel and deliver the next record if ready.
    pub(crate) fn receive(&mut self, arrival: ReservedRecord) -> Option<ReservedRecord> {
        if arrival.sequence == self.next_sequence {
            return Some(self.deliver(arrival));
        }
        let slot = &mut self.pending[arrival.sequence.0];
        debug_assert!(slot.is_none());
        *slot = Some(arrival);
        self.take_ready()
    }

    pub(crate) fn take_ready(&mut self) -> Option<ReservedRecord> {
        let record = self.pending[self.next_sequence.0].take()?;
        Some(self.deliver(record))
    }

    fn deliver(&mut self, mut record: ReservedRecord) -> ReservedRecord {
        self.next_sequence = self.next_sequence.next();
        if self.flush_boundary == Some(self.next_sequence) {
            record.ends_batch = true;
            self.flush_boundary = None;
        }
        self.channel_state.release_insertion();
        record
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
        super::{
            EntryByteBudget, MAX_TAIL_PADDING_PCT, Record, RecordSenderError, ReservedRecord,
            Sequence,
        },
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
                reservations: AtomicU64::new(
                    ReservationState::new(capacity, Sequence::default(), FecBudget::new(0))
                        .closed()
                        .0,
                ),
                active_senders: AtomicU64::new(0),
            }))
        }

        fn enter(&self) -> ActiveSender<'_> {
            self.0.active_senders.fetch_add(1, Ordering::AcqRel);
            ActiveSender(&self.0.active_senders)
        }

        pub(super) fn reserve(&self, record: Record) -> Result<ReservedRecord, RecordSenderError> {
            let _active = self.enter();
            let mut state = self.load();
            loop {
                if state.is_shutdown() {
                    return Err(RecordSenderError::Shutdown);
                }
                if self.0.bank_id.load(Ordering::Acquire) != u64::from(record.bank_id) {
                    return Err(RecordSenderError::InactiveBankId);
                }
                let next = state.reserve_next(&record)?;
                match self.try_update(state, next) {
                    Ok(()) => {
                        return Ok(ReservedRecord {
                            sequence: state.sequence(),
                            ends_batch: next.fec_budget().fullness == 0,
                            record,
                        });
                    }
                    Err(observed) => state = observed,
                }
            }
        }

        pub(super) fn load(&self) -> ReservationState {
            ReservationState(self.0.reservations.load(Ordering::Acquire))
        }

        pub(super) fn end_batch(&self, flush_pending: bool) -> Option<Sequence> {
            let mut state = self.load();
            loop {
                // A worker already ended a batch this interval. Shutdown always seals the tail.
                if state.worker_ended_batch() && !state.is_shutdown() {
                    self.0
                        .reservations
                        .fetch_and(!ReservationState::WORKER_ENDED_BATCH_BIT, Ordering::AcqRel);
                    return None;
                }
                if flush_pending || state.fec_budget().fullness == 0 {
                    return None;
                }
                let sealed = ReservationState(
                    state.0
                        & !(ReservationState::FULLNESS_MASK << ReservationState::FULLNESS_SHIFT)
                        & !(ReservationState::BATCH_SETS_MASK
                            << ReservationState::BATCH_SETS_SHIFT),
                );
                match self.try_update(state, sealed) {
                    Ok(()) => return Some(state.sequence()),
                    Err(observed) => state = observed,
                }
            }
        }

        pub(super) fn shutdown(&self) {
            self.0
                .reservations
                .fetch_or(ReservationState::SHUTDOWN_BIT, Ordering::AcqRel);
        }

        pub(super) fn restart(&self, bank_id: BankId, capacity: u64, new_budget: Option<u64>) {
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
            let fec_sets = new_budget.unwrap_or_else(|| current.fec_budget().remaining_sets);
            self.0.bank_id.store(u64::from(bank_id), Ordering::Release);
            self.0.reservations.store(
                ReservationState::new(capacity, Sequence::default(), FecBudget::new(fec_sets)).0,
                Ordering::Release,
            );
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

    /// Credits return on ordered delivery. FEC sets are spent for the lifetime of the slot.
    ///
    /// ```text
    /// | 63       | 62..58     | 57..47           | 46                 | 45..31       | 30..20        | 19..10   | 9..0    |
    /// | shutdown | batch sets | initial FEC sets | worker ended batch | FEC fullness | FEC sets left | sequence | credits |
    /// ```
    #[derive(Clone, Copy, Debug)]
    pub(super) struct ReservationState(u64);

    impl ReservationState {
        const ALLOWED_INSERTIONS_BITS: u32 = 10;
        pub(super) const MAX_ALLOWED_INSERTIONS: u64 = (1 << Self::ALLOWED_INSERTIONS_BITS) - 1;
        const SHUTDOWN_BIT: u64 = 1 << 63;

        const SEQUENCE_SHIFT: u32 = Self::ALLOWED_INSERTIONS_BITS;
        const FEC_SETS_SHIFT: u32 = Self::SEQUENCE_SHIFT + Sequence::COUNT.ilog2();
        const FEC_SETS_MASK: u64 = (1 << 11) - 1;
        const FULLNESS_SHIFT: u32 = Self::FEC_SETS_SHIFT + 11;
        const FULLNESS_MASK: u64 = (1 << 15) - 1;
        const BATCH_SETS_SHIFT: u32 = 58;
        const BATCH_SETS_MASK: u64 = (Self::SHUTDOWN_BIT - 1) >> Self::BATCH_SETS_SHIFT;
        const INITIAL_FEC_SETS_SHIFT: u32 = 47;
        const WORKER_ENDED_BATCH_BIT: u64 = 1 << 46;

        fn new(allowed_insertions: u64, sequence: Sequence, fec: FecBudget) -> Self {
            const { assert!(FecBudget::SET_BYTES <= Self::FULLNESS_MASK + 1) };
            assert!(fec.initial_sets <= Self::FEC_SETS_MASK);
            debug_assert!(fec.remaining_sets <= fec.initial_sets);
            assert!(allowed_insertions <= Self::MAX_ALLOWED_INSERTIONS);
            Self(
                allowed_insertions
                    | ((sequence.0 as u64) << Self::SEQUENCE_SHIFT)
                    | (fec.remaining_sets << Self::FEC_SETS_SHIFT)
                    | (fec.batch_sets << Self::BATCH_SETS_SHIFT)
                    | (fec.fullness << Self::FULLNESS_SHIFT)
                    | (fec.initial_sets << Self::INITIAL_FEC_SETS_SHIFT),
            )
        }

        pub(super) fn allowed_insertions(self) -> u64 {
            self.0 & Self::MAX_ALLOWED_INSERTIONS
        }

        fn sequence(self) -> Sequence {
            Sequence(((self.0 >> Self::SEQUENCE_SHIFT) as usize) % Sequence::COUNT)
        }

        pub(super) fn entry_byte_budget(self) -> EntryByteBudget {
            let fec = self.fec_budget();
            // The open set has already been charged, but its tail is still usable.
            let tail = if fec.fullness == 0 {
                0
            } else {
                FecBudget::SET_BYTES - fec.fullness
            };
            EntryByteBudget {
                initial: fec.initial_sets * FecBudget::SET_BYTES,
                remaining: fec.remaining_sets * FecBudget::SET_BYTES + tail,
            }
        }

        fn fec_budget(self) -> FecBudget {
            FecBudget {
                initial_sets: (self.0 >> Self::INITIAL_FEC_SETS_SHIFT) & Self::FEC_SETS_MASK,
                remaining_sets: (self.0 >> Self::FEC_SETS_SHIFT) & Self::FEC_SETS_MASK,
                batch_sets: (self.0 >> Self::BATCH_SETS_SHIFT) & Self::BATCH_SETS_MASK,
                fullness: (self.0 >> Self::FULLNESS_SHIFT) & Self::FULLNESS_MASK,
            }
        }

        fn reserve_next(self, record: &Record) -> Result<Self, RecordSenderError> {
            let remaining = self
                .allowed_insertions()
                .checked_sub(1)
                .ok_or(RecordSenderError::Full)?;
            let fec = self.fec_budget().reserve(record.entry_bytes)?;
            let worker_ended_batch = self.worker_ended_batch() || fec.fullness == 0;
            let mut next = Self::new(remaining, self.sequence().next(), fec);
            if worker_ended_batch {
                next.0 |= Self::WORKER_ENDED_BATCH_BIT;
            }
            Ok(next)
        }

        fn worker_ended_batch(self) -> bool {
            self.0 & Self::WORKER_ENDED_BATCH_BIT != 0
        }

        pub(super) fn is_shutdown(self) -> bool {
            self.0 & Self::SHUTDOWN_BIT != 0
        }

        fn closed(self) -> Self {
            Self(self.0 | Self::SHUTDOWN_BIT)
        }
    }

    struct FecBudget {
        // Fixed at restart so a replacement bank paces only the sets it inherited.
        initial_sets: u64,
        remaining_sets: u64,
        // Sets charged to the open batch, including its partially filled set.
        batch_sets: u64,
        // Bytes used in the last charged set, or zero at a batch boundary.
        fullness: u64,
    }

    impl FecBudget {
        const SET_BYTES: u64 = solana_ledger::shred::get_data_shred_bytes_per_batch_typical();

        // Convert the policy to byte thresholds once at compile time.
        const MAX_TAIL_PADDING_BYTES: [u64; MAX_TAIL_PADDING_PCT.len()] = {
            let mut thresholds = [0; MAX_TAIL_PADDING_PCT.len()];
            assert!(thresholds.len() as u64 <= ReservationState::BATCH_SETS_MASK);
            let mut i = 0;
            while i < thresholds.len() {
                let pct = MAX_TAIL_PADDING_PCT[i];
                assert!(pct < 100);
                thresholds[i] = Self::SET_BYTES * pct / 100;
                i += 1;
            }
            thresholds
        };

        fn new(remaining_sets: u64) -> Self {
            Self {
                initial_sets: remaining_sets,
                remaining_sets,
                batch_sets: 0,
                fullness: 0,
            }
        }

        fn reserve(self, entry_bytes: u64) -> Result<Self, RecordSenderError> {
            // The first entry in a batch pays the Vec<Entry> length prefix.
            // A partially filled set was charged by an earlier reservation.
            let offset = if self.fullness == 0 { 8 } else { self.fullness };
            let bytes = entry_bytes
                .checked_add(offset)
                .ok_or(RecordSenderError::FecLimitReached)?;
            let additional_sets = bytes.div_ceil(Self::SET_BYTES) - u64::from(self.fullness != 0);
            let remaining_sets = self
                .remaining_sets
                .checked_sub(additional_sets)
                .ok_or(RecordSenderError::FecLimitReached)?;
            let tail = bytes % Self::SET_BYTES;
            let batch_sets = self.batch_sets + additional_sets;
            let close = tail == 0
                || Self::MAX_TAIL_PADDING_BYTES
                    .get(batch_sets as usize - 1)
                    .is_none_or(|&max_padding| Self::SET_BYTES - tail <= max_padding);
            Ok(Self {
                remaining_sets,
                batch_sets: if close { 0 } else { batch_sets },
                fullness: if close { 0 } else { tail },
                ..self
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn restart_for_test(receiver: &mut RecordReceiver, bank_id: BankId) {
        receiver.restart_for_slot(
            u64::from(bank_id),
            bank_id,
            solana_ledger::shred::MAX_FEC_SETS_PER_SLOT,
        );
    }

    pub(super) fn test_record(bank_id: BankId, num_transactions: usize) -> Record {
        Record {
            bank_id,
            transactions: vec![VersionedTransaction::default(); num_transactions],
            mixin: Hash::default(),
            entry_bytes: 256, // Synthetic entry size for channel tests.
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
        restart_for_test(&mut receiver, BankId::new(1));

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
    fn test_delayed_publication_retains_credits_across_sequence_wrap() {
        let (sender, mut receiver) = record_channels(false);
        let bank_id = BankId::FIRST;
        restart_for_test(&mut receiver, bank_id);
        // Start at sequence 2 so the outstanding reservations span the wrap to 0.
        for _ in 0..2 {
            sender.try_send(test_record(bank_id, 1)).unwrap();
            receiver.try_recv().unwrap();
        }

        let record = test_record(bank_id, 1);
        let first_bytes = record.entry_bytes;
        let reserved = sender.channel_state.reserve(record).unwrap();
        let capacity = receiver.capacity;
        for index in 1..capacity {
            let mut later = test_record(bank_id, 1);
            later.entry_bytes += index;
            sender.try_send(later).unwrap();
            let arrival = receiver.inner().try_recv().unwrap();
            assert!(receiver.receive(arrival).is_none());
        }
        assert!(matches!(
            sender.try_send(test_record(bank_id, 1)),
            Err(RecordSenderError::Full)
        ));

        receiver.shutdown();
        sender.sender.try_send(reserved).unwrap();
        let first = receiver.try_recv().unwrap();
        assert_eq!(first.record.entry_bytes, first_bytes);
        assert_eq!(sender.channel_state.load().allowed_insertions(), 1);
        assert!(receiver.has_ready_record());
        assert!(
            receiver
                .drain_after_shutdown()
                .map(|r| r.record.entry_bytes)
                .eq((1..capacity).map(|i| first.record.entry_bytes + i))
        );
        assert!(receiver.is_safe_to_restart());
    }

    #[test]
    fn test_progressive_batch_thresholds() {
        let (sender, mut receiver) = record_channels(false);
        let bank_id = BankId::FIRST;
        restart_for_test(&mut receiver, bank_id);
        let set_bytes = solana_ledger::shred::get_data_shred_bytes_per_batch_typical();
        let send = |entry_bytes| {
            let mut record = test_record(bank_id, 1);
            record.entry_bytes = entry_bytes;
            sender.try_send(record).unwrap();
        };

        // A timer flush must reset the count before the next batch.
        send(256);
        assert!(!receiver.try_recv().unwrap().ends_batch);
        assert!(receiver.end_open_batch());

        for (i, &padding_pct) in MAX_TAIL_PADDING_PCT.iter().enumerate() {
            let sets = i as u64 + 1;
            let before = sender.entry_byte_budget().remaining;
            let min_tail = (set_bytes * (100 - padding_pct)).div_ceil(100);
            let threshold = (sets - 1) * set_bytes + min_tail;
            // Include the batch length prefix and stop one byte short.
            send(threshold - 8 - 1);
            assert!(!receiver.try_recv().unwrap().ends_batch);
            send(1);
            assert!(receiver.try_recv().unwrap().ends_batch);
            assert_eq!(
                sender.entry_byte_budget().remaining,
                before - sets * set_bytes
            );
        }

        // Keep the padding above every threshold until the first unlisted set.
        send(256);
        for _ in MAX_TAIL_PADDING_PCT {
            assert!(!receiver.try_recv().unwrap().ends_batch);
            send(set_bytes);
        }
        assert!(receiver.try_recv().unwrap().ends_batch);
    }

    #[test]
    fn test_batch_timeout_with_outstanding_reservation() {
        let (sender, mut receiver) = record_channels(false);
        let bank_id = BankId::FIRST;
        receiver.restart_for_slot(10, bank_id, 7); // Three sets available for entries.
        let send = || sender.try_send(test_record(bank_id, 1));
        let mut full = test_record(bank_id, 1);
        full.entry_bytes = solana_ledger::shred::get_data_shred_bytes_per_batch_typical() - 8;
        let full = sender.channel_state.reserve(full).unwrap();
        send().unwrap();
        // The worker closed the first batch but hasn't published it. Leave the second open.
        assert!(!receiver.end_open_batch());
        sender.sender.try_send(full).unwrap();
        assert!(receiver.try_recv().unwrap().ends_batch);
        assert!(!receiver.try_recv().unwrap().ends_batch);

        let delayed = sender
            .channel_state
            .reserve(test_record(bank_id, 1))
            .unwrap();
        assert!(!receiver.end_open_batch());
        // The next entry reserves a fresh set and arrives before the old batch's last entry.
        send().unwrap();
        assert!(!receiver.end_open_batch()); // Keep the original flush boundary.
        let arrival = receiver.inner().try_recv().unwrap();
        assert!(receiver.receive(arrival).is_none());
        sender.sender.try_send(delayed).unwrap();
        assert!(receiver.try_recv().unwrap().ends_batch);
        assert!(!receiver.try_recv().unwrap().ends_batch);

        // With all reservations delivered, the timeout needs a standalone flush.
        assert!(receiver.end_open_batch());
        assert!(!receiver.end_open_batch());
        assert!(matches!(send(), Err(RecordSenderError::FecLimitReached)));
    }

    #[test]
    fn test_fec_admission_across_restarts() {
        let (sender, mut receiver) = record_channels(false);
        let send = |bank_id, entry_bytes| {
            let mut record = test_record(bank_id, 1);
            record.entry_bytes = entry_bytes;
            sender.try_send(record)
        };
        let set_bytes = solana_ledger::shred::get_data_shred_bytes_per_batch_typical();
        let bank_id = BankId::new(1);
        receiver.restart_for_slot(10, bank_id, 6); // Two sets available for entries.
        assert_eq!(sender.entry_byte_budget().remaining, 2 * set_bytes);
        // Reserve the first entry but delay publication. Its prefix spills into the second set.
        let mut first = test_record(bank_id, 1);
        first.entry_bytes = set_bytes;
        let first = sender.channel_state.reserve(first).unwrap();
        let budget = sender.entry_byte_budget();
        assert_eq!(budget.initial, 2 * set_bytes);
        assert_eq!(budget.remaining, set_bytes - 8);
        assert!(matches!(
            send(bank_id, set_bytes),
            Err(RecordSenderError::FecLimitReached)
        ));
        send(bank_id, set_bytes - 9).unwrap(); // One padding byte closes the batch.
        assert!(matches!(
            send(bank_id, 1),
            Err(RecordSenderError::FecLimitReached)
        ));
        assert_eq!(sender.entry_byte_budget().remaining, 0);
        let second = receiver.inner().try_recv().unwrap();
        assert!(receiver.receive(second).is_none());
        sender.sender.try_send(first).unwrap();
        receiver.shutdown();
        assert!(
            receiver
                .drain_after_shutdown()
                .map(|record| record.ends_batch)
                .eq([false, true])
        );
        let replacement = BankId::new(2);
        receiver.restart_for_slot(10, replacement, 6);
        assert_eq!(sender.entry_byte_budget().initial, 0);
        assert!(matches!(
            send(replacement, 1),
            Err(RecordSenderError::FecLimitReached)
        ));
        let next = BankId::new(3);
        receiver.restart_for_slot(11, next, 6);
        assert_eq!(sender.entry_byte_budget().initial, 2 * set_bytes);
        send(next, 1).unwrap();
        // UpdateParent seals this partial set. Only one fresh set remains after handover.
        receiver.shutdown();
        assert!(
            receiver
                .drain_after_shutdown()
                .map(|r| r.ends_batch)
                .eq([false])
        );
        let replacement = BankId::new(4);
        receiver.restart_for_slot(11, replacement, 6);
        let budget = sender.entry_byte_budget();
        assert_eq!(budget.initial, set_bytes);
        assert_eq!(budget.remaining, set_bytes);
        send(replacement, set_bytes - 8).unwrap();
        let budget = sender.entry_byte_budget();
        assert_eq!(budget.initial, set_bytes);
        assert_eq!(budget.remaining, 0);
        assert!(receiver.try_recv().unwrap().ends_batch);
        assert!(matches!(
            send(replacement, 1),
            Err(RecordSenderError::FecLimitReached)
        ));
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
        restart_for_test(&mut receiver, BankId::new(1));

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
        super::{
            tests::{restart_for_test, test_record},
            *,
        },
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
                restart_for_test(&mut receiver, current_bank_id);
                let mut receives = 0;
                while receives < ITERATIONS_PER_RUN {
                    if receiver.is_shutdown() && receiver.is_safe_to_restart() {
                        current_bank_id = bank_ids.next();
                        restart_for_test(&mut receiver, current_bank_id);
                    }

                    if let Ok(record) = receiver.try_recv() {
                        assert!(
                            record.record.bank_id == current_bank_id,
                            "bank_id mismatch!"
                        );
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
                restart_for_test(&mut receiver, BankId::new(0));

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
                restart_for_test(&mut receiver, BankId::new(0));

                // Model a sender that reserved capacity before shutdown but
                // has not yet enqueued its record on the inner channel.
                let record = test_record(BankId::new(0), 1);
                let reserved = sender.channel_state.reserve(record).unwrap();
                assert!(receiver.inner().is_empty());
                assert!(!receiver.is_safe_to_restart());

                let inner_sender = sender.sender.clone();
                shuttle::thread::spawn(move || {
                    inner_sender.try_send(reserved).unwrap();
                });

                receiver.shutdown();
                assert!(!receiver.is_safe_to_restart());
                let records: Vec<_> = receiver.drain_after_shutdown().collect();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].record.bank_id, BankId::new(0));
                assert!(receiver.is_safe_to_restart());
            },
            NUM_TEST_RUNS,
        )
    }
}
