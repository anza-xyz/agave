use {
    super::batch_id_generator::BatchIdGenerator,
    crate::banking_stage::scheduler_messages::TransactionBatchId,
    agave_scheduling_utils::thread_aware_account_locks::ThreadId,
    solana_cost_model::transaction_cost::TrackedCost, std::collections::HashMap,
};

/// Tracks the number of transactions that are in flight for each thread.
pub struct InFlightTracker {
    num_in_flight_per_thread: Vec<usize>,
    cus_in_flight_per_thread: Vec<u64>,
    allocation_in_flight: u64,
    entry_bytes_in_flight: u64,
    batches: HashMap<TransactionBatchId, BatchEntry>,
    batch_id_generator: BatchIdGenerator,
}

struct BatchEntry {
    thread_id: ThreadId,
    num_transactions: usize,
    cost: TrackedCost,
    entry_bytes: u64,
}

impl InFlightTracker {
    pub fn new(num_threads: usize) -> Self {
        Self {
            num_in_flight_per_thread: vec![0; num_threads],
            cus_in_flight_per_thread: vec![0; num_threads],
            allocation_in_flight: 0,
            entry_bytes_in_flight: 0,
            batches: HashMap::new(),
            batch_id_generator: BatchIdGenerator::default(),
        }
    }

    /// Returns the number of transactions that are in flight for each thread.
    pub fn num_in_flight_per_thread(&self) -> &[usize] {
        &self.num_in_flight_per_thread
    }

    /// Returns the number of cus that are in flight for each thread.
    pub fn cus_in_flight_per_thread(&self) -> &[u64] {
        &self.cus_in_flight_per_thread
    }

    pub fn allocation_in_flight(&self) -> u64 {
        self.allocation_in_flight
    }

    pub fn entry_bytes_in_flight(&self) -> u64 {
        self.entry_bytes_in_flight
    }

    /// Returns true if any batches are still in flight.
    pub fn has_in_flight_transactions(&self) -> bool {
        !self.batches.is_empty()
    }

    /// Tracks the transactions and their reserved costs in flight for the `thread_id`.
    /// Returns a `TransactionBatchId` that can be used to stop tracking the batch
    /// when it is complete.
    pub fn track_batch(
        &mut self,
        num_transactions: usize,
        cost: TrackedCost,
        entry_bytes: u64,
        thread_id: ThreadId,
    ) -> TransactionBatchId {
        let batch_id = self.batch_id_generator.next();
        self.num_in_flight_per_thread[thread_id] += num_transactions;
        self.cus_in_flight_per_thread[thread_id] += cost.cost;
        self.allocation_in_flight = self
            .allocation_in_flight
            .saturating_add(cost.allocated_accounts_data_size);
        self.entry_bytes_in_flight = self.entry_bytes_in_flight.saturating_add(entry_bytes);
        self.batches.insert(
            batch_id,
            BatchEntry {
                thread_id,
                num_transactions,
                cost,
                entry_bytes,
            },
        );

        batch_id
    }

    /// Stop tracking the batch with given `batch_id`.
    /// Removes the number of transactions for the scheduled thread.
    /// Returns the thread id that the batch was scheduled on.
    ///
    /// # Panics
    /// Panics if the batch id does not exist in the tracker.
    pub fn complete_batch(&mut self, batch_id: TransactionBatchId) -> ThreadId {
        let Some(BatchEntry {
            thread_id,
            num_transactions,
            cost,
            entry_bytes,
        }) = self.batches.remove(&batch_id)
        else {
            panic!("batch id {batch_id} is not being tracked");
        };
        self.num_in_flight_per_thread[thread_id] -= num_transactions;
        self.cus_in_flight_per_thread[thread_id] -= cost.cost;
        self.allocation_in_flight = self
            .allocation_in_flight
            .saturating_sub(cost.allocated_accounts_data_size);
        self.entry_bytes_in_flight = self.entry_bytes_in_flight.saturating_sub(entry_bytes);

        thread_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "is not being tracked")]
    fn test_in_flight_tracker_untracked_batch() {
        let mut in_flight_tracker = InFlightTracker::new(2);
        in_flight_tracker.complete_batch(TransactionBatchId::new(5));
    }

    #[test]
    fn test_in_flight_tracker() {
        let mut in_flight_tracker = InFlightTracker::new(2);
        assert!(!in_flight_tracker.has_in_flight_transactions());

        // Add a batch with 2 transactions, 10 kCUs to thread 0.
        let batch_id_0 = in_flight_tracker.track_batch(
            2,
            TrackedCost {
                cost: 10_000,
                allocated_accounts_data_size: 100,
            },
            300,
            0,
        );
        assert!(in_flight_tracker.has_in_flight_transactions());
        assert_eq!(in_flight_tracker.num_in_flight_per_thread(), &[2, 0]);
        assert_eq!(in_flight_tracker.cus_in_flight_per_thread(), &[10_000, 0]);

        // Add a batch with 1 transaction, 15 kCUs to thread 1.
        let batch_id_1 = in_flight_tracker.track_batch(
            1,
            TrackedCost {
                cost: 15_000,
                allocated_accounts_data_size: 200,
            },
            500,
            1,
        );
        assert_eq!(in_flight_tracker.num_in_flight_per_thread(), &[2, 1]);
        assert_eq!(in_flight_tracker.allocation_in_flight, 300);
        assert_eq!(in_flight_tracker.entry_bytes_in_flight, 800);
        assert_eq!(
            in_flight_tracker.cus_in_flight_per_thread(),
            &[10_000, 15_000]
        );

        in_flight_tracker.complete_batch(batch_id_0);
        assert_eq!(in_flight_tracker.entry_bytes_in_flight, 500);
        assert_eq!(in_flight_tracker.num_in_flight_per_thread(), &[0, 1]);
        assert_eq!(in_flight_tracker.cus_in_flight_per_thread(), &[0, 15_000]);

        in_flight_tracker.complete_batch(batch_id_1);
        assert!(!in_flight_tracker.has_in_flight_transactions());
        assert_eq!(in_flight_tracker.allocation_in_flight, 0);
        assert_eq!(in_flight_tracker.num_in_flight_per_thread(), &[0, 0]);
        assert_eq!(in_flight_tracker.cus_in_flight_per_thread(), &[0, 0]);
    }
}
