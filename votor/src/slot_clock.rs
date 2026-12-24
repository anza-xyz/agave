use {
    crate::common::{HANDOVER_COMPENSATION, flh_slot_time_compensation_enabled},
    arc_swap::ArcSwapOption,
    solana_clock::Slot,
    solana_runtime::{
        bank::Bank,
        leader_schedule_utils::{
            first_of_consecutive_leader_slots, leader_slot_index, remaining_slots_in_window,
        },
    },
    std::{
        sync::Arc,
        time::{Duration, Instant},
    },
};

/// Local timing for an Alpenglow leader window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlpenglowSlotInfo {
    /// The observed start slot, which can be mid-window after a restart.
    pub slot: Slot,
    /// When the slot start was observed locally.
    pub started_at: Instant,
    /// The regular slot duration within the window.
    pub slot_duration: Duration,
    /// A mid-window restart can have compensation enabled without shortening the observed slot.
    pub compensation_enabled: bool,
}

impl AlpenglowSlotInfo {
    pub fn new(bank: &Bank, slot: Slot, started_at: Instant) -> Self {
        Self {
            slot,
            started_at,
            slot_duration: Duration::from_nanos_u128(bank.ns_per_slot_at_slot(slot)),
            compensation_enabled: flh_slot_time_compensation_enabled(bank, slot),
        }
    }

    /// Compensation can consume the first slot, but never the network timeout or later slots.
    pub fn handover_compensation(&self) -> Duration {
        if self.compensation_enabled && leader_slot_index(self.slot) == 0 {
            HANDOVER_COMPENSATION.min(self.slot_duration)
        } else {
            Duration::ZERO
        }
    }

    pub fn first_slot_duration(&self) -> Duration {
        self.duration_for_slots(1)
    }

    pub fn duration_for_slots(&self, count: u32) -> Duration {
        self.slot_duration
            .saturating_mul(count)
            .saturating_sub(self.handover_compensation())
    }

    pub fn window_duration(&self) -> Duration {
        self.duration_for_slots(remaining_slots_in_window(self.slot) as u32)
    }
}

/// Lock-free shared access to the latest observed Alpenglow leader window.
#[derive(Clone, Default)]
pub struct SharedAlpenglowSlotClock(Arc<ArcSwapOption<AlpenglowSlotInfo>>);

impl SharedAlpenglowSlotClock {
    /// Updates the latest observed leader window.
    ///
    /// Duplicate, out-of-order, or recovery events within an already observed
    /// window must not restart progress, even if vote history was pruned.
    pub fn update(&self, slot_info: AlpenglowSlotInfo) {
        let slot = slot_info.slot;
        let slot_info = Arc::new(slot_info);
        self.0.rcu(|current| {
            if current.as_ref().is_some_and(|current| {
                first_of_consecutive_leader_slots(current.slot)
                    >= first_of_consecutive_leader_slots(slot)
            }) {
                current.clone()
            } else {
                Some(slot_info.clone())
            }
        });
    }

    /// Updates the clock for a leader window, replacing an existing observation
    /// of the same window when ParentReady is received.
    pub fn update_leader(&self, slot_info: AlpenglowSlotInfo) {
        let slot = slot_info.slot;
        let slot_info = Arc::new(slot_info);
        self.0.rcu(|current| {
            if current.as_ref().is_some_and(|current| current.slot > slot) {
                current.clone()
            } else {
                Some(slot_info.clone())
            }
        });
    }

    /// Loads the latest observed leader window.
    pub fn load(&self) -> Option<AlpenglowSlotInfo> {
        self.0.load().as_ref().map(|slot_info| **slot_info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handover_compensation_only_applies_to_first_slot() {
        let slot_duration = Duration::from_millis(400);
        let mut timing = AlpenglowSlotInfo {
            slot: 0,
            started_at: Instant::now(),
            slot_duration,
            compensation_enabled: false,
        };
        assert_eq!(timing.handover_compensation(), Duration::ZERO);
        timing.compensation_enabled = true;
        assert_eq!(timing.handover_compensation(), HANDOVER_COMPENSATION);
        assert_eq!(timing.duration_for_slots(0), Duration::ZERO);
        assert_eq!(
            timing.first_slot_duration(),
            slot_duration - HANDOVER_COMPENSATION
        );
        assert_eq!(
            timing.window_duration(),
            slot_duration * 4 - HANDOVER_COMPENSATION
        );
        timing.slot = 1;
        assert_eq!(timing.handover_compensation(), Duration::ZERO);
    }

    #[test]
    fn test_window_duration_with_short_slots() {
        let timing = AlpenglowSlotInfo {
            slot: 4,
            started_at: Instant::now(),
            slot_duration: HANDOVER_COMPENSATION / 2,
            compensation_enabled: true,
        };
        assert_eq!(timing.handover_compensation(), timing.slot_duration);
        assert_eq!(timing.first_slot_duration(), Duration::ZERO);
        assert_eq!(timing.duration_for_slots(2), timing.slot_duration);
        assert_eq!(timing.window_duration(), timing.slot_duration * 3);
    }

    #[test]
    fn test_shared_alpenglow_slot_clock() {
        let clock = SharedAlpenglowSlotClock::default();
        let started_at = Instant::now();
        let slot_duration = Duration::from_millis(400);

        assert_eq!(clock.load(), None);

        let slot_info = AlpenglowSlotInfo {
            slot: 4,
            started_at,
            slot_duration,
            compensation_enabled: false,
        };
        clock.update(slot_info);
        assert_eq!(clock.load(), Some(slot_info));

        clock.update(AlpenglowSlotInfo {
            started_at: started_at + Duration::from_millis(1),
            slot_duration: Duration::from_millis(200),
            ..slot_info
        });
        clock.update(AlpenglowSlotInfo {
            slot: 3,
            ..slot_info
        });
        assert_eq!(clock.load(), Some(slot_info));

        // Recovery for a later slot in the same window must keep the anchor.
        clock.update(AlpenglowSlotInfo {
            slot: 5,
            started_at: started_at + slot_duration,
            slot_duration: Duration::from_millis(200),
            ..slot_info
        });
        clock.update(AlpenglowSlotInfo {
            slot: 7,
            started_at: started_at + slot_duration * 3,
            ..slot_info
        });
        assert_eq!(clock.load(), Some(slot_info));

        let next = AlpenglowSlotInfo {
            slot: 8,
            started_at: started_at + slot_duration * 4,
            slot_duration: Duration::from_millis(200),
            ..slot_info
        };
        clock.update(next);
        assert_eq!(clock.load(), Some(next));

        let replacement = AlpenglowSlotInfo {
            started_at: next.started_at + Duration::from_millis(2),
            compensation_enabled: true,
            ..next
        };
        clock.update_leader(replacement);
        assert_eq!(clock.load(), Some(replacement));

        clock.update_leader(slot_info);
        assert_eq!(clock.load(), Some(replacement));
    }

    #[test]
    fn test_shared_alpenglow_slot_clock_mid_window_recovery() {
        let clock = SharedAlpenglowSlotClock::default();
        let started_at = Instant::now();
        let slot_duration = Duration::from_millis(200);

        // A previously unobserved window can first be anchored by recovery.
        let slot_info = AlpenglowSlotInfo {
            slot: 5,
            started_at,
            slot_duration,
            compensation_enabled: true,
        };
        assert_eq!(slot_info.first_slot_duration(), slot_duration);
        assert_eq!(slot_info.window_duration(), slot_duration * 3);
        clock.update(slot_info);
        clock.update(AlpenglowSlotInfo {
            slot: 6,
            started_at: started_at + slot_duration,
            ..slot_info
        });
        clock.update(AlpenglowSlotInfo {
            slot: 4,
            ..slot_info
        });
        assert_eq!(clock.load(), Some(slot_info));

        // Local production may still replace the timer on a parent switch.
        let replacement = AlpenglowSlotInfo {
            started_at: started_at + slot_duration,
            ..slot_info
        };
        clock.update_leader(replacement);
        assert_eq!(clock.load(), Some(replacement));

        clock.update(AlpenglowSlotInfo {
            slot: 8,
            started_at: replacement.started_at + slot_duration,
            ..slot_info
        });
        assert_eq!(clock.load().unwrap().slot, 8);
    }
}
