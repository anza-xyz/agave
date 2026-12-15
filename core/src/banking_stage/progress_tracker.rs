//! Service to send progress updates to the external scheduler.
//!

use {
    super::alpenglow_timing::{ALPENGLOW_PROGRESS_STEP, alpenglow_slot_progress},
    crate::banking_stage::consume_worker::ConsumeWorkerMetrics,
    agave_scheduler_bindings::ProgressMessage,
    agave_votor::slot_clock::{AlpenglowSlotInfo, SharedAlpenglowSlotClock},
    solana_clock::Slot,
    solana_cost_model::cost_tracker::{SharedAllocatedAccountsDataSize, SharedBlockCost},
    solana_poh::poh_recorder::SharedLeaderState,
    solana_runtime::bank::BankId,
    std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
        time::{Duration, Instant},
    },
};

const ALPENGLOW_PROGRESS_SPIN_DURATION: Duration = Duration::from_millis(1);

/// Spawns a thread to track and send progress updates.
pub fn spawn(
    exit: Arc<AtomicBool>,
    mut producer: shaq::spsc::Producer<ProgressMessage>,
    shared_leader_state: SharedLeaderState,
    worker_metrics: Vec<Arc<ConsumeWorkerMetrics>>,
    alpenglow_slot_clock: SharedAlpenglowSlotClock,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("solProgTrker".to_string())
        .spawn(move || {
            ProgressTracker::new(
                exit,
                shared_leader_state,
                worker_metrics,
                alpenglow_slot_clock,
            )
            .run(&mut producer);
        })
        .unwrap()
}

struct ProgressTracker {
    exit: Arc<AtomicBool>,
    shared_leader_state: SharedLeaderState,
    worker_metrics: Vec<(String, Arc<ConsumeWorkerMetrics>)>,
    alpenglow_slot_clock: SharedAlpenglowSlotClock,

    last_observed_bank_id: Option<BankId>,
    limit_and_shared_block_cost: Option<(u64, SharedBlockCost)>,
    limit_and_shared_allocated_accounts_data_size: Option<(u64, SharedAllocatedAccountsDataSize)>,
}

impl ProgressTracker {
    fn new(
        exit: Arc<AtomicBool>,
        shared_leader_state: SharedLeaderState,
        worker_metrics: Vec<Arc<ConsumeWorkerMetrics>>,
        alpenglow_slot_clock: SharedAlpenglowSlotClock,
    ) -> Self {
        Self {
            exit,
            shared_leader_state,
            worker_metrics: worker_metrics
                .into_iter()
                .enumerate()
                .map(|(id, metrics)| (id.to_string(), metrics))
                .collect(),
            alpenglow_slot_clock,

            last_observed_bank_id: None,
            limit_and_shared_block_cost: None,
            limit_and_shared_allocated_accounts_data_size: None,
        }
    }

    fn run(mut self, producer: &mut shaq::spsc::Producer<ProgressMessage>) {
        let mut last_published_progress = None;
        while !self.exit.load(Ordering::Relaxed) {
            if let Some(message) = self.produce_progress_message(Instant::now()) {
                let progress = (
                    message.leader_state,
                    message.current_slot,
                    message.current_slot_progress,
                    message.target_bank_time_ms,
                    self.last_observed_bank_id,
                );
                if Some(progress) != last_published_progress {
                    if !self.publish(producer, message) {
                        break; // external scheduler is so far behind we could not publish a message.
                    }
                    last_published_progress = Some(progress);
                }
            }

            self.worker_metrics
                .iter()
                .for_each(|(id, metrics)| metrics.maybe_report_and_reset(id));

            self.wait_for_next_progress_boundary();
        }
    }

    fn wait_for_next_progress_boundary(&self) {
        let deadline = self
            .alpenglow_slot_clock
            .load()
            .and_then(|slot_info| next_alpenglow_progress_deadline(&slot_info, Instant::now()));
        let Some(deadline) = deadline else {
            std::thread::yield_now();
            return;
        };

        let sleep_until = deadline
            .checked_sub(ALPENGLOW_PROGRESS_SPIN_DURATION)
            .unwrap_or(deadline);
        if let Some(sleep_duration) = sleep_until.checked_duration_since(Instant::now()) {
            std::thread::sleep(sleep_duration);
        }
        while Instant::now() < deadline && !self.exit.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
    }

    /// returns true if a message was published
    fn publish(
        &mut self,
        producer: &mut shaq::spsc::Producer<ProgressMessage>,
        message: ProgressMessage,
    ) -> bool {
        producer.try_write(message).is_ok()
    }

    /// Gets current progress and formats into expected message type.
    fn produce_progress_message(&mut self, now: Instant) -> Option<ProgressMessage> {
        let leader_state = self.shared_leader_state.load();
        let (next_leader_range_start, next_leader_range_end) = leader_state
            .next_leader_slot_range()
            .unwrap_or((u64::MAX, u64::MAX));
        let progress_message = if let Some(working_bank) = leader_state.working_bank() {
            let bank_id = working_bank.bank_id();
            // If new bank grab the cost tracker lock to get limits and shared costs.
            // This avoids needing to lock except on bank switches.
            if self.last_observed_bank_id != Some(bank_id) {
                let cost_tracker = working_bank.read_cost_tracker().unwrap();
                self.limit_and_shared_block_cost = Some((
                    cost_tracker.get_block_limit(),
                    cost_tracker.shared_block_cost(),
                ));
                self.limit_and_shared_allocated_accounts_data_size = Some((
                    cost_tracker.get_allocated_data_size_limit(),
                    cost_tracker.shared_allocated_accounts_data_size(),
                ));
                self.last_observed_bank_id = Some(bank_id);
            }

            let slot_duration = Duration::from_nanos_u128(working_bank.ns_per_slot);
            let (current_slot_progress, block_duration) =
                self.alpenglow_slot_clock
                    .load()
                    .map_or((0, slot_duration), |slot_info| {
                        let slot_info = AlpenglowSlotInfo {
                            slot_duration,
                            ..slot_info
                        };
                        let duration_since_slot_start =
                            now.saturating_duration_since(slot_info.started_at);
                        let progress = alpenglow_bank_progress(
                            working_bank.slot(),
                            &slot_info,
                            duration_since_slot_start,
                        );
                        let block_duration = if working_bank.slot() == slot_info.slot {
                            slot_info.first_slot_duration()
                        } else {
                            slot_duration
                        };
                        (progress, block_duration)
                    });

            ProgressMessage {
                leader_state: agave_scheduler_bindings::LEADER_READY,
                current_slot_progress,
                epoch: working_bank.epoch(),
                current_slot: working_bank.slot(),
                next_leader_slot: next_leader_range_start,
                leader_range_end: next_leader_range_end,
                remaining_cost_units: self.remaining_block_cost(),
                remaining_allocated_accounts_data_size: self
                    .remaining_allocated_accounts_data_size(),
                latest_blockhash: working_bank.last_blockhash().to_bytes(),
                target_bank_time_ms: target_bank_time_ms(block_duration.as_nanos()),
            }
        } else {
            self.last_observed_bank_id = None;
            self.limit_and_shared_block_cost = None;
            self.limit_and_shared_allocated_accounts_data_size = None;
            let (current_slot, current_slot_progress, window_expired) = {
                let slot_info = self.alpenglow_slot_clock.load()?;
                let duration_since_slot_start = now.saturating_duration_since(slot_info.started_at);
                // The estimate is only valid within the anchored window.
                // Stop reporting LEADER_STARTING when the anchored window expires.
                let window_expired = duration_since_slot_start >= slot_info.window_duration();
                let (slot, progress) =
                    alpenglow_slot_progress(&slot_info, duration_since_slot_start);
                (slot, progress, window_expired)
            };

            // No bank yet but we may already be inside our leader window.
            let leader_state = if !window_expired
                && (next_leader_range_start..=next_leader_range_end).contains(&current_slot)
            {
                agave_scheduler_bindings::LEADER_STARTING
            } else {
                agave_scheduler_bindings::NOT_LEADER
            };

            ProgressMessage {
                leader_state,
                current_slot_progress,
                epoch: 0,
                current_slot,
                next_leader_slot: next_leader_range_start,
                leader_range_end: next_leader_range_end,
                remaining_cost_units: 0,
                remaining_allocated_accounts_data_size: 0,
                latest_blockhash: [0; 32],
                target_bank_time_ms: 0,
            }
        };

        Some(progress_message)
    }

    /// If leader get the remaining block cost. Otherwise 0.
    fn remaining_block_cost(&self) -> u64 {
        self.limit_and_shared_block_cost
            .as_ref()
            .map(|(limit, shared_block_cost)| limit.saturating_sub(shared_block_cost.load()))
            .unwrap_or(0)
    }

    /// If leader get the remaining allocated accounts data size. Otherwise 0.
    fn remaining_allocated_accounts_data_size(&self) -> u64 {
        self.limit_and_shared_allocated_accounts_data_size
            .as_ref()
            .map(|(limit, shared_allocated_accounts_data_size)| {
                limit.saturating_sub(shared_allocated_accounts_data_size.load())
            })
            .unwrap_or(0)
    }
}

fn target_bank_time_ms(ns_per_slot: u128) -> u16 {
    let milliseconds = ns_per_slot.wrapping_div(1_000_000);
    u16::try_from(milliseconds).unwrap_or(u16::MAX)
}

fn next_alpenglow_progress_deadline(
    slot_info: &AlpenglowSlotInfo,
    now: Instant,
) -> Option<Instant> {
    let first_slot_duration = slot_info.first_slot_duration();
    let first_slot_end = slot_info.started_at.checked_add(first_slot_duration)?;
    let (started_at, slot_duration) = if now < first_slot_end {
        (slot_info.started_at, first_slot_duration)
    } else {
        (first_slot_end, slot_info.slot_duration)
    };
    let progress_interval = slot_duration / u32::from(100 / ALPENGLOW_PROGRESS_STEP);
    if progress_interval.is_zero() {
        return None;
    }

    let completed_intervals = now
        .saturating_duration_since(started_at)
        .as_nanos()
        .saturating_div(progress_interval.as_nanos());
    let next_boundary_nanos = completed_intervals
        .checked_add(1)?
        .checked_mul(progress_interval.as_nanos())?;
    let deadline = started_at.checked_add(Duration::from_nanos_u128(next_boundary_nanos))?;
    Some(if now < first_slot_end {
        deadline.min(first_slot_end)
    } else {
        deadline
    })
}

fn alpenglow_bank_progress(
    bank_slot: Slot,
    slot_info: &AlpenglowSlotInfo,
    elapsed: Duration,
) -> u8 {
    let (clock_slot, clock_progress) = alpenglow_slot_progress(slot_info, elapsed);
    match bank_slot.cmp(&clock_slot) {
        std::cmp::Ordering::Less => 100,
        std::cmp::Ordering::Equal => clock_progress,
        std::cmp::Ordering::Greater => 0,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*, agave_votor::common::HANDOVER_COMPENSATION,
        solana_epoch_schedule::MINIMUM_SLOTS_PER_EPOCH, solana_leader_schedule::SlotLeader,
        solana_poh::poh_recorder::LeaderState, solana_runtime::bank::Bank,
    };

    #[test]
    fn test_progress_tracker_produce_progress_message() {
        let now = Instant::now();
        let mut shared_leader_state = SharedLeaderState::new(None);
        let clock = SharedAlpenglowSlotClock::default();
        let slot_duration = Duration::from_millis(200);

        let mut progress_tracker = ProgressTracker::new(
            Arc::default(),
            shared_leader_state.clone(),
            vec![],
            clock.clone(),
        );

        assert!(progress_tracker.produce_progress_message(now).is_none());
        let slot_info = AlpenglowSlotInfo {
            slot: 0,
            started_at: now,
            slot_duration,
            compensation_enabled: false,
        };
        clock.update(slot_info);
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 0);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.next_leader_slot, u64::MAX);
        assert_eq!(message.leader_range_end, u64::MAX);
        assert_eq!(message.epoch, 0);
        assert_eq!(message.remaining_cost_units, 0);
        assert_eq!(message.remaining_allocated_accounts_data_size, 0);
        assert_eq!(message.latest_blockhash, [0; 32]);
        assert_eq!(message.target_bank_time_ms, 0);

        clock.update_leader(AlpenglowSlotInfo {
            slot: 2,
            ..slot_info
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 2);
        assert_eq!(message.next_leader_slot, u64::MAX);
        assert_eq!(message.leader_range_end, u64::MAX);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.epoch, 0);
        assert_eq!(message.latest_blockhash, [0; 32]);
        assert_eq!(message.target_bank_time_ms, 0);

        // Next leader slot is in the future - should be NOT_LEADER.
        shared_leader_state.store(Arc::new(LeaderState::new(None, Some((4, 7)))));
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 2);
        assert_eq!(message.next_leader_slot, 4);
        assert_eq!(message.leader_range_end, 7);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.epoch, 0);
        assert_eq!(message.latest_blockhash, [0; 32]);
        assert_eq!(message.target_bank_time_ms, 0);

        // In leader slot but no bank yet - should be LEADER_STARTING.
        // The clock places us 5% into slot 4.
        clock.update_leader(AlpenglowSlotInfo {
            slot: 4,
            started_at: now - slot_duration / 20,
            ..slot_info
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(
            message.leader_state,
            agave_scheduler_bindings::LEADER_STARTING
        );
        assert_eq!(message.current_slot, 4);
        assert_eq!(message.next_leader_slot, 4);
        assert_eq!(message.leader_range_end, 7);
        assert_eq!(message.current_slot_progress, 5);
        assert_eq!(message.epoch, 0);
        assert_eq!(message.latest_blockhash, [0; 32]);
        assert_eq!(message.target_bank_time_ms, 0);

        // A clock observation can also start in the middle of a leader window.
        shared_leader_state.store(Arc::new(LeaderState::new(None, Some((5, 7)))));
        clock.update_leader(AlpenglowSlotInfo {
            slot: 5,
            ..slot_info
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.current_slot, 5);
        assert_eq!(
            message.leader_state,
            agave_scheduler_bindings::LEADER_STARTING
        );
    }

    #[test]
    fn test_progress_tracker_produce_progress_message_with_working_bank() {
        let now = Instant::now();
        let mut shared_leader_state = SharedLeaderState::new(None);
        let clock = SharedAlpenglowSlotClock::default();
        let mut progress_tracker = ProgressTracker::new(
            Arc::default(),
            shared_leader_state.clone(),
            vec![],
            clock.clone(),
        );

        let (mut genesis_config, _) = solana_genesis_config::create_genesis_config(1);
        solana_runtime::genesis_utils::add_genesis_vote_reward_account(&mut genesis_config);
        let (bank, _bank_forks) =
            Bank::new_for_tests(&genesis_config).wrap_with_bank_forks_for_tests();
        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), Some((4, 7)))));

        // With a working bank - should be LEADER_READY.
        assert!(!bank.is_complete());
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::LEADER_READY);
        assert_eq!(message.current_slot, bank.slot());
        assert_eq!(message.next_leader_slot, 4);
        assert_eq!(message.leader_range_end, 7);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.epoch, bank.epoch());
        assert_eq!(
            message.remaining_allocated_accounts_data_size,
            bank.read_cost_tracker()
                .unwrap()
                .get_allocated_data_size_limit()
        );
        assert_eq!(message.latest_blockhash, bank.last_blockhash().to_bytes());
        assert_eq!(
            message.target_bank_time_ms,
            target_bank_time_ms(bank.ns_per_slot)
        );

        bank.fill_bank_with_ticks_for_tests();
        assert!(bank.is_complete());
        // Completing PoH ticks alone does not advance clock-based progress.
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.current_slot_progress, 0);
        clock.update_leader(AlpenglowSlotInfo {
            slot: bank.slot(),
            started_at: now - Duration::from_nanos_u128(bank.ns_per_slot),
            slot_duration: Duration::from_nanos_u128(bank.ns_per_slot),
            compensation_enabled: false,
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::LEADER_READY);
        assert_eq!(message.current_slot, bank.slot());
        assert_eq!(message.next_leader_slot, 4);
        assert_eq!(message.leader_range_end, 7);
        assert_eq!(message.current_slot_progress, 100);
        assert_eq!(message.epoch, bank.epoch());
        assert_eq!(message.latest_blockhash, bank.last_blockhash().to_bytes());
        assert_eq!(
            message.target_bank_time_ms,
            target_bank_time_ms(bank.ns_per_slot)
        );

        // Child bank past the first epoch boundary - epoch should advance.
        let child_bank = Arc::new(Bank::new_from_parent(
            bank,
            SlotLeader::new_unique(),
            MINIMUM_SLOTS_PER_EPOCH,
        ));
        assert_eq!(child_bank.epoch(), 1);
        shared_leader_state.store(Arc::new(LeaderState::new(
            Some(child_bank.clone()),
            Some((MINIMUM_SLOTS_PER_EPOCH, MINIMUM_SLOTS_PER_EPOCH + 3)),
        )));
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::LEADER_READY);
        assert_eq!(message.current_slot, child_bank.slot());
        assert_eq!(message.next_leader_slot, MINIMUM_SLOTS_PER_EPOCH);
        assert_eq!(message.leader_range_end, MINIMUM_SLOTS_PER_EPOCH + 3);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.epoch, child_bank.epoch());
        assert_eq!(
            message.latest_blockhash,
            child_bank.last_blockhash().to_bytes()
        );
        assert_eq!(
            message.target_bank_time_ms,
            target_bank_time_ms(child_bank.ns_per_slot)
        );
    }

    #[test]
    fn test_next_alpenglow_progress_deadline() {
        let started_at = Instant::now();
        let deadline = |elapsed_ms, duration_ms, compensation_enabled| {
            next_alpenglow_progress_deadline(
                &AlpenglowSlotInfo {
                    slot: 4,
                    started_at,
                    slot_duration: Duration::from_millis(duration_ms),
                    compensation_enabled,
                },
                started_at + Duration::from_millis(elapsed_ms),
            )
            .map(|deadline| deadline.duration_since(started_at))
        };
        assert_eq!(deadline(0, 400, false), Some(Duration::from_millis(20)));
        assert_eq!(deadline(19, 400, false), Some(Duration::from_millis(20)));
        assert_eq!(deadline(20, 400, false), Some(Duration::from_millis(40)));
        assert_eq!(deadline(413, 200, false), Some(Duration::from_millis(420)));
        assert_eq!(deadline(0, 0, false), None);
        assert_eq!(deadline(174, 200, true), Some(Duration::from_millis(175)));
        assert_eq!(deadline(175, 200, true), Some(Duration::from_millis(185)));
    }

    #[test]
    fn test_alpenglow_bank_progress() {
        let slot_duration = Duration::from_millis(400);
        let started_at = Instant::now();
        let bank_progress = |bank_slot, slot, elapsed| {
            alpenglow_bank_progress(
                bank_slot,
                &AlpenglowSlotInfo {
                    slot,
                    started_at,
                    slot_duration,
                    compensation_enabled: false,
                },
                elapsed,
            )
        };
        assert_eq!(bank_progress(4, 4, Duration::from_millis(399)), 95);
        assert_eq!(bank_progress(4, 4, slot_duration), 100);
        assert_eq!(bank_progress(5, 4, slot_duration), 0);
        assert_eq!(bank_progress(7, 8, Duration::ZERO), 100);
        assert_eq!(bank_progress(8, 4, Duration::from_millis(1_600)), 0);
    }

    #[test]
    fn test_progress_tracker_uses_compensated_first_slot_duration() {
        let started_at = Instant::now();
        let root_bank = Arc::new(Bank::new_for_tests(
            &solana_genesis_config::create_genesis_config(1).0,
        ));
        let first_bank = Arc::new(Bank::new_from_parent(
            root_bank,
            SlotLeader::new_unique(),
            4,
        ));
        let slot_duration = Duration::from_nanos_u128(first_bank.ns_per_slot);
        let first_slot_duration = slot_duration - HANDOVER_COMPENSATION;
        let clock = SharedAlpenglowSlotClock::default();
        clock.update(AlpenglowSlotInfo {
            slot: 4,
            started_at,
            slot_duration,
            compensation_enabled: true,
        });
        let mut leader_state = SharedLeaderState::new(Some((4, 7)));
        leader_state.store(Arc::new(LeaderState::new(
            Some(first_bank.clone()),
            Some((4, 7)),
        )));
        let mut tracker = ProgressTracker::new(Arc::default(), leader_state.clone(), vec![], clock);

        let message = tracker
            .produce_progress_message(started_at + first_slot_duration - Duration::from_nanos(1))
            .unwrap();
        assert_eq!(message.current_slot_progress, 95);
        assert_eq!(
            message.target_bank_time_ms,
            first_slot_duration.as_millis() as u16
        );

        let second_bank = Arc::new(Bank::new_from_parent(
            first_bank,
            SlotLeader::new_unique(),
            5,
        ));
        leader_state.store(Arc::new(LeaderState::new(Some(second_bank), Some((5, 7)))));
        let message = tracker
            .produce_progress_message(started_at + first_slot_duration + slot_duration / 10)
            .unwrap();
        assert_eq!(message.current_slot, 5);
        assert_eq!(message.current_slot_progress, 10);
        assert_eq!(
            message.target_bank_time_ms,
            slot_duration.as_millis() as u16
        );

        leader_state.store(Arc::new(LeaderState::new(None, Some((5, 7)))));
        let message = tracker
            .produce_progress_message(started_at + first_slot_duration)
            .unwrap();
        assert_eq!(
            message.leader_state,
            agave_scheduler_bindings::LEADER_STARTING
        );
        assert_eq!(message.current_slot, 5);
        let message = tracker
            .produce_progress_message(started_at + first_slot_duration + slot_duration * 3)
            .unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
    }

    #[test]
    fn test_alpenglow_progress_without_working_bank() {
        let now = Instant::now();
        let alpenglow_slot_clock = SharedAlpenglowSlotClock::default();
        let mut progress_tracker = ProgressTracker::new(
            Arc::default(),
            SharedLeaderState::new(Some((4, 7))),
            vec![],
            alpenglow_slot_clock.clone(),
        );

        assert!(progress_tracker.produce_progress_message(now).is_none());

        alpenglow_slot_clock.update(AlpenglowSlotInfo {
            slot: 4,
            started_at: now,
            slot_duration: Duration::from_secs(10),
            compensation_enabled: false,
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(
            message.leader_state,
            agave_scheduler_bindings::LEADER_STARTING
        );
        assert_eq!(message.current_slot, 4);
        assert_eq!(message.current_slot_progress, 0);
        assert_eq!(message.next_leader_slot, 4);
        assert_eq!(message.leader_range_end, 7);

        alpenglow_slot_clock.update_leader(AlpenglowSlotInfo {
            slot: 4,
            started_at: now - Duration::from_secs(40),
            slot_duration: Duration::from_secs(10),
            compensation_enabled: false,
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 7);
        assert_eq!(message.current_slot_progress, 100);

        alpenglow_slot_clock.update(AlpenglowSlotInfo {
            slot: 8,
            started_at: now,
            slot_duration: Duration::from_secs(10),
            compensation_enabled: false,
        });
        let message = progress_tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 8);
        assert_eq!(message.current_slot_progress, 0);
    }

    #[test]
    fn test_alpenglow_progress_stops_at_window_end() {
        let now = Instant::now();
        for (anchor_slot, slot_duration) in [
            (4, Duration::from_secs(60)),
            (5, Duration::from_secs(60)),
            (7, Duration::from_secs(60)),
            (4, Duration::ZERO),
        ] {
            let clock = SharedAlpenglowSlotClock::default();
            let mut tracker = ProgressTracker::new(
                Arc::default(),
                SharedLeaderState::new(Some((24, 27))),
                vec![],
                clock.clone(),
            );
            let window_duration = slot_duration * (8 - anchor_slot) as u32;
            clock.update(AlpenglowSlotInfo {
                slot: anchor_slot,
                started_at: now - window_duration,
                slot_duration,
                compensation_enabled: false,
            });
            let message = tracker.produce_progress_message(now).unwrap();
            assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
            assert_eq!(message.current_slot, 7);
            assert_eq!(message.current_slot_progress, 100);

            // A new observation replaces the capped progress estimate.
            clock.update(AlpenglowSlotInfo {
                slot: 8,
                started_at: now,
                slot_duration: Duration::from_secs(60),
                compensation_enabled: false,
            });
            let message = tracker.produce_progress_message(now).unwrap();
            assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
            assert_eq!(message.current_slot, 8);
            assert_eq!(message.current_slot_progress, 0);
        }
    }

    #[test]
    fn test_alpenglow_progress_with_expired_clock_and_working_bank() {
        let now = Instant::now();
        let bank = Arc::new(Bank::new_for_tests(
            &solana_genesis_config::create_genesis_config(1).0,
        ));
        let clock = SharedAlpenglowSlotClock::default();
        clock.update(AlpenglowSlotInfo {
            slot: 0,
            started_at: now - Duration::from_secs(4),
            slot_duration: Duration::from_secs(1),
            compensation_enabled: false,
        });
        let mut shared_leader_state = SharedLeaderState::new(Some((0, 3)));
        shared_leader_state.store(Arc::new(LeaderState::new(Some(bank.clone()), Some((0, 3)))));
        let mut tracker =
            ProgressTracker::new(Arc::default(), shared_leader_state.clone(), vec![], clock);

        let message = tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::LEADER_READY);
        assert_eq!(message.current_slot, bank.slot());
        assert_eq!(message.current_slot_progress, 100);

        shared_leader_state.store(Arc::new(LeaderState::new(None, Some((4, 7)))));
        let message = tracker.produce_progress_message(now).unwrap();
        assert_eq!(message.leader_state, agave_scheduler_bindings::NOT_LEADER);
        assert_eq!(message.current_slot, 3);
        assert_eq!(message.current_slot_progress, 100);
    }

    #[test]
    fn test_progress_tracker_remaining_costs() {
        let mut progress_tracker = ProgressTracker::new(
            Arc::default(),
            SharedLeaderState::new(None),
            vec![],
            SharedAlpenglowSlotClock::default(),
        );

        // No bank - no block cost set (0).
        assert_eq!(0, progress_tracker.remaining_block_cost());
        assert_eq!(0, progress_tracker.remaining_allocated_accounts_data_size());

        let block_limit = 10_000;
        progress_tracker.limit_and_shared_block_cost = Some((block_limit, SharedBlockCost::new(0)));
        assert_eq!(block_limit, progress_tracker.remaining_block_cost());
        progress_tracker.limit_and_shared_block_cost =
            Some((block_limit, SharedBlockCost::new(block_limit / 2)));
        assert_eq!(block_limit / 2, progress_tracker.remaining_block_cost());

        let allocated_accounts_data_size_limit = 20_000;
        progress_tracker.limit_and_shared_allocated_accounts_data_size = Some((
            allocated_accounts_data_size_limit,
            SharedAllocatedAccountsDataSize::new(0),
        ));
        assert_eq!(
            allocated_accounts_data_size_limit,
            progress_tracker.remaining_allocated_accounts_data_size()
        );
        progress_tracker.limit_and_shared_allocated_accounts_data_size = Some((
            allocated_accounts_data_size_limit,
            SharedAllocatedAccountsDataSize::new(allocated_accounts_data_size_limit / 2),
        ));
        assert_eq!(
            allocated_accounts_data_size_limit / 2,
            progress_tracker.remaining_allocated_accounts_data_size()
        );
    }
}
