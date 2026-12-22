use {
    super::{transaction_priority_id::TransactionPriorityId, transaction_state::TransactionState},
    crate::banking_stage::scheduler_messages::TransactionId,
    agave_transaction_view::resolved_transaction_view::ResolvedTransactionView,
    slab::{Slab, VacantEntry},
    solana_perf::packet::bytes::Bytes,
    solana_pubkey::{Pubkey, PubkeyHasherBuilder},
    solana_runtime_transaction::{
        runtime_transaction::RuntimeTransaction, transaction_with_meta::StaticTransactionWithMeta,
    },
    std::{
        collections::{BTreeSet, HashMap, hash_map::Entry},
        iter::Rev,
        ops::Bound,
    },
};

/// This structure will hold `TransactionState` for the entirety of a
/// transaction's lifetime in the scheduler and BankingStage as a whole.
///
/// Transaction Lifetime:
/// 1. Received from `SigVerify` by `BankingStage`
/// 2. Inserted into `TransactionStateContainer` by `BankingStage`
/// 3. Popped in priority-order by scheduler, and transitioned to `Pending` state
/// 4. Processed by `ConsumeWorker`
///    a. If consumed, remove `Pending` state from the `TransactionStateContainer`
///    b. If retryable, transition back to `Unprocessed` state.
///    Re-insert to the queue, and return to step 3.
///
/// The structure is composed of two main components:
/// 1. A priority queue of wrapped `TransactionId`s, which are used to
///    order transactions by priority for selection by the scheduler.
/// 2. A map of `TransactionId` to `TransactionState`, which is used to
///    track the state of each transaction.
///
/// When `Pending`, the associated `TransactionId` is not in the queue, but
/// is still in the map.
/// The entry in the map should exist before insertion into the queue, and be
/// be removed only after the id is removed from the queue.
///
/// The container maintains a fixed capacity. If the queue is full when pushing
/// a new transaction, the lowest priority transaction will be dropped.
pub(crate) struct TransactionStateContainer<Tx: StaticTransactionWithMeta> {
    capacity: usize,
    priority_queue: BTreeSet<TransactionPriorityId>,
    id_to_transaction_state: Slab<TransactionState<Tx>>,
    next_arrival_order: u64,
    held_transactions: Vec<TransactionPriorityId>,
    nonces_in_use: HashMap<Pubkey, TransactionPriorityId, PubkeyHasherBuilder>,
}

pub(crate) trait StateContainer<Tx: StaticTransactionWithMeta> {
    /// Create a new `TransactionStateContainer` with the given capacity.
    fn with_capacity(capacity: usize) -> Self;

    fn queue_size(&self) -> usize;

    fn buffer_size(&self) -> usize;

    /// Returns true if the queue is empty.
    fn is_empty(&self) -> bool;

    /// Get the top transaction id in the priority queue.
    fn pop(&mut self) -> Option<TransactionPriorityId>;

    /// Get mutable transaction state by id.
    fn get_mut_transaction_state(&mut self, id: TransactionId)
    -> Option<&mut TransactionState<Tx>>;

    /// Get reference to `SanitizedTransactionTTL` by id.
    /// Panics if the transaction does not exist.
    fn get_transaction(&self, id: TransactionId) -> Option<&Tx>;

    /// Retries a transaction - inserts transaction back into map.
    /// This transitions the transaction to `Unprocessed` state.
    fn retry_transaction(
        &mut self,
        transaction_id: TransactionId,
        transaction: Tx,
        immediately_retryable: bool,
    ) {
        let transaction_state = self
            .get_mut_transaction_state(transaction_id)
            .expect("transaction must exist");
        let priority_id = TransactionPriorityId::new(
            transaction_state.priority(),
            transaction_state.arrival_order(),
            transaction_id,
        );
        transaction_state.retry_transaction(transaction);

        if immediately_retryable {
            self.push_ids_into_queue(std::iter::once(priority_id));
        } else {
            self.hold_transaction(priority_id);
        }
    }

    /// Pushes transaction ids into the priority queue. If the queue if full,
    /// the lowest priority transactions will be dropped (removed from the
    /// queue and map) **after** all ids have been pushed.
    /// Returns the number of dropped transactions.
    fn push_ids_into_queue(
        &mut self,
        priority_ids: impl Iterator<Item = TransactionPriorityId>,
    ) -> usize;

    /// Hold the tarnsaction until the next flush (next slot).
    fn hold_transaction(&mut self, priority_id: TransactionPriorityId);

    /// Remove transaction by id.
    fn remove_by_id(&mut self, id: TransactionId);

    fn flush_held_transactions(&mut self);

    fn get_min_max_priority(&self) -> Option<(u64, u64)>;

    /// Return an iterator over priority IDs strictly below `cursor` in descending order,
    /// or all IDs in descending order if `cursor` is `None`.
    fn recheck_iter(
        &self,
        cursor: Option<&TransactionPriorityId>,
    ) -> Rev<std::collections::btree_set::Range<'_, TransactionPriorityId>>;

    fn is_queued(&self, id: &TransactionPriorityId) -> bool;

    fn get_nonce_transaction_priority_id(
        &self,
        nonce_address: &Pubkey,
    ) -> Option<&TransactionPriorityId>;

    fn set_nonce_transaction_priority_id(
        &mut self,
        nonce_address: &Pubkey,
        priority_id: TransactionPriorityId,
    );
}

// Extra capacity is added to avoid reallocation because each new transaction
// is added to the slab before anything can be evicted from a full queue.
pub(crate) const EXTRA_CAPACITY: usize = 1;

impl<Tx: StaticTransactionWithMeta> StateContainer<Tx> for TransactionStateContainer<Tx> {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            priority_queue: BTreeSet::new(),
            id_to_transaction_state: Slab::with_capacity(capacity + EXTRA_CAPACITY),
            next_arrival_order: 0,
            held_transactions: Vec::with_capacity(capacity),
            nonces_in_use: HashMap::with_hasher(PubkeyHasherBuilder::default()),
        }
    }

    fn queue_size(&self) -> usize {
        self.priority_queue.len()
    }

    fn buffer_size(&self) -> usize {
        self.id_to_transaction_state.len()
    }

    fn is_empty(&self) -> bool {
        self.priority_queue.is_empty()
    }

    fn pop(&mut self) -> Option<TransactionPriorityId> {
        self.priority_queue.pop_last()
    }

    fn get_mut_transaction_state(
        &mut self,
        id: TransactionId,
    ) -> Option<&mut TransactionState<Tx>> {
        self.id_to_transaction_state.get_mut(id)
    }

    fn get_transaction(&self, id: TransactionId) -> Option<&Tx> {
        self.id_to_transaction_state
            .get(id)
            .map(|state| state.transaction())
    }

    fn push_ids_into_queue(
        &mut self,
        priority_ids: impl Iterator<Item = TransactionPriorityId>,
    ) -> usize {
        for id in priority_ids {
            self.priority_queue.insert(id);
        }

        // The number of items in the `id_to_transaction_state` map is
        // greater than or equal to the number of elements in the queue.
        // To avoid the map going over capacity, we use the length of the
        // map here instead of the queue.
        let num_dropped = self
            .id_to_transaction_state
            .len()
            .saturating_sub(self.capacity);

        for _ in 0..num_dropped {
            let priority_id = self.priority_queue.pop_first().expect("queue is not empty");
            self.remove_state(priority_id.id);
        }

        num_dropped
    }

    fn hold_transaction(&mut self, priority_id: TransactionPriorityId) {
        self.held_transactions.push(priority_id);
    }

    fn remove_by_id(&mut self, id: TransactionId) {
        let priority_id = self.remove_state(id);
        // Remove from queue if present. May not be present if the transaction was already popped
        // (in-flight/scheduling).
        self.priority_queue.remove(&priority_id);
    }

    fn flush_held_transactions(&mut self) {
        let mut held_transactions = core::mem::take(&mut self.held_transactions);
        self.push_ids_into_queue(held_transactions.drain(..));
        core::mem::swap(&mut self.held_transactions, &mut held_transactions);
    }

    fn get_min_max_priority(&self) -> Option<(u64, u64)> {
        let min = self.priority_queue.first()?.priority;
        let max = self.priority_queue.last().unwrap().priority;

        Some((min, max))
    }

    fn recheck_iter(
        &self,
        cursor: Option<&TransactionPriorityId>,
    ) -> Rev<std::collections::btree_set::Range<'_, TransactionPriorityId>> {
        match cursor {
            None => self.priority_queue.range(..).rev(),
            Some(cursor) => self
                .priority_queue
                .range((Bound::Unbounded, Bound::Excluded(cursor)))
                .rev(),
        }
    }

    fn is_queued(&self, id: &TransactionPriorityId) -> bool {
        self.priority_queue.contains(id)
    }

    fn get_nonce_transaction_priority_id(
        &self,
        nonce_address: &Pubkey,
    ) -> Option<&TransactionPriorityId> {
        self.nonces_in_use.get(nonce_address)
    }

    fn set_nonce_transaction_priority_id(
        &mut self,
        nonce_address: &Pubkey,
        priority_id: TransactionPriorityId,
    ) {
        self.nonces_in_use.insert(*nonce_address, priority_id);
        if let Some(state) = self.id_to_transaction_state.get_mut(priority_id.id) {
            state.set_nonce_address(Some(*nonce_address))
        } else {
            debug_assert!(false, "transaction must exist");
        }
    }
}

impl<Tx: StaticTransactionWithMeta> TransactionStateContainer<Tx> {
    /// Insert into the map, but NOT into the priority queue.
    /// Returns the priority id of the inserted transaction.
    pub(crate) fn insert_map_only(
        &mut self,
        mut state: TransactionState<Tx>,
    ) -> TransactionPriorityId {
        let arrival_order = self.next_arrival_order;
        self.next_arrival_order = self.next_arrival_order.wrapping_add(1);
        state.set_arrival_order(arrival_order);
        let priority = state.priority();
        let entry = self.get_vacant_map_entry();
        let transaction_id = entry.key();
        entry.insert(state);
        TransactionPriorityId::new(priority, arrival_order, transaction_id)
    }

    /// Insert a new transaction into the container's queues and maps.
    /// Returns `true` if a packet was dropped due to capacity limits.
    #[cfg(test)]
    pub(crate) fn insert_new_transaction(
        &mut self,
        transaction: Tx,
        max_age: crate::banking_stage::scheduler_messages::MaxAge,
        priority: u64,
        cost: u64,
    ) -> bool {
        let priority_id = self.insert_map_only(TransactionState::new(
            transaction,
            max_age,
            priority,
            solana_cost_model::transaction_cost::TrackedCost {
                cost,
                ..solana_cost_model::transaction_cost::TrackedCost::default()
            },
        ));

        self.push_ids_into_queue(std::iter::once(priority_id)) > 0
    }

    fn get_vacant_map_entry(&mut self) -> VacantEntry<'_, TransactionState<Tx>> {
        assert!(self.id_to_transaction_state.len() < self.id_to_transaction_state.capacity());
        self.id_to_transaction_state.vacant_entry()
    }

    fn remove_state(&mut self, id: TransactionId) -> TransactionPriorityId {
        let state = self.id_to_transaction_state.remove(id);
        let priority_id = TransactionPriorityId::new(state.priority(), state.arrival_order(), id);

        if let Some(nonce_address) = state.nonce_address()
            && let Entry::Occupied(entry) = self.nonces_in_use.entry(*nonce_address)
            && *entry.get() == priority_id
        {
            entry.remove();
        }

        priority_id
    }
}

pub(crate) type RuntimeTransactionView = RuntimeTransaction<ResolvedTransactionView<Bytes>>;
pub(crate) type TransactionViewState = TransactionState<RuntimeTransactionView>;
pub(crate) type TransactionViewStateContainer = TransactionStateContainer<RuntimeTransactionView>;

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::banking_stage::scheduler_messages::MaxAge,
        agave_feature_set::FeatureSet,
        agave_transaction_view::transaction_view::SanitizedTransactionView,
        solana_compute_budget_interface::ComputeBudgetInstruction,
        solana_cost_model::transaction_cost::TrackedCost,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_message::Message,
        solana_perf::packet::BytesPacket,
        solana_runtime_transaction::transaction_limits::{
            AccountLockLimitSource, TransactionAccountLockLimits,
        },
        solana_signer::Signer,
        solana_system_interface::instruction as system_instruction,
        solana_transaction::{
            Transaction,
            sanitized::{MessageHash, SanitizedTransaction},
        },
        std::collections::HashSet,
    };

    /// Returns (transaction_ttl, priority, cost)
    fn test_transaction(
        priority: u64,
    ) -> (
        RuntimeTransaction<SanitizedTransaction>,
        MaxAge,
        u64,
        TrackedCost,
    ) {
        let from_keypair = Keypair::new();
        let ixs = vec![
            system_instruction::transfer(&from_keypair.pubkey(), &solana_pubkey::new_rand(), 1),
            ComputeBudgetInstruction::set_compute_unit_price(priority),
        ];
        let message = Message::new(&ixs, Some(&from_keypair.pubkey()));
        let tx = RuntimeTransaction::from_transaction_for_tests(Transaction::new(
            &[&from_keypair],
            message,
            Hash::default(),
        ));
        const TEST_TRANSACTION_COST: u64 = 5000;
        (
            tx,
            MaxAge::MAX,
            priority,
            TrackedCost {
                cost: TEST_TRANSACTION_COST,
                ..TrackedCost::default()
            },
        )
    }

    fn push_to_container(
        container: &mut TransactionStateContainer<RuntimeTransaction<SanitizedTransaction>>,
        num: usize,
    ) {
        for priority in 0..num as u64 {
            let (transaction, max_age, priority, cost) = test_transaction(priority);
            container.insert_new_transaction(transaction, max_age, priority, cost.cost);
        }
    }

    #[test]
    fn test_is_empty() {
        let mut container = TransactionStateContainer::with_capacity(1);
        assert!(container.is_empty());

        push_to_container(&mut container, 1);
        assert!(!container.is_empty());
    }

    #[test]
    fn test_priority_queue_capacity() {
        let mut container = TransactionStateContainer::with_capacity(1);
        push_to_container(&mut container, 5);

        assert_eq!(container.priority_queue.len(), 1);
        assert_eq!(container.id_to_transaction_state.len(), 1);
        assert_eq!(
            container
                .id_to_transaction_state
                .iter()
                .map(|ts| ts.1.priority())
                .next()
                .unwrap(),
            4
        );
    }

    #[test]
    fn test_equal_priority_transactions_are_fifo_across_slab_reuse() {
        let mut container = TransactionStateContainer::with_capacity(2);
        let mut priority_ids = Vec::new();

        for _ in 0..2 {
            let (transaction, max_age, priority, cost) = test_transaction(1);
            let priority_id = container.insert_map_only(TransactionState::new(
                transaction,
                max_age,
                priority,
                cost,
            ));
            container.push_ids_into_queue(std::iter::once(priority_id));
            priority_ids.push(priority_id);
        }

        let removed = priority_ids[1];
        container.remove_by_id(removed.id);

        let (transaction, max_age, priority, cost) = test_transaction(1);
        let priority_id =
            container.insert_map_only(TransactionState::new(transaction, max_age, priority, cost));
        assert_eq!(priority_id.id, removed.id);
        container.push_ids_into_queue(std::iter::once(priority_id));

        assert_eq!(container.pop().unwrap(), priority_ids[0]);
        assert_eq!(container.pop().unwrap(), priority_id);
    }

    #[test]
    fn test_equal_priority_capacity_drops_newest_transaction() {
        let mut container = TransactionStateContainer::with_capacity(2);
        let mut priority_ids = Vec::new();

        for expected_drops in [0, 0, 1] {
            let (transaction, max_age, priority, cost) = test_transaction(1);
            let priority_id = container.insert_map_only(TransactionState::new(
                transaction,
                max_age,
                priority,
                cost,
            ));
            assert_eq!(
                container.push_ids_into_queue(std::iter::once(priority_id)),
                expected_drops,
            );
            priority_ids.push(priority_id);
        }

        assert!(container.get_transaction(priority_ids[2].id).is_none());
        assert_eq!(container.pop().unwrap(), priority_ids[0]);
        assert_eq!(container.pop().unwrap(), priority_ids[1]);
    }

    #[test]
    fn test_get_mut_transaction_state() {
        let mut container = TransactionStateContainer::with_capacity(5);
        push_to_container(&mut container, 5);

        let existing_id = 3;
        let non_existing_id = 7;
        assert!(container.get_mut_transaction_state(existing_id).is_some());
        assert!(container.get_mut_transaction_state(existing_id).is_some());
        assert!(
            container
                .get_mut_transaction_state(non_existing_id)
                .is_none()
        );
    }

    #[test]
    fn test_view_push_ids_to_queue() {
        let mut container = TransactionViewStateContainer::with_capacity(2);

        let reserved_addresses = HashSet::default();
        let packet_parser = |data, priority, cost| {
            let view = SanitizedTransactionView::try_new_sanitized(data).unwrap();
            let view = RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(
                view,
                MessageHash::Compute,
            )
            .unwrap();
            let view = RuntimeTransaction::<ResolvedTransactionView<_>>::try_new(
                view,
                None,
                &reserved_addresses,
                TransactionAccountLockLimits::new(AccountLockLimitSource::Features(
                    &FeatureSet::all_enabled(),
                )),
            )
            .unwrap();

            TransactionState::new(view, MaxAge::MAX, priority, cost)
        };

        // Push 2 transactions into the queue so buffer is full.
        for priority in [4, 5] {
            let (transaction, _max_age, priority, cost) = test_transaction(priority);
            let data = BytesPacket::from_data(transaction.to_versioned_transaction())
                .unwrap()
                .buffer()
                .clone();
            let priority_id = container.insert_map_only(packet_parser(data, priority, cost));
            assert_eq!(
                container.push_ids_into_queue(std::iter::once(priority_id)),
                0
            );
        }

        // Push 5 additional packets in. 5 should be dropped.
        for priority in [10, 11, 12, 1, 2] {
            let (transaction, _max_age, priority, cost) = test_transaction(priority);
            let data = BytesPacket::from_data(transaction.to_versioned_transaction())
                .unwrap()
                .buffer()
                .clone();
            let priority_id = container.insert_map_only(packet_parser(data, priority, cost));
            assert_eq!(
                container.push_ids_into_queue(std::iter::once(priority_id)),
                1,
            );
        }
        assert_eq!(container.pop().unwrap().priority, 12);
        assert_eq!(container.pop().unwrap().priority, 11);
        assert!(container.pop().is_none());

        // Container now has no items in the queue, but still has 5 items in the map.
        // If we attempt to push additional transactions to the queue, they
        // are rejected regardless of their priority.
        let priority = u64::MAX;
        let (transaction, _max_age, priority, cost) = test_transaction(priority);
        let data = BytesPacket::from_data(transaction.to_versioned_transaction())
            .unwrap()
            .buffer()
            .clone();
        let priority_id = container.insert_map_only(packet_parser(data, priority, cost));
        assert_eq!(
            container.push_ids_into_queue(std::iter::once(priority_id)),
            1
        );
        assert!(container.pop().is_none());
    }

    #[test]
    fn test_recheck_iter_descends() {
        let mut container = TransactionStateContainer::with_capacity(8);
        for priority in [5, 10, 5, 1] {
            let (transaction, max_age, priority, cost) = test_transaction(priority);
            container.insert_new_transaction(transaction, max_age, priority, cost.cost);
        }

        let seen_priorities: Vec<_> = container.recheck_iter(None).map(|id| id.priority).collect();
        assert_eq!(seen_priorities, vec![10, 5, 5, 1]);

        // With a cursor, should return items strictly below it.
        let cursor = *container.recheck_iter(None).next().unwrap();
        assert_eq!(cursor.priority, 10);
        let remaining: Vec<_> = container
            .recheck_iter(Some(&cursor))
            .map(|id| id.priority)
            .collect();
        assert_eq!(remaining, vec![5, 5, 1]);
    }

    #[test]
    fn test_recheck_iter_wraps_from_top_after_exhaustion() {
        let mut container = TransactionStateContainer::with_capacity(4);
        for priority in [10, 5] {
            let (transaction, max_age, priority, cost) = test_transaction(priority);
            container.insert_new_transaction(transaction, max_age, priority, cost.cost);
        }

        // Walk the full iterator and remember the last (lowest) cursor.
        let mut cursor = None;
        for id in container.recheck_iter(None) {
            cursor = Some(*id);
        }
        let cursor = cursor.unwrap();
        assert_eq!(cursor.priority, 5);

        // Starting below the last item should yield nothing.
        let remaining: Vec<_> = container.recheck_iter(Some(&cursor)).collect();
        assert!(remaining.is_empty());

        // A fresh sweep should wrap back to the highest priority.
        let wrapped = container.recheck_iter(None).next().unwrap();
        assert_eq!(wrapped.priority, 10);
    }

    #[test]
    fn test_remove_by_id_removes_from_queue() {
        let mut container = TransactionStateContainer::with_capacity(4);
        for priority in [7, 3] {
            let (transaction, max_age, priority, cost) = test_transaction(priority);
            container.insert_new_transaction(transaction, max_age, priority, cost.cost);
        }

        let (highest, lowest) = (
            *container.priority_queue.last().unwrap(),
            *container.priority_queue.first().unwrap(),
        );

        // Removing an in-queue transaction drops it from both structures.
        container.remove_by_id(highest.id);
        assert!(!container.priority_queue.contains(&highest));
        assert_eq!(container.queue_size(), 1);
        assert!(container.get_transaction(highest.id).is_none());

        // Removing after pop should still clean up the map even if not in queue.
        let popped = container.pop().unwrap();
        assert_eq!(popped, lowest);
        container.remove_by_id(popped.id);
        assert!(container.get_transaction(popped.id).is_none());
        assert!(container.is_empty());
    }
}
