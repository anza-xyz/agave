use {
    super::{
        in_flight_tracker::InFlightTracker,
        scheduler::{Scheduler, SchedulingBudget, SchedulingSummary},
        scheduler_common::{
            SchedulingCommon, TransactionSchedulingError, TransactionSchedulingInfo, select_thread,
        },
        scheduler_error::SchedulerError,
        transaction_priority_id::TransactionPriorityId,
        transaction_state::TransactionState,
        transaction_state_container::StateContainer,
    },
    crate::banking_stage::{
        consumer::{
            ENTRY_OVERHEAD_BYTES, SERIALIZED_ENTRIES_OVERHEAD, TARGET_NUM_TRANSACTIONS_PER_BATCH,
        },
        scheduler_messages::{ConsumeWork, FinishedConsumeWork},
    },
    agave_scheduling_utils::thread_aware_account_locks::{
        ThreadAwareAccountLocks, ThreadId, ThreadSet, TryLockError,
    },
    crossbeam_channel::{Receiver, Sender},
    solana_clock::Slot,
    solana_cost_model::{block_cost_limits::MAX_BLOCK_UNITS, transaction_cost::TrackedCost},
    solana_ledger::shred::get_data_shred_bytes_per_batch_typical,
    solana_runtime_transaction::transaction_with_meta::TransactionWithMeta,
    std::num::Saturating,
};

// 15% of a batch is chosen as a target. If all entries are within this bound, the
// maximum padding in a batch is 15%. 15% is also chosen because it is close to the
// maximum transaction size (4096 / ~13% batch size).
const DEFAULT_TARGET_ENTRY_BYTES_PER_BATCH: u64 =
    get_data_shred_bytes_per_batch_typical() * 15 / 100;

impl SchedulingBudget {
    fn subtract_in_flight(&mut self, tracker: &InFlightTracker) {
        self.compute_units = self
            .compute_units
            .saturating_sub(tracker.cus_in_flight_per_thread().iter().sum());
        // The bank may already have reserved some in-flight bytes. Count both
        // until completion so unreserved batches cannot overshoot the target.
        self.allocated_accounts_data_size = self
            .allocated_accounts_data_size
            .saturating_sub(tracker.allocation_in_flight());
        self.entry_bytes = self
            .entry_bytes
            .saturating_sub(tracker.entry_bytes_in_flight());
    }

    fn can_schedule(&self) -> bool {
        // CU pacing allows the last transaction to exceed the target so we
        // don't skip higher-priority transactions in favor of cheaper ones.
        self.compute_units > 0 && self.entry_bytes > SERIALIZED_ENTRIES_OVERHEAD
    }

    fn fits(&self, cost: &TrackedCost, transaction_bytes: u64) -> bool {
        // Leave room for a new batch before choosing a thread and locking accounts.
        cost.allocated_accounts_data_size <= self.allocated_accounts_data_size
            && transaction_bytes.saturating_add(SERIALIZED_ENTRIES_OVERHEAD) <= self.entry_bytes
    }

    fn charge_batch_overhead(&mut self) {
        self.entry_bytes = self.entry_bytes.saturating_sub(SERIALIZED_ENTRIES_OVERHEAD);
    }

    fn charge(&mut self, cost: &TrackedCost, transaction_bytes: u64) {
        self.compute_units = self.compute_units.saturating_sub(cost.cost);
        self.allocated_accounts_data_size = self
            .allocated_accounts_data_size
            .saturating_sub(cost.allocated_accounts_data_size);
        self.entry_bytes = self.entry_bytes.saturating_sub(transaction_bytes);
    }
}

pub(crate) struct GreedySchedulerConfig {
    pub target_scheduled_cus: u64,
    pub max_scanned_transactions_per_scheduling_pass: usize,
    pub target_transactions_per_batch: usize,
    pub target_entry_bytes_per_batch: u64,
}

impl Default for GreedySchedulerConfig {
    fn default() -> Self {
        Self {
            target_scheduled_cus: MAX_BLOCK_UNITS / 4,
            max_scanned_transactions_per_scheduling_pass: 100_000,
            target_transactions_per_batch: TARGET_NUM_TRANSACTIONS_PER_BATCH,
            target_entry_bytes_per_batch: DEFAULT_TARGET_ENTRY_BYTES_PER_BATCH,
        }
    }
}

/// Dead-simple scheduler that is efficient and will attempt to schedule
/// in priority order, scheduling anything that can be immediately
/// scheduled, up to the limits.
pub struct GreedyScheduler<Tx: TransactionWithMeta> {
    common: SchedulingCommon<Tx>,
    unschedulables: Vec<TransactionPriorityId>,
    config: GreedySchedulerConfig,
}

impl<Tx: TransactionWithMeta> GreedyScheduler<Tx> {
    pub(crate) fn new(
        consume_work_senders: Vec<Sender<ConsumeWork<Tx>>>,
        finished_consume_work_receiver: Receiver<FinishedConsumeWork<Tx>>,
        config: GreedySchedulerConfig,
    ) -> Self {
        assert!(
            config.target_entry_bytes_per_batch > ENTRY_OVERHEAD_BYTES,
            "target entry bytes per batch must exceed entry overhead"
        );
        Self {
            unschedulables: Vec::with_capacity(config.max_scanned_transactions_per_scheduling_pass),
            common: SchedulingCommon::new(
                consume_work_senders,
                finished_consume_work_receiver,
                config.target_transactions_per_batch,
            ),
            config,
        }
    }
}

impl<Tx: TransactionWithMeta> Scheduler<Tx> for GreedyScheduler<Tx> {
    fn schedule<S: StateContainer<Tx>>(
        &mut self,
        container: &mut S,
        slot: Slot,
        mut remaining: SchedulingBudget,
    ) -> Result<SchedulingSummary, SchedulerError> {
        remaining.subtract_in_flight(&self.common.in_flight_tracker);

        let starting_queue_size = container.queue_size();
        let starting_buffer_size = container.buffer_size();

        let num_threads = self.common.consume_work_senders.len();
        let target_cu_per_thread = self.config.target_scheduled_cus / num_threads as u64;

        let mut schedulable_threads = ThreadSet::any(num_threads);
        for thread_id in 0..num_threads {
            if self.common.consume_work_senders[thread_id].is_full()
                || self.common.in_flight_tracker.cus_in_flight_per_thread()[thread_id]
                    >= target_cu_per_thread
            {
                schedulable_threads.remove(thread_id);
            }
        }
        if schedulable_threads.is_empty() {
            return Ok(SchedulingSummary {
                starting_queue_size,
                starting_buffer_size,
                ..SchedulingSummary::default()
            });
        }

        #[cfg(debug_assertions)]
        debug_assert!(
            self.common.batches.is_empty(),
            "batches must start empty for scheduling"
        );

        // Track metrics on filter.
        let mut num_scanned: usize = 0;
        let mut num_scheduled = Saturating::<usize>(0);
        let mut num_sent: usize = 0;
        let mut num_unschedulable_conflicts: usize = 0;
        let mut num_unschedulable_threads: usize = 0;

        while remaining.can_schedule()
            && num_scanned < self.config.max_scanned_transactions_per_scheduling_pass
            && !schedulable_threads.is_empty()
            && !container.is_empty()
        {
            let Some(id) = container.pop() else {
                unreachable!("container is not empty")
            };

            num_scanned += 1;

            // Should always be in the container, during initial testing phase panic.
            // Later, we can replace with a continue in case this does happen.
            let Some(transaction_state) = container.get_mut_transaction_state(id.id) else {
                panic!("transaction state must exist")
            };

            let cost = transaction_state.cost();
            let transaction_bytes = transaction_state.transaction().serialized_size() as u64;
            if !remaining.fits(&cost, transaction_bytes) {
                self.unschedulables.push(id);
                continue;
            }

            // Now check if the transaction can actually be scheduled.
            match try_schedule_transaction(
                transaction_state,
                &mut self.common.account_locks,
                schedulable_threads,
                |thread_set| {
                    select_thread(
                        thread_set,
                        self.common.batches.total_cus(),
                        self.common.in_flight_tracker.cus_in_flight_per_thread(),
                        self.common.batches.transactions(),
                        self.common.in_flight_tracker.num_in_flight_per_thread(),
                    )
                },
            ) {
                Err(TransactionSchedulingError::UnschedulableConflicts) => {
                    num_unschedulable_conflicts += 1;
                    self.unschedulables.push(id);
                }
                Err(TransactionSchedulingError::UnschedulableThread) => {
                    num_unschedulable_threads += 1;
                    self.unschedulables.push(id);
                }
                Ok(TransactionSchedulingInfo {
                    thread_id,
                    transaction,
                    max_age,
                }) => {
                    if self.common.batches.entry_bytes()[thread_id] + transaction_bytes
                        > self.config.target_entry_bytes_per_batch
                    {
                        num_sent += self.common.send_batches(slot)?;
                    }
                    if self.common.batches.transactions()[thread_id].is_empty() {
                        remaining.charge_batch_overhead();
                    }
                    remaining.charge(&cost, transaction_bytes);

                    num_scheduled += 1;
                    self.common.batches.add_transaction_to_batch(
                        thread_id,
                        id.id,
                        transaction,
                        max_age,
                        cost,
                        transaction_bytes,
                    );

                    // If a hard batch target is reached, send all the batches.
                    if self.common.batches.transactions()[thread_id].len()
                        >= self.config.target_transactions_per_batch
                        || self.common.batches.entry_bytes()[thread_id]
                            >= self.config.target_entry_bytes_per_batch
                    {
                        num_sent += self.common.send_batches(slot)?;
                    }

                    // if the thread is at target_cu_per_thread, remove it from the schedulable threads
                    // if there are no more schedulable threads, stop scheduling.
                    if self.common.consume_work_senders[thread_id].is_full()
                        || self.common.in_flight_tracker.cus_in_flight_per_thread()[thread_id]
                            + self.common.batches.total_cus()[thread_id]
                            >= target_cu_per_thread
                    {
                        schedulable_threads.remove(thread_id);
                        if schedulable_threads.is_empty() {
                            break;
                        }
                    }
                }
            }
        }

        num_sent += self.common.send_batches(slot)?;
        let Saturating(num_scheduled) = num_scheduled;
        assert_eq!(
            num_scheduled, num_sent,
            "number of scheduled and sent transactions must match"
        );

        // Push unschedulables back into the queue
        container.push_ids_into_queue(self.unschedulables.drain(..));

        Ok(SchedulingSummary {
            starting_queue_size,
            starting_buffer_size,
            num_scheduled,
            num_unschedulable_conflicts,
            num_unschedulable_threads,
        })
    }

    fn scheduling_common_mut(&mut self) -> &mut SchedulingCommon<Tx> {
        &mut self.common
    }

    fn has_in_flight_transactions(&self) -> bool {
        self.common.in_flight_tracker.has_in_flight_transactions()
    }
}

fn try_schedule_transaction<Tx: TransactionWithMeta>(
    transaction_state: &mut TransactionState<Tx>,
    account_locks: &mut ThreadAwareAccountLocks,
    schedulable_threads: ThreadSet,
    thread_selector: impl Fn(ThreadSet) -> ThreadId,
) -> Result<TransactionSchedulingInfo<Tx>, TransactionSchedulingError> {
    // Schedule the transaction if it can be.
    let transaction = transaction_state.transaction();
    let account_keys = transaction.account_keys();
    let transaction_account_locks = account_keys
        .iter()
        .enumerate()
        .map(|(index, key)| (key, transaction.is_writable(index)));

    let thread_id = match account_locks.try_lock_accounts(
        transaction_account_locks,
        schedulable_threads,
        thread_selector,
    ) {
        Ok(thread_id) => thread_id,
        Err(TryLockError::MultipleConflicts) => {
            return Err(TransactionSchedulingError::UnschedulableConflicts);
        }
        Err(TryLockError::ThreadNotAllowed) => {
            return Err(TransactionSchedulingError::UnschedulableThread);
        }
    };

    let (transaction, max_age) = transaction_state.take_transaction_for_scheduling();

    Ok(TransactionSchedulingInfo {
        thread_id,
        transaction,
        max_age,
    })
}

#[cfg(test)]
mod test {
    use {
        super::*,
        crate::banking_stage::{
            scheduler_messages::{MaxAge, TransactionId},
            transaction_scheduler::transaction_state_container::TransactionStateContainer,
        },
        crossbeam_channel::bounded,
        itertools::Itertools,
        solana_compute_budget_interface::ComputeBudgetInstruction,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_message::Message,
        solana_pubkey::Pubkey,
        solana_runtime_transaction::{
            runtime_transaction::RuntimeTransaction, transaction_limits::MAX_V1_TRANSACTION_SIZE,
            transaction_with_meta::StaticTransactionWithMeta,
        },
        solana_signer::Signer,
        solana_system_interface::instruction as system_instruction,
        solana_transaction::{Transaction, sanitized::SanitizedTransaction},
        std::{assert_matches, borrow::Borrow},
        test_case::test_matrix,
    };

    const TEST_SLOT: Slot = 42;
    const UNLIMITED_BUDGET: SchedulingBudget = SchedulingBudget {
        compute_units: u64::MAX,
        allocated_accounts_data_size: u64::MAX,
        entry_bytes: u64::MAX,
    };

    #[allow(clippy::type_complexity)]
    fn create_test_frame(
        num_threads: usize,
        config: GreedySchedulerConfig,
    ) -> (
        GreedyScheduler<RuntimeTransaction<SanitizedTransaction>>,
        Vec<Receiver<ConsumeWork<RuntimeTransaction<SanitizedTransaction>>>>,
        Sender<FinishedConsumeWork<RuntimeTransaction<SanitizedTransaction>>>,
    ) {
        let (consume_work_senders, consume_work_receivers) =
            (0..num_threads).map(|_| bounded(1024)).unzip();
        let (finished_consume_work_sender, finished_consume_work_receiver) = bounded(1024);
        let scheduler =
            GreedyScheduler::new(consume_work_senders, finished_consume_work_receiver, config);
        (
            scheduler,
            consume_work_receivers,
            finished_consume_work_sender,
        )
    }

    fn prioritized_tranfers(
        from_keypair: &Keypair,
        to_pubkeys: impl IntoIterator<Item = impl Borrow<Pubkey>>,
        lamports: u64,
        priority: u64,
    ) -> RuntimeTransaction<SanitizedTransaction> {
        let to_pubkeys_lamports = to_pubkeys
            .into_iter()
            .map(|pubkey| *pubkey.borrow())
            .zip(std::iter::repeat(lamports))
            .collect_vec();
        let mut ixs =
            system_instruction::transfer_many(&from_keypair.pubkey(), &to_pubkeys_lamports);
        let prioritization = ComputeBudgetInstruction::set_compute_unit_price(priority);
        ixs.push(prioritization);
        let message = Message::new(&ixs, Some(&from_keypair.pubkey()));
        let tx = Transaction::new(&[from_keypair], message, Hash::default());
        RuntimeTransaction::from_transaction_for_tests(tx)
    }

    fn create_container(
        tx_infos: impl IntoIterator<
            Item = (
                impl Borrow<Keypair>,
                impl IntoIterator<Item = impl Borrow<Pubkey>>,
                u64,
                u64,
            ),
        >,
    ) -> TransactionStateContainer<RuntimeTransaction<SanitizedTransaction>> {
        let mut container = TransactionStateContainer::with_capacity(10 * 1024);
        for (from_keypair, to_pubkeys, lamports, compute_unit_price) in tx_infos.into_iter() {
            let transaction = prioritized_tranfers(
                from_keypair.borrow(),
                to_pubkeys,
                lamports,
                compute_unit_price,
            );
            const TEST_TRANSACTION_COST: u64 = 5000;
            container.insert_new_transaction(
                transaction,
                MaxAge::MAX,
                compute_unit_price,
                TEST_TRANSACTION_COST,
            );
        }

        container
    }

    #[test_matrix([false, true])]
    fn test_programdata_writer_waits_on_other_thread(programdata_is_writable: bool) {
        let program = Pubkey::new_unique();
        let programdata = solana_loader_v3_interface::get_program_data_address(&program);
        // Each transaction costs 5000 CU. Filling worker 0 forces the second transaction
        // to try worker 1, where the ProgramData lock held by worker 0 blocks it.
        let config = GreedySchedulerConfig {
            target_scheduled_cus: 10_000,
            ..GreedySchedulerConfig::default()
        };
        let (mut scheduler, receivers, finished) = create_test_frame(2, config);
        let payer = Pubkey::new_unique();
        let transaction =
            RuntimeTransaction::from_transaction_for_tests(Transaction::new_unsigned(Message {
                header: solana_message::MessageHeader {
                    num_required_signatures: 1,
                    num_readonly_unsigned_accounts: if programdata_is_writable { 1 } else { 2 },
                    ..solana_message::MessageHeader::default()
                },
                account_keys: vec![payer, programdata, program],
                ..Message::default()
            }));
        let mut container = create_container([(&Keypair::new(), &[programdata], 1, 1)]);
        container.insert_new_transaction(transaction, MaxAge::MAX, 2, 5000);
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        assert_eq!(summary.num_unschedulable_threads, 1);
        let reader = receivers[0].try_recv().unwrap();
        assert_eq!(reader.ids, vec![1]);
        assert!(receivers[1].try_recv().is_err());

        finished
            .send(FinishedConsumeWork {
                work: reader,
                retryable_indexes: vec![],
            })
            .unwrap();
        assert_eq!(scheduler.receive_completed(&mut container).unwrap(), (1, 0));
        assert_eq!(
            scheduler
                .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
                .unwrap()
                .num_scheduled,
            1
        );
        let writer = receivers[0].try_recv().unwrap();
        assert_eq!(writer.ids, vec![0]);
        finished
            .send(FinishedConsumeWork {
                work: writer,
                retryable_indexes: vec![],
            })
            .unwrap();
        assert_eq!(scheduler.receive_completed(&mut container).unwrap(), (1, 0));
    }

    fn single_transfer_transaction_size() -> u64 {
        prioritized_tranfers(&Keypair::new(), [Pubkey::new_unique()], 1, 1).serialized_size() as u64
    }

    fn collect_work(
        receiver: &Receiver<ConsumeWork<RuntimeTransaction<SanitizedTransaction>>>,
    ) -> (
        Vec<ConsumeWork<RuntimeTransaction<SanitizedTransaction>>>,
        Vec<Vec<TransactionId>>,
    ) {
        receiver
            .try_iter()
            .map(|work| {
                let ids = work.ids.clone();
                (work, ids)
            })
            .unzip()
    }

    #[test]
    fn test_schedule_disconnected_channel() {
        let (mut scheduler, work_receivers, _finished_work_sender) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let mut container = create_container([(&Keypair::new(), &[Pubkey::new_unique()], 1, 1)]);

        drop(work_receivers); // explicitly drop receivers
        assert_matches!(
            scheduler.schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET),
            Err(SchedulerError::DisconnectedSendChannel(_))
        );
    }

    #[test]
    fn test_schedule_single_threaded_no_conflicts() {
        let (mut scheduler, work_receivers, _finished_work_sender) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 2);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, vec![vec![1, 0]]);
    }

    #[test]
    fn test_schedule_budget() {
        let (mut scheduler, _work_receivers, _finished_work_sender) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, SchedulingBudget::default())
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 0);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
    }

    #[test]
    fn test_schedule_soft_compute_budget() {
        let (mut scheduler, receivers, _finished) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 2),
        ]);
        let budget = SchedulingBudget {
            compute_units: 1,
            ..UNLIMITED_BUDGET
        };

        // Both transactions cost 5,000 CUs. Only the higher-priority one should run.
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        assert_eq!(receivers[0].try_recv().unwrap().ids, [1]);

        // Its in-flight cost exhausts the next pass's budget.
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 0);
        assert_eq!(container.queue_size(), 1);
    }

    #[test]
    fn test_schedule_allocation_budget() {
        let (mut scheduler, receivers, finished) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let mut container = create_container([(&Keypair::new(), &[Pubkey::new_unique()], 1, 1)]);
        for priority in [2, 3] {
            let transaction =
                prioritized_tranfers(&Keypair::new(), [Pubkey::new_unique()], 1, priority);
            let id = container.insert_map_only(TransactionState::new(
                transaction,
                MaxAge::MAX,
                priority,
                TrackedCost {
                    cost: 5_000,
                    allocated_accounts_data_size: 100,
                },
            ));
            container.push_ids_into_queue(std::iter::once(id));
        }

        let budget = SchedulingBudget {
            allocated_accounts_data_size: 100,
            ..UNLIMITED_BUDGET
        };
        let initial_budget = SchedulingBudget {
            allocated_accounts_data_size: 99,
            ..budget
        };
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, initial_budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        assert_eq!(receivers[0].try_recv().unwrap().ids, [0]);
        assert_eq!(container.queue_size(), 2);

        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        let work = receivers[0].try_recv().unwrap();
        assert_eq!(work.ids, [2]);
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 0);
        assert_eq!(container.queue_size(), 1);

        finished
            .send(FinishedConsumeWork {
                work,
                retryable_indexes: vec![],
            })
            .unwrap();
        scheduler.receive_completed(&mut container).unwrap();
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        assert_eq!(receivers[0].try_recv().unwrap().ids, [1]);
    }

    #[test]
    fn test_schedule_entry_bytes_budget() {
        let (mut scheduler, receivers, finished) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let small = prioritized_tranfers(&Keypair::new(), [Pubkey::new_unique()], 1, 1);
        let large = prioritized_tranfers(
            &Keypair::new(),
            [Pubkey::new_unique(), Pubkey::new_unique()],
            1,
            2,
        );
        let small_bytes =
            (small.serialized_size() as u64).saturating_add(SERIALIZED_ENTRIES_OVERHEAD);
        let large_bytes =
            (large.serialized_size() as u64).saturating_add(SERIALIZED_ENTRIES_OVERHEAD);
        let mut container = TransactionStateContainer::with_capacity(2);
        container.insert_new_transaction(small, MaxAge::MAX, 1, 5_000);
        container.insert_new_transaction(large, MaxAge::MAX, 2, 5_000);

        let mut budget = SchedulingBudget {
            entry_bytes: small_bytes.saturating_sub(1),
            ..UNLIMITED_BUDGET
        };
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 0);

        budget.entry_bytes = small_bytes;
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        let work = receivers[0].try_recv().unwrap();
        assert_eq!(work.ids, [0]);

        budget.entry_bytes = large_bytes;
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 0);
        assert_eq!(container.queue_size(), 1);

        finished
            .send(FinishedConsumeWork {
                work,
                retryable_indexes: vec![],
            })
            .unwrap();
        scheduler.receive_completed(&mut container).unwrap();
        let summary = scheduler
            .schedule(&mut container, TEST_SLOT, budget)
            .unwrap();
        assert_eq!(summary.num_scheduled, 1);
        assert_eq!(receivers[0].try_recv().unwrap().ids, [1]);
    }

    #[test]
    fn test_schedule_single_threaded_scheduling_cu_limit() {
        let (mut scheduler, work_receivers, _finished_work_sender) = create_test_frame(
            1,
            GreedySchedulerConfig {
                target_scheduled_cus: 1, // only allow 1 transaction scheduled
                ..GreedySchedulerConfig::default()
            },
        );
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 1);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, vec![vec![1]]);
    }

    #[test]
    fn test_schedule_single_threaded_scheduling_scan_limit() {
        let (mut scheduler, work_receivers, _finished_work_sender) = create_test_frame(
            1,
            GreedySchedulerConfig {
                max_scanned_transactions_per_scheduling_pass: 1, // only allow 1 transaction scheduled
                ..GreedySchedulerConfig::default()
            },
        );
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 1);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, vec![vec![1]]);
    }

    #[test]
    fn test_schedule_single_threaded_scheduling_batch_size() {
        let (mut scheduler, work_receivers, _finished_work_sender) = create_test_frame(
            1,
            GreedySchedulerConfig {
                target_transactions_per_batch: 1, // only allow 1 transaction per batch
                ..GreedySchedulerConfig::default()
            },
        );
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 2);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, vec![vec![1], vec![0]]);
    }

    #[test]
    fn test_schedule_single_threaded_scheduling_entry_bytes_target() {
        let (mut scheduler, work_receivers, _finished_work_sender) = create_test_frame(
            1,
            GreedySchedulerConfig {
                target_transactions_per_batch: 10,
                target_entry_bytes_per_batch: ENTRY_OVERHEAD_BYTES
                    + single_transfer_transaction_size()
                    + 1,
                ..GreedySchedulerConfig::default()
            },
        );
        let mut container = create_container([
            (&Keypair::new(), &[Pubkey::new_unique()], 1, 1),
            (&Keypair::new(), &[Pubkey::new_unique()], 2, 2),
            (&Keypair::new(), &[Pubkey::new_unique()], 3, 3),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 3);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(
            collect_work(&work_receivers[0]).1,
            vec![vec![2], vec![1], vec![0]]
        );
    }

    #[test]
    fn test_default_entry_bytes_target_exceeds_max_transaction_size() {
        assert!(
            ENTRY_OVERHEAD_BYTES + (MAX_V1_TRANSACTION_SIZE as u64)
                < GreedySchedulerConfig::default().target_entry_bytes_per_batch
        );
    }

    #[test]
    fn test_schedule_single_threaded_conflict() {
        let (mut scheduler, work_receivers, _finished_work_sender) =
            create_test_frame(1, GreedySchedulerConfig::default());
        let pubkey = Pubkey::new_unique();
        let mut container = create_container([
            (&Keypair::new(), &[pubkey], 1, 1),
            (&Keypair::new(), &[pubkey], 1, 2),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 2);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, vec![vec![1, 0]]);
    }

    #[test]
    fn test_schedule_simple_thread_selection() {
        let (mut scheduler, work_receivers, _finished_work_sender) =
            create_test_frame(2, GreedySchedulerConfig::default());
        let mut container =
            create_container((0..4).map(|i| (Keypair::new(), [Pubkey::new_unique()], 1, i)));

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 4);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 0);
        assert_eq!(collect_work(&work_receivers[0]).1, [vec![3, 1]]);
        assert_eq!(collect_work(&work_receivers[1]).1, [vec![2, 0]]);
    }

    #[test]
    fn test_schedule_scan_past_highest_priority() {
        let (mut scheduler, work_receivers, _finished_work_sender) =
            create_test_frame(2, GreedySchedulerConfig::default());
        let pubkey1 = Pubkey::new_unique();
        let pubkey2 = Pubkey::new_unique();
        let pubkey3 = Pubkey::new_unique();

        // Dependency graph:
        // 3 --
        //     \
        //       -> 1 -> 0
        //     /
        // 2 --
        //
        // Notes:
        // - 3 and 2 are immediately schedulable at the top of the graph.
        // - 3 and 2 will be scheduled to different threads.
        // - 1 conflicts with both 3 and 2 (different threads) so is unschedulable.
        // - 0 conflicts only with 1. Without priority guarding, it will be scheduled
        let mut container = create_container([
            (Keypair::new(), &[pubkey3][..], 0, 0),
            (Keypair::new(), &[pubkey1, pubkey2, pubkey3][..], 1, 1),
            (Keypair::new(), &[pubkey2][..], 2, 2),
            (Keypair::new(), &[pubkey1][..], 3, 3),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 3);
        assert_eq!(scheduling_summary.num_unschedulable_conflicts, 1);
        assert_eq!(collect_work(&work_receivers[0]).1, [vec![3, 0]]);
        assert_eq!(collect_work(&work_receivers[1]).1, [vec![2]]);
    }

    #[test]
    fn test_schedule_local_fee_markets() {
        let (mut scheduler, work_receivers, _finished_work_sender) = create_test_frame(
            2,
            GreedySchedulerConfig {
                target_scheduled_cus: 4 * 5_000, // 2 txs per thread
                ..GreedySchedulerConfig::default()
            },
        );

        // Low priority transaction that does not conflict with other work.
        // Enough work to fill up thread 0 on txs using `conflicting_pubkey`.
        let conflicting_pubkey = Pubkey::new_unique();
        let unique_pubkey = Pubkey::new_unique();
        let mut container = create_container([
            (Keypair::new(), [unique_pubkey], 0, 0),
            (Keypair::new(), [conflicting_pubkey], 1, 1),
            (Keypair::new(), [conflicting_pubkey], 2, 2),
            (Keypair::new(), [conflicting_pubkey], 3, 3),
            (Keypair::new(), [conflicting_pubkey], 4, 4),
            (Keypair::new(), [conflicting_pubkey], 5, 5),
        ]);

        let scheduling_summary = scheduler
            .schedule(&mut container, TEST_SLOT, UNLIMITED_BUDGET)
            .unwrap();
        assert_eq!(scheduling_summary.num_scheduled, 3);
        assert_eq!(scheduling_summary.num_unschedulable_threads, 3);
        assert_eq!(collect_work(&work_receivers[0]).1, [vec![5, 4]]);
        assert_eq!(collect_work(&work_receivers[1]).1, [vec![0]]);
    }
}
