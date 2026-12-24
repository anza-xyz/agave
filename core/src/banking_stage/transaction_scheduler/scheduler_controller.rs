//! Control flow for BankingStage's transaction scheduler.
//!

use {
    super::{
        receive_and_buffer::{DisconnectedError, ReceiveAndBuffer},
        scheduler::{Scheduler, SchedulingBudget},
        scheduler_error::SchedulerError,
        scheduler_metrics::{SchedulerCountMetrics, SchedulerTimingMetrics, SchedulingDetails},
    },
    crate::{
        banking_stage::{
            TOTAL_BUFFERED_PACKETS,
            consume_worker::ConsumeWorkerMetrics,
            consumer::Consumer,
            decision_maker::{BufferedPacketsDecision, DecisionMaker},
            transaction_scheduler::{
                receive_and_buffer::ReceivingStats, transaction_priority_id::TransactionPriorityId,
                transaction_state_container::StateContainer,
            },
        },
        validator::SchedulerPacing,
    },
    agave_banking_stage_ingress_types::SchedulerPriorityFloor,
    solana_clock::DEFAULT_MS_PER_SLOT,
    solana_cost_model::cost_tracker::{SharedAllocatedAccountsDataSize, SharedBlockCost},
    solana_measure::measure_us,
    solana_runtime::{
        bank::{BankId, entry_bytes_budget::EntryBytesBudget},
        bank_forks::SharableBanks,
    },
    solana_svm::transaction_error_metrics::TransactionErrorMetrics,
    std::{
        num::{NonZeroU64, Saturating},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    },
};

const CHECK_CHUNK: usize = 128;

/// Publish the priority floor once the scheduler's retained transaction buffer is
/// this full. Capacity is enforced on the buffer, not just the priority queue:
/// scheduled transactions still occupy buffer space until workers finish them.
const SATURATION_BUFFER_PCT: u8 = 99;
/// Clear the priority floor once the retained buffer drains below this watermark.
const DESATURATION_BUFFER_PCT: u8 = 95;

#[derive(Debug, PartialEq, Eq)]
enum BankTransitionStatus {
    Ready,
    Transitioned,
    WaitingForInFlight,
}

// bank_id is globally unique (monotonically assigned per bank, regardless of
// slot), so it alone is sufficient to detect a transition: a bank replaced
// mid-slot (e.g. during a sad leader handover) gets a new bank_id even though
// the slot is unchanged.
fn update_scheduling_bank(
    scheduling_bank_id: &mut Option<BankId>,
    decision_bank_id: Option<BankId>,
    has_in_flight_transactions: bool,
) -> BankTransitionStatus {
    if *scheduling_bank_id == decision_bank_id {
        BankTransitionStatus::Ready
    } else if has_in_flight_transactions {
        BankTransitionStatus::WaitingForInFlight
    } else {
        *scheduling_bank_id = decision_bank_id;
        BankTransitionStatus::Transitioned
    }
}

#[derive(Clone)]
pub struct SchedulerConfig {
    pub scheduler_pacing: SchedulerPacing,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            scheduler_pacing: SchedulerPacing::FillTimeMillis(
                DEFAULT_SCHEDULER_PACING_FILL_TIME_MILLIS,
            ),
        }
    }
}

const DEFAULT_SCHEDULER_PACING_NON_FILL_TIME_MILLIS: u64 = 50;
pub(crate) const DEFAULT_SCHEDULER_PACING_FILL_TIME_MILLIS: NonZeroU64 =
    NonZeroU64::new(DEFAULT_MS_PER_SLOT - DEFAULT_SCHEDULER_PACING_NON_FILL_TIME_MILLIS).unwrap();

/// Detects saturation and publishes the priority floor for dropping low-priority transactions upstream.
struct SaturationState {
    priority_floor: Arc<SchedulerPriorityFloor>,
    saturated: bool,
    saturation_watermark: usize,
    desaturation_watermark: usize,
}

impl SaturationState {
    fn new(priority_floor: Arc<SchedulerPriorityFloor>, container_capacity: usize) -> Self {
        let saturation_watermark =
            container_capacity.saturating_mul(SATURATION_BUFFER_PCT as usize) / 100;
        let desaturation_watermark =
            container_capacity.saturating_mul(DESATURATION_BUFFER_PCT as usize) / 100;
        Self {
            priority_floor,
            saturated: false,
            saturation_watermark,
            desaturation_watermark,
        }
    }

    /// Update the saturation state.
    fn update(&mut self, buffer_size: usize, num_dropped_on_capacity: usize) -> bool {
        if self.saturated {
            if buffer_size < self.desaturation_watermark && num_dropped_on_capacity == 0 {
                self.saturated = false;
            }
        } else if buffer_size >= self.saturation_watermark || num_dropped_on_capacity > 0 {
            self.saturated = true;
        }

        self.saturated
    }

    /// Publish the priority floor.
    fn publish_floor(&self, floor: u64) {
        self.priority_floor.set(floor);
    }
}

impl Drop for SaturationState {
    fn drop(&mut self) {
        // The priority floor outlives individual scheduler controllers (it's
        // shared with sigverify). Clear it on tear-down so a stale floor
        // from this controller can't keep sigverify dropping packets.
        self.priority_floor.clear();
    }
}

/// Controls packet and transaction flow into scheduler, and scheduling execution.
pub(crate) struct SchedulerController<R, S>
where
    R: ReceiveAndBuffer,
    S: Scheduler<R::Transaction>,
{
    /// Exit signal for the scheduler thread.
    exit: Arc<AtomicBool>,
    config: SchedulerConfig,
    /// Decision maker for determining what should be done with transactions.
    decision_maker: DecisionMaker,
    receive_and_buffer: R,
    sharable_banks: SharableBanks,
    /// Container for transaction state.
    /// Shared resource between `packet_receiver` and `scheduler`.
    container: R::Container,
    /// State for scheduling and communicating with worker threads.
    scheduler: S,
    /// Metrics tracking counts on transactions in different states
    /// over an interval and during a leader slot.
    count_metrics: SchedulerCountMetrics,
    /// Metrics tracking time spent in difference code sections
    /// over an interval and during a leader slot.
    timing_metrics: SchedulerTimingMetrics,
    /// Metric report handles for the worker threads.
    worker_metrics: Vec<(String, Arc<ConsumeWorkerMetrics>)>,
    /// Detailed scheduling metrics.
    scheduling_details: SchedulingDetails,
    /// Cursor for incremental recheck sweep of the priority queue.
    recheck_cursor: Option<TransactionPriorityId>,
    /// Recheck IDs scratch space.
    recheck_chunk: Vec<TransactionPriorityId>,
    /// Saturation detection and priority floor publication.
    saturation_state: SaturationState,
}

impl<R, S> SchedulerController<R, S>
where
    R: ReceiveAndBuffer,
    S: Scheduler<R::Transaction>,
{
    pub fn new(
        exit: Arc<AtomicBool>,
        config: SchedulerConfig,
        decision_maker: DecisionMaker,
        receive_and_buffer: R,
        sharable_banks: SharableBanks,
        scheduler: S,
        worker_metrics: Vec<Arc<ConsumeWorkerMetrics>>,
        priority_floor: Arc<SchedulerPriorityFloor>,
    ) -> Self {
        priority_floor.clear();
        let container_capacity = TOTAL_BUFFERED_PACKETS;
        let saturation_state = SaturationState::new(priority_floor, container_capacity);
        Self {
            exit,
            config,
            decision_maker,
            receive_and_buffer,
            sharable_banks,
            container: R::Container::with_capacity(container_capacity),
            scheduler,
            count_metrics: SchedulerCountMetrics::default(),
            timing_metrics: SchedulerTimingMetrics::default(),
            worker_metrics: worker_metrics
                .into_iter()
                .enumerate()
                .map(|(id, metrics)| (id.to_string(), metrics))
                .collect(),
            scheduling_details: SchedulingDetails::default(),
            recheck_cursor: None,
            recheck_chunk: Vec::with_capacity(CHECK_CHUNK),
            saturation_state,
        }
    }

    pub fn run(&mut self) -> Result<(), SchedulerError> {
        let mut scheduling_bank_id = None;
        let mut scheduling_blocked_at = None;
        let mut cost_pacer = None;

        while !self.exit.load(Ordering::Relaxed) {
            let now = Instant::now();
            // BufferedPacketsDecision is shared with legacy BankingStage, which will forward
            // packets. Initially, not renaming these decision variants but the actions taken
            // are different, since new BankingStage will not forward packets.
            // For `Forward` and `ForwardAndHold`, we want to receive packets but will not
            // forward them to the next leader. In this case, `ForwardAndHold` is
            // indistinguishable from `Hold`.
            //
            // `Forward` will drop packets from the buffer instead of forwarding.
            // During receiving, since packets would be dropped from buffer anyway, we can
            // bypass sanitization and buffering and immediately drop the packets.
            let (decision, decision_time_us) =
                measure_us!(self.decision_maker.make_consume_or_forward_decision());
            self.timing_metrics.update(|timing_metrics| {
                timing_metrics.decision_time_us += decision_time_us;
            });
            let new_leader_slot = decision.bank().map(|b| b.slot());
            let new_leader_bank_id = decision.bank().map(|b| b.bank_id());
            self.count_metrics
                .maybe_report_and_reset_slot(new_leader_slot);
            self.timing_metrics
                .maybe_report_and_reset_slot(new_leader_slot);

            self.receive_completed()?;
            // bank_id alone (not slot) detects the transition: it's globally unique,
            // so a bank replaced mid-slot during a sad leader handover still yields
            // a new bank_id and correctly triggers a transition here.
            let bank_transition_status = update_scheduling_bank(
                &mut scheduling_bank_id,
                new_leader_bank_id,
                self.scheduler.has_in_flight_transactions(),
            );
            let scheduling_enabled =
                bank_transition_status != BankTransitionStatus::WaitingForInFlight;
            let scheduling_blocked =
                !scheduling_enabled && matches!(decision, BufferedPacketsDecision::Consume(_));
            if scheduling_blocked {
                scheduling_blocked_at.get_or_insert_with(Instant::now);
            } else if let Some(blocked_at) = scheduling_blocked_at.take() {
                self.timing_metrics.update(|timing_metrics| {
                    timing_metrics.scheduling_slot_transition_blocked_time_us +=
                        blocked_at.elapsed().as_micros() as u64;
                });
            }
            if bank_transition_status == BankTransitionStatus::Transitioned {
                self.container.flush_held_transactions();
                cost_pacer = decision.bank().map(|b| {
                    let cost_tracker = b.read_cost_tracker().unwrap();
                    let block_limit = cost_tracker.get_block_limit();
                    let shared_block_cost = cost_tracker.shared_block_cost();
                    let allocation_limit = cost_tracker.get_allocated_data_size_limit();
                    let shared_allocation = cost_tracker.shared_allocated_accounts_data_size();
                    drop(cost_tracker);

                    // If pacing_fill_time is greater than the bank's slot time,
                    // adjust the pacing_fill_time to be the slot time, and warn.
                    let fill_time = self.config.scheduler_pacing.fill_time();
                    if let Some(pacing_fill_time) = fill_time.as_ref()
                        && pacing_fill_time.as_nanos() > b.ns_per_slot
                    {
                        warn!(
                            "scheduler pacing config pacing_fill_time {:?} is greater than the \
                             bank's slot time {}, setting to slot time",
                            pacing_fill_time, b.ns_per_slot,
                        );
                        self.config.scheduler_pacing = SchedulerPacing::FillTimeMillis(
                            NonZeroU64::new(
                                (b.ns_per_slot as u64 / 1_000_000)
                                    .saturating_sub(DEFAULT_SCHEDULER_PACING_NON_FILL_TIME_MILLIS),
                            )
                            .unwrap_or(NonZeroU64::new(1).unwrap()),
                        );
                    }

                    CostPacer {
                        block_limit,
                        shared_block_cost,
                        allocation_limit,
                        shared_allocation,
                        detection_time: now,
                        fill_time: self.config.scheduler_pacing.fill_time(),
                    }
                });
            }

            let mut receiving_stats = self.drain_check_results(&decision);
            // A slot transition gates only new scheduling. Check-result processing,
            // ingestion, buffering, and maintenance below continue while old work returns.
            let _scheduled =
                if scheduling_enabled || !matches!(decision, BufferedPacketsDecision::Consume(_)) {
                    self.process_transactions(&decision, cost_pacer.as_ref(), &now)?
                } else {
                    0
                };
            if decision.bank().is_none() {
                let (_, clean_time_us) = measure_us!(self.incremental_recheck());
                self.timing_metrics.update(|timing_metrics| {
                    timing_metrics.clean_time_us += clean_time_us;
                });
            }
            receiving_stats.accumulate(self.receive_and_buffer_packets(&decision).map_err(
                |err| match err {
                    DisconnectedError::Receiver => {
                        SchedulerError::DisconnectedRecvChannel("receive and buffer disconnected")
                    }
                    DisconnectedError::CheckWorker => {
                        SchedulerError::DisconnectedSendChannel("check worker disconnected")
                    }
                },
            )?);
            self.update_receiving_metrics(&receiving_stats);
            // Report metrics only if there is data.
            // Reset intervals when appropriate, regardless of report.
            let should_report = self.count_metrics.interval_has_data();
            let priority_min_max = self.container.get_min_max_priority();
            self.count_metrics.update(|count_metrics| {
                count_metrics.update_priority_stats(priority_min_max);
            });
            self.update_scheduler_priority_floor(receiving_stats.num_dropped_on_capacity);
            self.count_metrics
                .maybe_report_and_reset_interval(should_report);
            self.timing_metrics
                .maybe_report_and_reset_interval(should_report);
            self.worker_metrics
                .iter()
                .for_each(|(id, metrics)| metrics.maybe_report_and_reset(id));
            self.scheduling_details.maybe_report();
        }

        Ok(())
    }

    /// Process packets based on decision.
    fn process_transactions(
        &mut self,
        decision: &BufferedPacketsDecision,
        cost_pacer: Option<&CostPacer>,
        now: &Instant,
    ) -> Result<usize, SchedulerError> {
        let scheduled = match decision {
            BufferedPacketsDecision::Consume(bank) => {
                let scheduling_budget = cost_pacer
                    .expect("cost pacer must be set for Consume")
                    .scheduling_budget(now, bank.entry_bytes_budget());
                let (scheduling_summary, schedule_time_us) = measure_us!(self.scheduler.schedule(
                    &mut self.container,
                    bank.slot(),
                    scheduling_budget,
                )?);

                self.count_metrics.update(|count_metrics| {
                    count_metrics.num_scheduled += scheduling_summary.num_scheduled;
                    count_metrics.num_unschedulable_conflicts +=
                        scheduling_summary.num_unschedulable_conflicts;
                    count_metrics.num_unschedulable_threads +=
                        scheduling_summary.num_unschedulable_threads;
                });

                self.timing_metrics.update(|timing_metrics| {
                    timing_metrics.schedule_time_us += schedule_time_us;
                });
                self.scheduling_details.update(&scheduling_summary);

                scheduling_summary.num_scheduled
            }
            BufferedPacketsDecision::Forward => {
                let (_, clear_time_us) = measure_us!(self.clear_container());
                self.timing_metrics.update(|timing_metrics| {
                    timing_metrics.clear_time_us += clear_time_us;
                });

                0
            }
            BufferedPacketsDecision::ForwardAndHold => 0,
            BufferedPacketsDecision::Hold => 0,
        };

        Ok(scheduled)
    }

    /// Update the scheduler priority floor.
    ///
    /// Semantics: when the retained scheduler buffer is nearly full, drop
    /// arrivals that are at-or-below the current queue-min priority, i.e. no
    /// better than what the bounded scheduler candidate set would evict.
    fn update_scheduler_priority_floor(&mut self, num_dropped_on_capacity: usize) {
        let buffer_size = self.container.buffer_size();
        let saturated = self
            .saturation_state
            .update(buffer_size, num_dropped_on_capacity);
        let priority_floor = if saturated {
            self.container
                .get_min_max_priority()
                .map_or(0, |(min, _)| min)
        } else {
            0
        };

        self.saturation_state.publish_floor(priority_floor);
    }

    /// Clears the transaction state container.
    /// This only clears pending transactions, and does **not** clear in-flight transactions.
    fn clear_container(&mut self) {
        let mut num_dropped_on_clear = Saturating::<usize>(0);
        while let Some(id) = self.container.pop() {
            self.container.remove_by_id(id.id);
            num_dropped_on_clear += 1;
        }

        self.count_metrics.update(|count_metrics| {
            count_metrics.num_dropped_on_clear += num_dropped_on_clear;
        });
    }

    /// Incrementally recheck queued transactions for validity. A cursor walks the
    /// priority queue from highest to lowest priority. When the cursor reaches the end it
    /// wraps back to the top, continuously sweeping the queue.
    fn incremental_recheck(&mut self) {
        let bank = self.sharable_banks.working();

        // Walk the cursor to collect up to one chunk of valid IDs.
        self.recheck_chunk.clear();
        let mut last_seen = None;
        for id in self.container.recheck_iter(self.recheck_cursor.as_ref()) {
            last_seen = Some(*id);

            self.recheck_chunk.push(*id);
            if self.recheck_chunk.len() >= CHECK_CHUNK {
                break;
            }
        }

        // Update cursor: if we hit the chunk limit, continue from last seen;
        // otherwise we exhausted the range, so wrap back to start.
        self.recheck_cursor = if self.recheck_chunk.len() >= CHECK_CHUNK {
            last_seen
        } else {
            None
        };

        // Bail if no work to do (should only happen if container is empty).
        if self.recheck_chunk.is_empty() {
            return;
        }

        // Build our recheck batch & feed it through bank.
        let txs = {
            // NB: Always allocate a the same size chunk to help jemalloc predict us.
            let mut txs = Vec::with_capacity(CHECK_CHUNK);
            txs.extend(self.recheck_chunk.iter().map(|pid| {
                self.container
                    .get_transaction(pid.id)
                    .expect("transaction must exist")
            }));

            txs
        };
        let lock_results = [const { Ok(()) }; CHECK_CHUNK];
        let mut error_counters = TransactionErrorMetrics::default();
        let results = Consumer::check_transactions_for_scheduling::<R::Transaction>(
            &bank,
            &txs,
            &lock_results[..txs.len()],
            bank.max_processing_age(),
            &mut error_counters,
        );

        let mut num_dropped = Saturating(0usize);
        for (result, pid) in results.iter().zip(self.recheck_chunk.iter()) {
            if result.is_err() {
                num_dropped += 1;
                self.container.remove_by_id(pid.id);
            }
        }

        self.count_metrics.update(|count_metrics| {
            count_metrics.num_dropped_on_clean += num_dropped;
        });
    }

    /// Receives completed transactions from the workers and updates metrics.
    fn receive_completed(&mut self) -> Result<(), SchedulerError> {
        let ((num_transactions, num_retryable), receive_completed_time_us) =
            measure_us!(self.scheduler.receive_completed(&mut self.container)?);

        self.count_metrics.update(|count_metrics| {
            count_metrics.num_finished += num_transactions;
            count_metrics.num_retryable += num_retryable;
        });
        self.timing_metrics.update(|timing_metrics| {
            timing_metrics.receive_completed_time_us += receive_completed_time_us;
        });

        Ok(())
    }

    /// Returns whether the packet receiver is still connected.
    fn receive_and_buffer_packets(
        &mut self,
        decision: &BufferedPacketsDecision,
    ) -> Result<ReceivingStats, DisconnectedError> {
        self.receive_and_buffer
            .receive_and_buffer_packets(&mut self.container, decision)
    }

    fn drain_check_results(&mut self, decision: &BufferedPacketsDecision) -> ReceivingStats {
        self.receive_and_buffer
            .drain_check_results(&mut self.container, decision)
    }

    fn update_receiving_metrics(&mut self, receiving_stats: &ReceivingStats) {
        self.count_metrics.update(|count_metrics| {
            let ReceivingStats {
                num_received,
                num_dropped_without_parsing: num_dropped_without_buffering,
                num_dropped_on_parsing_and_sanitization,
                num_dropped_on_lock_validation,
                num_dropped_on_compute_budget,
                num_dropped_on_age,
                num_dropped_on_already_processed,
                num_dropped_on_fee_payer,
                num_dropped_on_filter_key,
                num_dropped_on_check_work_queue_full,
                num_dropped_on_capacity,
                num_dropped_on_nonce_dedup,
                num_buffered,
                num_evicted_on_nonce_dedup,
                receive_time_us: _,
                buffer_time_us: _,
            } = &receiving_stats;

            count_metrics.num_received += *num_received;
            count_metrics.num_dropped_on_receive += *num_dropped_without_buffering;
            count_metrics.num_dropped_on_parsing_and_sanitization +=
                *num_dropped_on_parsing_and_sanitization;
            count_metrics.num_dropped_on_validate_locks += *num_dropped_on_lock_validation;
            count_metrics.num_dropped_on_receive_compute_budget += *num_dropped_on_compute_budget;
            count_metrics.num_dropped_on_receive_age += *num_dropped_on_age;
            count_metrics.num_dropped_on_receive_already_processed +=
                *num_dropped_on_already_processed;
            count_metrics.num_dropped_on_receive_fee_payer += *num_dropped_on_fee_payer;
            count_metrics.num_dropped_on_filter_key += *num_dropped_on_filter_key;
            count_metrics.num_dropped_on_check_work_queue_full +=
                *num_dropped_on_check_work_queue_full;
            count_metrics.num_dropped_on_capacity += *num_dropped_on_capacity;
            count_metrics.num_dropped_on_nonce_dedup += *num_dropped_on_nonce_dedup;
            count_metrics.num_buffered += *num_buffered;
            count_metrics.num_evicted_on_nonce_dedup += *num_evicted_on_nonce_dedup;
        });

        self.timing_metrics.update(|timing_metrics| {
            timing_metrics.receive_time_us += receiving_stats.receive_time_us;
            timing_metrics.buffer_time_us += receiving_stats.buffer_time_us;
        });
    }
}

struct CostPacer {
    block_limit: u64,
    shared_block_cost: SharedBlockCost,
    allocation_limit: u64,
    shared_allocation: SharedAllocatedAccountsDataSize,
    detection_time: Instant,
    fill_time: Option<Duration>,
}

impl CostPacer {
    fn scheduling_budget(
        &self,
        current_time: &Instant,
        entry_bytes_budget: &EntryBytesBudget,
    ) -> SchedulingBudget {
        let elapsed = current_time.saturating_duration_since(self.detection_time);
        let entry_bytes_limit = entry_bytes_budget.bank_limit();
        let (block_target, allocation_target, entry_bytes_target) = match self.fill_time {
            Some(fill_time) if elapsed < fill_time => {
                // Pace the budgets linearly at millisecond granularity.
                let fill_millis = (fill_time.as_millis() as u64).max(1);
                let elapsed_millis = elapsed.as_millis() as u64;
                (
                    self.block_limit
                        .saturating_div(fill_millis)
                        .saturating_mul(elapsed_millis),
                    self.allocation_limit
                        .saturating_div(fill_millis)
                        .saturating_mul(elapsed_millis),
                    entry_bytes_limit
                        .saturating_div(fill_millis)
                        .saturating_mul(elapsed_millis),
                )
            }
            _ => (self.block_limit, self.allocation_limit, entry_bytes_limit),
        };

        SchedulingBudget {
            compute_units: block_target.saturating_sub(self.shared_block_cost.load()),
            allocated_accounts_data_size: allocation_target
                .saturating_sub(self.shared_allocation.load()),
            entry_bytes: entry_bytes_target.saturating_sub(entry_bytes_budget.consumed()),
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::banking_stage::{
            TransactionViewReceiveAndBuffer,
            consumer::{RetryableIndex, TARGET_NUM_TRANSACTIONS_PER_BATCH},
            scheduler_messages::{ConsumeWork, FinishedConsumeWork, TransactionBatchId},
            tests::create_slow_genesis_config,
            transaction_scheduler::{
                check_worker::spawn_check_workers,
                greedy_scheduler::{GreedyScheduler, GreedySchedulerConfig},
            },
        },
        agave_banking_stage_ingress_types::{
            BankingPacketBatch, BankingPacketReceiver, to_banking_packet_batch,
        },
        agave_votor::slot_clock::SharedAlpenglowSlotClock,
        crossbeam_channel::{Receiver, Sender, bounded},
        itertools::Itertools,
        solana_account::{AccountSharedData, state_traits::StateMutWincode as _},
        solana_compute_budget_interface::ComputeBudgetInstruction,
        solana_fee_calculator::FeeRateGovernor,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_leader_schedule::SlotLeader,
        solana_ledger::genesis_utils::GenesisConfigInfo,
        solana_message::Message,
        solana_nonce::{self as nonce, state::DurableNonce},
        solana_poh::poh_recorder::{LeaderState, SharedLeaderState},
        solana_pubkey::Pubkey,
        solana_runtime::{
            bank::{Bank, BankIdGenerator},
            bank_forks::BankForks,
        },
        solana_runtime_transaction::transaction_meta::TransactionMeta,
        solana_sdk_ids::system_program,
        solana_signer::Signer,
        solana_system_interface::instruction as system_instruction,
        solana_transaction::Transaction,
        std::{
            num::NonZeroUsize,
            sync::{Arc, RwLock},
        },
        test_case::test_case,
    };

    #[test]
    fn test_cost_pacer_budgets() {
        let now = Instant::now();
        let mut pacer = CostPacer {
            block_limit: 100,
            shared_block_cost: SharedBlockCost::new(0),
            allocation_limit: 1_000,
            shared_allocation: SharedAllocatedAccountsDataSize::new(200),
            detection_time: now,
            fill_time: Some(Duration::from_millis(100)),
        };

        let entry_bytes_budget = EntryBytesBudget::new(10_000);
        entry_bytes_budget.reserve(1_000).unwrap();
        assert_eq!(
            pacer.scheduling_budget(&now, &entry_bytes_budget),
            SchedulingBudget::default(),
        );
        assert_eq!(
            pacer.scheduling_budget(&(now + Duration::from_millis(50)), &entry_bytes_budget),
            SchedulingBudget {
                compute_units: 50,
                allocated_accounts_data_size: 300,
                entry_bytes: 4_000,
            },
        );
        let full_budget = SchedulingBudget {
            compute_units: 100,
            allocated_accounts_data_size: 800,
            entry_bytes: 9_000,
        };
        assert_eq!(
            pacer.scheduling_budget(&(now + Duration::from_millis(100)), &entry_bytes_budget),
            full_budget,
        );
        pacer.fill_time = None;
        assert_eq!(
            pacer.scheduling_budget(&now, &entry_bytes_budget),
            full_budget,
        );
    }

    #[test]
    fn test_scheduling_bank_waits_for_in_flight_and_adopts_latest_bank() {
        // bank_id is globally unique regardless of slot, so tracking it alone
        // also correctly handles a sad leader handover: a new bank for the same
        // slot still carries a new bank_id and is treated as a transition below.
        let bank_id_generator = BankIdGenerator::default();
        let in_flight_bank_id = bank_id_generator.next();
        let newer_bank_id = bank_id_generator.next();
        let latest_bank_id = bank_id_generator.next();
        let mut scheduling_bank_id = Some(in_flight_bank_id);

        assert_eq!(
            update_scheduling_bank(&mut scheduling_bank_id, Some(newer_bank_id), true),
            BankTransitionStatus::WaitingForInFlight
        );
        assert_eq!(scheduling_bank_id, Some(in_flight_bank_id));

        // Ingestion may observe a newer bank while old work is still in flight.
        assert_eq!(
            update_scheduling_bank(&mut scheduling_bank_id, Some(latest_bank_id), true),
            BankTransitionStatus::WaitingForInFlight
        );
        assert_eq!(scheduling_bank_id, Some(in_flight_bank_id));

        assert_eq!(
            update_scheduling_bank(&mut scheduling_bank_id, Some(latest_bank_id), false),
            BankTransitionStatus::Transitioned
        );
        assert_eq!(scheduling_bank_id, Some(latest_bank_id));
        assert_eq!(
            update_scheduling_bank(&mut scheduling_bank_id, Some(latest_bank_id), true),
            BankTransitionStatus::Ready
        );
    }

    fn create_channels<T>(num: usize) -> (Vec<Sender<T>>, Vec<Receiver<T>>) {
        (0..num).map(|_| bounded(1024)).unzip()
    }

    // Helper struct to create tests that hold channels, files, etc.
    // such that our tests can be more easily set up and run.
    struct TestFrame<Tx> {
        bank: Arc<Bank>,
        #[allow(dead_code)]
        bank_forks: Arc<RwLock<BankForks>>,
        mint_keypair: Keypair,
        banking_packet_sender: Sender<BankingPacketBatch>,
        shared_leader_state: SharedLeaderState,
        consume_work_receivers: Vec<Receiver<ConsumeWork<Tx>>>,
        finished_consume_work_sender: Sender<FinishedConsumeWork<Tx>>,
    }

    fn test_create_transaction_view_receive_and_buffer(
        receiver: BankingPacketReceiver,
        bank_forks: Arc<RwLock<BankForks>>,
    ) -> TransactionViewReceiveAndBuffer {
        let (check_work_sender, check_work_receiver) = bounded(10_000);
        let (check_result_sender, check_result_receiver) = bounded(10_000);
        let _check_worker_handles = spawn_check_workers(
            NonZeroUsize::new(1).unwrap(),
            check_work_receiver,
            check_result_sender,
            bank_forks.read().unwrap().sharable_banks(),
            SharedLeaderState::new(None),
            Arc::default(),
        );
        TransactionViewReceiveAndBuffer::new(receiver, check_work_sender, check_result_receiver)
    }

    #[allow(clippy::type_complexity)]
    fn create_test_frame<R: ReceiveAndBuffer>(
        num_threads: usize,
        create_receive_and_buffer: impl FnOnce(BankingPacketReceiver, Arc<RwLock<BankForks>>) -> R,
    ) -> (
        TestFrame<R::Transaction>,
        SchedulerController<R, GreedyScheduler<R::Transaction>>,
    ) {
        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair,
            ..
        } = create_slow_genesis_config(u64::MAX);
        genesis_config.fee_rate_governor = FeeRateGovernor::new(5000, 0);
        let (bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let shared_leader_state = SharedLeaderState::new(None);

        let decision_maker = DecisionMaker::new(
            shared_leader_state.clone(),
            SharedAlpenglowSlotClock::default(),
        );

        let (banking_packet_sender, banking_packet_receiver) = bounded(1024);
        let receive_and_buffer =
            create_receive_and_buffer(banking_packet_receiver, bank_forks.clone());

        let (consume_work_senders, consume_work_receivers) = create_channels(num_threads);
        let (finished_consume_work_sender, finished_consume_work_receiver) = bounded(1024);

        let test_frame = TestFrame {
            bank,
            bank_forks: bank_forks.clone(),
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            finished_consume_work_sender,
        };

        let scheduler = GreedyScheduler::new(
            consume_work_senders,
            finished_consume_work_receiver,
            GreedySchedulerConfig::default(),
        );
        let exit = Arc::new(AtomicBool::new(false));
        let scheduler_controller = SchedulerController::new(
            exit,
            SchedulerConfig::default(),
            decision_maker,
            receive_and_buffer,
            bank_forks.read().unwrap().sharable_banks(),
            scheduler,
            vec![], // no actual workers with metrics to report, this can be empty
            Arc::new(SchedulerPriorityFloor::default()),
        );

        (test_frame, scheduler_controller)
    }

    fn create_and_fund_prioritized_transfer(
        bank: &Bank,
        mint_keypair: &Keypair,
        from_keypair: &Keypair,
        to_pubkey: &Pubkey,
        lamports: u64,
        compute_unit_price: u64,
        recent_blockhash: Hash,
    ) -> Transaction {
        // Fund the sending key, so that the transaction does not get filtered by the fee-payer check.
        {
            let transfer = solana_system_transaction::transfer(
                mint_keypair,
                &from_keypair.pubkey(),
                500_000, // just some amount that will always be enough
                bank.last_blockhash(),
            );
            bank.process_transaction(&transfer).unwrap();
        }

        let transfer = system_instruction::transfer(&from_keypair.pubkey(), to_pubkey, lamports);
        let prioritization = ComputeBudgetInstruction::set_compute_unit_price(compute_unit_price);
        let message = Message::new(&[transfer, prioritization], Some(&from_keypair.pubkey()));
        Transaction::new(&vec![from_keypair], message, recent_blockhash)
    }

    fn create_nonce_account_and_transaction(
        bank: &Bank,
        mint_keypair: &Keypair,
    ) -> (Transaction, Pubkey) {
        let nonce_pubkey = Pubkey::new_unique();
        let nonce_data = nonce::state::Data::new(
            mint_keypair.pubkey(),
            DurableNonce::from_blockhash(&Hash::new_unique()),
            5000,
        );
        let nonce_account = AccountSharedData::new_data(
            bank.get_minimum_balance_for_rent_exemption(nonce::state::State::size()),
            &nonce::versions::Versions::new(nonce::state::State::Initialized(nonce_data.clone())),
            &system_program::id(),
        )
        .unwrap();
        bank.store_account(&nonce_pubkey, &nonce_account);

        let ixs = [
            system_instruction::advance_nonce_account(&nonce_pubkey, &mint_keypair.pubkey()),
            system_instruction::transfer(&mint_keypair.pubkey(), &Pubkey::new_unique(), 1),
        ];
        let message = Message::new(&ixs, Some(&mint_keypair.pubkey()));
        let transaction = Transaction::new(&[mint_keypair], message, nonce_data.blockhash());
        (transaction, nonce_pubkey)
    }

    // `clear_container()` removes nonce map entries with nonce transactions
    #[test_case(false; "legacy")]
    #[test_case(true; "SIMD-0723")]
    fn test_clear_container_clears_nonce_entry(remove_durable_nonces: bool) {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            bank_forks,
            mint_keypair,
            banking_packet_sender,
            ..
        } = &mut test_frame;

        let mut new_bank = Bank::new_from_parent(bank.clone(), SlotLeader::new_unique(), 2);
        if !remove_durable_nonces {
            new_bank.deactivate_feature(&agave_feature_set::remove_durable_nonces::id());
        }
        let bank = &bank_forks
            .write()
            .unwrap()
            .insert(new_bank)
            .clone_without_scheduler();

        let (transaction, nonce_pubkey) = create_nonce_account_and_transaction(bank, mint_keypair);
        banking_packet_sender
            .send(to_banking_packet_batch(&[transaction]))
            .unwrap();
        test_receive_all(&mut scheduler_controller, &BufferedPacketsDecision::Hold);

        if remove_durable_nonces {
            assert!(
                scheduler_controller
                    .container
                    .get_nonce_transaction_priority_id(&nonce_pubkey)
                    .is_none()
            );
            return;
        }

        assert!(
            scheduler_controller
                .container
                .get_nonce_transaction_priority_id(&nonce_pubkey)
                .is_some()
        );

        scheduler_controller.clear_container();

        assert!(
            scheduler_controller
                .container
                .get_nonce_transaction_priority_id(&nonce_pubkey)
                .is_none()
        );
    }

    // `incremental_recheck()` removes nonce map entries with nonce transactions
    #[test_case(false; "legacy")]
    #[test_case(true; "SIMD-0723")]
    fn test_incremental_recheck_clears_nonce_entry(remove_durable_nonces: bool) {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            bank_forks,
            mint_keypair,
            banking_packet_sender,
            ..
        } = &mut test_frame;

        let mut new_bank = Bank::new_from_parent(bank.clone(), SlotLeader::new_unique(), 2);
        if !remove_durable_nonces {
            new_bank.deactivate_feature(&agave_feature_set::remove_durable_nonces::id());
        }
        let bank = &bank_forks
            .write()
            .unwrap()
            .insert(new_bank)
            .clone_without_scheduler();

        let (transaction, nonce_pubkey) = create_nonce_account_and_transaction(bank, mint_keypair);
        banking_packet_sender
            .send(to_banking_packet_batch(std::slice::from_ref(&transaction)))
            .unwrap();
        test_receive_all(&mut scheduler_controller, &BufferedPacketsDecision::Hold);

        if remove_durable_nonces {
            assert!(
                scheduler_controller
                    .container
                    .get_nonce_transaction_priority_id(&nonce_pubkey)
                    .is_none()
            );
            return;
        }

        assert!(
            scheduler_controller
                .container
                .get_nonce_transaction_priority_id(&nonce_pubkey)
                .is_some()
        );

        bank.process_transaction(&transaction).unwrap();
        scheduler_controller.incremental_recheck();

        assert!(
            scheduler_controller
                .container
                .get_nonce_transaction_priority_id(&nonce_pubkey)
                .is_none()
        );
    }

    fn test_receive_all<R: ReceiveAndBuffer>(
        scheduler_controller: &mut SchedulerController<R, impl Scheduler<R::Transaction>>,
        decision: &BufferedPacketsDecision,
    ) {
        fn count_check_results(stats: &ReceivingStats) -> usize {
            stats.num_dropped_without_parsing
                + stats.num_dropped_on_parsing_and_sanitization
                + stats.num_dropped_on_lock_validation
                + stats.num_dropped_on_compute_budget
                + stats.num_dropped_on_age
                + stats.num_dropped_on_already_processed
                + stats.num_dropped_on_fee_payer
                + stats.num_dropped_on_filter_key
                + stats.num_dropped_on_nonce_dedup
                + stats.num_buffered
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut num_received = 0;
        let mut num_check_results = 0;
        loop {
            let check_result_stats = scheduler_controller.drain_check_results(decision);
            let stats = scheduler_controller
                .receive_and_buffer_packets(decision)
                .unwrap();
            if num_received == 0
                && num_check_results == 0
                && stats.num_received == 0
                && count_check_results(&check_result_stats) == 0
            {
                return;
            }
            num_received += stats.num_received;
            num_check_results += count_check_results(&check_result_stats);
            if num_received > 0 && num_check_results == num_received {
                return;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for check-worker results"
            );
            std::thread::yield_now();
        }
    }

    // Helper function to let test receive and then schedule packets.
    // The order of operations here is convenient for testing, but does not
    // match the order of operations in the actual scheduler.
    // The actual scheduler will process immediately after the decision,
    // in order to keep the decision as recent as possible for processing.
    // In the tests, the decision will not become stale, so it is more convenient
    // to receive first and then schedule.
    fn test_receive_then_schedule<R: ReceiveAndBuffer>(
        scheduler_controller: &mut SchedulerController<R, impl Scheduler<R::Transaction>>,
    ) {
        let decision = scheduler_controller
            .decision_maker
            .make_consume_or_forward_decision();
        assert!(matches!(decision, BufferedPacketsDecision::Consume(_)));
        assert!(scheduler_controller.receive_completed().is_ok());

        test_receive_all(scheduler_controller, &decision);
        let now = Instant::now();
        let slot_time = decision
            .bank()
            .map(|bank| Duration::from_nanos_u128(bank.ns_per_slot))
            .unwrap();
        assert!(
            scheduler_controller
                .process_transactions(
                    &decision,
                    Some(&CostPacer {
                        block_limit: u64::MAX,
                        shared_block_cost: SharedBlockCost::new(0),
                        allocation_limit: u64::MAX,
                        shared_allocation: SharedAllocatedAccountsDataSize::new(0),
                        detection_time: now.checked_sub(slot_time).unwrap(),
                        fill_time: Some(slot_time.saturating_sub(Duration::from_millis(
                            DEFAULT_SCHEDULER_PACING_NON_FILL_TIME_MILLIS
                        ))),
                    }),
                    &now
                )
                .is_ok()
        );
    }

    #[test]
    #[should_panic(expected = "batch id 0 is not being tracked")]
    fn test_unexpected_batch_id() {
        let (test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            finished_consume_work_sender,
            ..
        } = &test_frame;

        finished_consume_work_sender
            .send(FinishedConsumeWork {
                work: ConsumeWork {
                    target_slot: 0,
                    batch_id: TransactionBatchId::new(0),
                    ids: vec![],
                    transactions: vec![],
                    max_ages: vec![],
                },
                retryable_indexes: vec![],
            })
            .unwrap();

        scheduler_controller.run().unwrap();
    }

    #[test]
    fn test_schedule_consume_single_threaded_no_conflicts() {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            ..
        } = &mut test_frame;

        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), None)));

        // Send packet batch to the scheduler - should do nothing until we become the leader.
        let tx1 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            1000,
            bank.last_blockhash(),
        );
        let tx2 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            2000,
            bank.last_blockhash(),
        );
        let tx1_hash = tx1.message().hash();
        let tx2_hash = tx2.message().hash();

        let txs = vec![tx1, tx2];
        banking_packet_sender
            .send(to_banking_packet_batch(&txs))
            .unwrap();

        test_receive_then_schedule(&mut scheduler_controller);
        let consume_work = consume_work_receivers[0].try_recv().unwrap();
        assert_eq!(consume_work.target_slot, bank.slot());
        assert_eq!(consume_work.ids.len(), 2);
        assert_eq!(consume_work.transactions.len(), 2);
        let message_hashes = consume_work
            .transactions
            .iter()
            .map(|tx| tx.message_hash())
            .collect_vec();
        assert_eq!(message_hashes, vec![&tx2_hash, &tx1_hash]);
    }

    #[test]
    fn test_schedule_consume_single_threaded_conflict() {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            ..
        } = &mut test_frame;

        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), None)));

        let pk = Pubkey::new_unique();
        let tx1 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &pk,
            1,
            1000,
            bank.last_blockhash(),
        );
        let tx2 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &pk,
            1,
            2000,
            bank.last_blockhash(),
        );
        let tx1_hash = tx1.message().hash();
        let tx2_hash = tx2.message().hash();

        let txs = vec![tx1, tx2];
        banking_packet_sender
            .send(to_banking_packet_batch(&txs))
            .unwrap();

        // We expect 2 batches to be scheduled
        test_receive_then_schedule(&mut scheduler_controller);
        let consume_work = consume_work_receivers[0].try_recv().unwrap();
        assert!(consume_work_receivers[0].try_recv().is_err());

        let num_txs_per_batch = consume_work.ids.len();
        let message_hashes = consume_work
            .transactions
            .iter()
            .map(|tx| tx.message_hash())
            .collect_vec();
        assert_eq!(num_txs_per_batch, 2);
        assert_eq!(message_hashes, vec![&tx2_hash, &tx1_hash]);
    }

    #[test]
    fn test_schedule_consume_single_threaded_multi_batch() {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            ..
        } = &mut test_frame;

        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), None)));

        // Send multiple batches - all get scheduled
        let txs1 = (0..2 * TARGET_NUM_TRANSACTIONS_PER_BATCH)
            .map(|i| {
                create_and_fund_prioritized_transfer(
                    bank,
                    mint_keypair,
                    &Keypair::new(),
                    &Pubkey::new_unique(),
                    i as u64,
                    1,
                    bank.last_blockhash(),
                )
            })
            .collect_vec();
        let txs2 = (0..2 * TARGET_NUM_TRANSACTIONS_PER_BATCH)
            .map(|i| {
                create_and_fund_prioritized_transfer(
                    bank,
                    mint_keypair,
                    &Keypair::new(),
                    &Pubkey::new_unique(),
                    i as u64,
                    2,
                    bank.last_blockhash(),
                )
            })
            .collect_vec();

        banking_packet_sender
            .send(to_banking_packet_batch(&txs1))
            .unwrap();
        banking_packet_sender
            .send(to_banking_packet_batch(&txs2))
            .unwrap();

        test_receive_then_schedule(&mut scheduler_controller);
        let consume_works = consume_work_receivers[0].try_iter().collect_vec();

        assert_eq!(
            consume_works.iter().map(|cw| cw.ids.len()).sum::<usize>(),
            4 * TARGET_NUM_TRANSACTIONS_PER_BATCH
        );
        assert!(
            consume_works
                .iter()
                .all(|cw| cw.ids.len() < TARGET_NUM_TRANSACTIONS_PER_BATCH)
        );
    }

    #[test]
    fn test_schedule_consume_simple_thread_selection() {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(2, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            ..
        } = &mut test_frame;

        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), None)));

        // Send 4 transactions w/o conflicts. 2 should be scheduled on each thread
        let txs = (0..4)
            .map(|i| {
                create_and_fund_prioritized_transfer(
                    bank,
                    mint_keypair,
                    &Keypair::new(),
                    &Pubkey::new_unique(),
                    1,
                    i * 10,
                    bank.last_blockhash(),
                )
            })
            .collect_vec();
        banking_packet_sender
            .send(to_banking_packet_batch(&txs))
            .unwrap();

        // Transactions 1, 2, and 3 have equal priority and are scheduled FIFO.
        // Thread 0: [1, 3]
        // Thread 1: [2, 0]
        let t0_expected = [1, 3]
            .into_iter()
            .map(|i| txs[i].message().hash())
            .collect_vec();
        let t1_expected = [2, 0]
            .into_iter()
            .map(|i| txs[i].message().hash())
            .collect_vec();

        test_receive_then_schedule(&mut scheduler_controller);
        let t0_actual = consume_work_receivers[0]
            .try_recv()
            .unwrap()
            .transactions
            .iter()
            .map(|tx| *tx.message_hash())
            .collect_vec();
        let t1_actual = consume_work_receivers[1]
            .try_recv()
            .unwrap()
            .transactions
            .iter()
            .map(|tx| *tx.message_hash())
            .collect_vec();

        assert_eq!(t0_actual, t0_expected);
        assert_eq!(t1_actual, t1_expected);
    }

    #[test]
    fn test_schedule_consume_retryable() {
        let (mut test_frame, mut scheduler_controller) =
            create_test_frame(1, test_create_transaction_view_receive_and_buffer);
        let TestFrame {
            bank,
            mint_keypair,
            shared_leader_state,
            banking_packet_sender,
            consume_work_receivers,
            finished_consume_work_sender,
            ..
        } = &mut test_frame;

        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), None)));

        // Send packet batch to the scheduler - should do nothing until we become the leader.
        let tx1 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            1000,
            bank.last_blockhash(),
        );
        let tx2 = create_and_fund_prioritized_transfer(
            bank,
            mint_keypair,
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            2000,
            bank.last_blockhash(),
        );
        let tx1_hash = tx1.message().hash();
        let tx2_hash = tx2.message().hash();

        let txs = vec![tx1, tx2];
        banking_packet_sender
            .send(to_banking_packet_batch(&txs))
            .unwrap();

        test_receive_then_schedule(&mut scheduler_controller);
        let consume_work = consume_work_receivers[0].try_recv().unwrap();
        assert_eq!(consume_work.ids.len(), 2);
        assert_eq!(consume_work.transactions.len(), 2);
        let message_hashes = consume_work
            .transactions
            .iter()
            .map(|tx| tx.message_hash())
            .collect_vec();
        assert_eq!(message_hashes, vec![&tx2_hash, &tx1_hash]);

        // Complete the batch - marking the second transaction as retryable
        finished_consume_work_sender
            .send(FinishedConsumeWork {
                work: consume_work,
                retryable_indexes: vec![RetryableIndex::new(1, true)],
            })
            .unwrap();

        // Transaction should be rescheduled
        test_receive_then_schedule(&mut scheduler_controller);
        let consume_work = consume_work_receivers[0].try_recv().unwrap();
        assert_eq!(consume_work.ids.len(), 1);
        assert_eq!(consume_work.transactions.len(), 1);
        let message_hashes = consume_work
            .transactions
            .iter()
            .map(|tx| tx.message_hash())
            .collect_vec();
        assert_eq!(message_hashes, vec![&tx1_hash]);
    }
}

#[cfg(test)]
mod saturation_state_tests {
    use super::*;

    fn saturation_watermark() -> usize {
        TOTAL_BUFFERED_PACKETS.saturating_mul(SATURATION_BUFFER_PCT as usize) / 100
    }

    fn desaturation_watermark() -> usize {
        TOTAL_BUFFERED_PACKETS.saturating_mul(DESATURATION_BUFFER_PCT as usize) / 100
    }

    fn make_state() -> (SaturationState, Arc<SchedulerPriorityFloor>) {
        let priority_floor = Arc::new(SchedulerPriorityFloor::new());
        let state = SaturationState::new(priority_floor.clone(), TOTAL_BUFFERED_PACKETS);
        (state, priority_floor)
    }

    #[test]
    fn starts_unsaturated() {
        let (mut state, floor) = make_state();
        assert!(!state.update(0, 0));
        assert_eq!(floor.get(), 0);
    }

    #[test]
    fn does_not_enter_when_buffer_below_saturation_watermark() {
        let (mut state, floor) = make_state();
        assert!(!state.update(saturation_watermark() - 1, 0));
        assert_eq!(floor.get(), 0);
    }

    #[test]
    fn enters_when_buffer_reaches_saturation_watermark() {
        let (mut state, _floor) = make_state();
        assert!(state.update(saturation_watermark(), 0));
    }

    #[test]
    fn enters_on_capacity_drops_even_below_watermark() {
        // Direct trigger: any on-capacity drop saturates regardless of
        // buffer-watermark — invariant to future changes in the trim policy.
        let (mut state, _floor) = make_state();
        assert!(state.update(0, 1));
    }

    #[test]
    fn publish_floor_writes_value() {
        let (state, floor) = make_state();
        state.publish_floor(42);
        assert_eq!(floor.get(), 42);
    }

    #[test]
    fn stays_saturated_at_desaturation_watermark() {
        let (mut state, _floor) = make_state();
        assert!(state.update(saturation_watermark(), 0));
        assert!(state.update(desaturation_watermark(), 0));
    }

    #[test]
    fn exits_when_buffer_drops_below_desaturation_watermark() {
        let (mut state, _floor) = make_state();
        assert!(state.update(saturation_watermark(), 0));
        assert!(!state.update(desaturation_watermark() - 1, 0));
    }

    #[test]
    fn stays_saturated_on_drops_even_below_desaturation_watermark() {
        // Direct trigger keeps us saturated even if the buffer has drained,
        // because drops in the same tick mean we still need backpressure.
        let (mut state, _floor) = make_state();
        assert!(state.update(saturation_watermark(), 0));
        assert!(state.update(desaturation_watermark() - 1, 1));
    }

    #[test]
    fn drop_clears_floor() {
        // The floor outlives the controller (it's shared with sigverify), so
        // tear-down must clear any stale value.
        let floor = Arc::new(SchedulerPriorityFloor::new());
        {
            let state = SaturationState::new(floor.clone(), TOTAL_BUFFERED_PACKETS);
            state.publish_floor(123);
            assert_eq!(floor.get(), 123);
        }
        assert_eq!(floor.get(), 0);
    }
}
