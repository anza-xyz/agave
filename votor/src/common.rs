use {
    agave_votor_messages::fraction::Fraction,
    crossbeam_channel::{Sender, TrySendError},
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    solana_runtime::{bank::Bank, leader_schedule_utils::leader_slot_index},
    std::time::Duration,
};

// Core consensus types and constants

pub(crate) const MAX_NOTAR_FALLBACK_BLOCKS: usize = 4;

pub(crate) const SAFE_TO_NOTAR_MIN_NOTARIZE_ONLY: Fraction = Fraction::from_percentage(40);
pub(crate) const SAFE_TO_NOTAR_MIN_NOTARIZE_FOR_NOTARIZE_OR_SKIP: Fraction =
    Fraction::from_percentage(20);
pub(crate) const SAFE_TO_NOTAR_MIN_NOTARIZE_AND_SKIP: Fraction = Fraction::from_percentage(60);

pub(crate) const SAFE_TO_SKIP_THRESHOLD: Fraction = Fraction::from_percentage(40);

/// Time bound assumed on network transmission delays during periods of synchrony.
pub const DELTA: Duration = Duration::from_millis(250);

/// Time gained through optimistic block production before ParentReady.
pub const HANDOVER_COMPENSATION: Duration = Duration::from_millis(25);

/// SIMD-0630 applies from the first slot of the activation epoch. Include pending
/// activation so a root from the previous epoch can resolve that boundary.
pub fn flh_slot_time_compensation_enabled(bank: &Bank, slot: Slot) -> bool {
    let feature_id = agave_feature_set::flh_slot_time_compensation::id();
    let epoch_schedule = bank.epoch_schedule();
    bank.feature_set
        .activated_slot(&feature_id)
        .or_else(|| bank.compute_pending_activation_slot(&feature_id))
        .is_some_and(|activation_slot| {
            epoch_schedule.get_epoch(slot) >= epoch_schedule.get_epoch(activation_slot)
        })
}

/// Compensation for the first slot in a leader window.
pub fn leader_handover_compensation(slot: Slot, enabled: bool) -> Duration {
    if enabled && leader_slot_index(slot) == 0 {
        HANDOVER_COMPENSATION
    } else {
        Duration::ZERO
    }
}

/// Base leader handover timeout: Time after parent-ready that a validator would
/// see a leaders first fec set if that leader sent it at the very start of their
/// window.
pub(crate) const DELTA_TIMEOUT: Duration = Duration::from_millis(400);

/// Timeout for standstill detection mechanism.
pub(crate) const DELTA_STANDSTILL: Duration = Duration::from_millis(10_000);

/// Wrapper to do non-blocking send and drop msg if channel is full.
/// Returns:
/// - Err(channel_name) on channel disconnect.
pub(crate) fn nonblocking_send<T>(
    my_pubkey: &Pubkey,
    sender: &Sender<T>,
    msg: T,
    channel_name: &'static str,
) -> Result<(), &'static str> {
    match sender.try_send(msg) {
        Ok(()) => Ok(()),
        Err(TrySendError::Disconnected(_)) => Err(channel_name),
        Err(TrySendError::Full(_)) => {
            warn!("{my_pubkey}: channel \"{channel_name}\" is full, dropping msg");
            Ok(())
        }
    }
}

/// Wrapper to do blocking send if channel is full.  Returns Err(channel_name) on channel disconnect.
pub(crate) fn blocking_send<T>(
    my_pubkey: &Pubkey,
    sender: &Sender<T>,
    msg: T,
    channel_name: &'static str,
) -> Result<(), &'static str> {
    match sender.try_send(msg) {
        Ok(()) => Ok(()),
        Err(TrySendError::Disconnected(_)) => Err(channel_name),
        Err(TrySendError::Full(msg)) => {
            warn!("{my_pubkey}: channel \"{channel_name}\" is full, resorting to blocking send");
            sender.send(msg).map_err(|_| channel_name)
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_epoch_schedule::EpochSchedule,
        solana_feature_gate_interface::{Feature, create_account},
        solana_leader_schedule::SlotLeader,
        solana_runtime::{bank::Bank, genesis_utils::create_genesis_config},
        std::sync::Arc,
    };

    #[test]
    fn test_flh_slot_time_compensation_effective_epoch() {
        let mut genesis_config = create_genesis_config(10_000).genesis_config;
        genesis_config.epoch_schedule = EpochSchedule::custom(32, 32, false);
        let mut bank = Bank::new_for_tests(&genesis_config);
        let feature_id = agave_feature_set::flh_slot_time_compensation::id();
        bank.deactivate_feature(&feature_id);
        assert!(!flh_slot_time_compensation_enabled(&bank, 32));
        bank.store_account(&feature_id, &create_account(&Feature::default(), 1));

        let pending_bank = Arc::new(bank);

        // Slot 32 was skipped. The first bank in epoch 1 records activation at 33.
        let activation_bank =
            Bank::new_from_parent(pending_bank.clone(), SlotLeader::new_unique(), 33);
        assert_eq!(
            activation_bank.feature_set.activated_slot(&feature_id),
            Some(33)
        );
        for bank in [pending_bank.as_ref(), &activation_bank] {
            assert!(!flh_slot_time_compensation_enabled(bank, 31));
            assert!(flh_slot_time_compensation_enabled(bank, 32));
        }
    }
}
