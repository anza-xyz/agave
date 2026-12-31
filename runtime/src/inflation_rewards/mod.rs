//! Information about stake and voter rewards based on stake state.
#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
use {
    self::points::{
        CalculatedStakePoints, CalculationEnvironment, InflationPointCalculationEvent,
        SkippedReason, calculate_stake_points_and_credits,
    },
    crate::reward_epoch_delegated_stakes::RewardEpochDelegatedStakes,
    solana_instruction_error::InstructionError,
    solana_stake_interface::{
        error::StakeError,
        state::{Stake, StakeActivationStatus},
    },
    solana_vote_interface::state::vote_state_v5::AccumulatedLamports,
};

pub mod points;

/// Maximum commission, in basis points.
pub(crate) const MAX_BPS: u16 = 10_000;
/// Maximum commission, in basis points, expressed as a u128
pub(crate) const MAX_BPS_U128: u128 = MAX_BPS as u128;

#[derive(Debug, PartialEq, Eq)]
struct CalculatedStakeRewards {
    staker_rewards: u64,
    voter_rewards: u64,
    new_credits_observed: u64,
}

/// Redeems rewards for the given epoch, stake state and vote state.
/// Returns a tuple of:
/// * Stakers reward
/// * Voters reward
/// * Updated stake information
#[allow(clippy::too_many_arguments)]
pub(crate) fn redeem_rewards<'a>(
    mut stake: Stake,
    voter_commission_bps: u16,
    latest_accumulated_lamports: Option<AccumulatedLamports>,
    calculation_environment: CalculationEnvironment<'a>,
    inflation_point_calc_tracer: Option<impl Fn(&InflationPointCalculationEvent)>,
    reward_epoch_delegated_stakes: &RewardEpochDelegatedStakes,
    current_lamports: u64,
    minimum_lamports: u64,
) -> Result<(u64, u64, Stake), InstructionError> {
    if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
        let CalculationEnvironment {
            rewarded_epoch,
            stake_history,
            new_rate_activation_epoch,
            ..
        } = calculation_environment;
        let effective_stake_at_rewarded_epoch =
            stake.stake_v2(rewarded_epoch, stake_history, new_rate_activation_epoch);
        inflation_point_calc_tracer(
            &InflationPointCalculationEvent::EffectiveStakeAtRewardedEpoch(
                effective_stake_at_rewarded_epoch,
            ),
        );
        inflation_point_calc_tracer(&InflationPointCalculationEvent::PriorTotalLamports(
            current_lamports,
        ));
        inflation_point_calc_tracer(&InflationPointCalculationEvent::CommissionBps(
            voter_commission_bps,
        ));
    }

    if let Some((stakers_reward, voters_reward)) = redeem_stake_rewards(
        &mut stake,
        voter_commission_bps,
        latest_accumulated_lamports,
        calculation_environment,
        inflation_point_calc_tracer,
        reward_epoch_delegated_stakes,
        current_lamports,
        minimum_lamports,
    ) {
        Ok((stakers_reward, voters_reward, stake))
    } else {
        Err(StakeError::NoCreditsToRedeem.into())
    }
}

fn redeem_stake_rewards<'a>(
    stake: &mut Stake,
    voter_commission_bps: u16,
    latest_accumulated_lamports: Option<AccumulatedLamports>,
    calculation_environment: CalculationEnvironment<'a>,
    inflation_point_calc_tracer: Option<impl Fn(&InflationPointCalculationEvent)>,
    reward_epoch_delegated_stakes: &RewardEpochDelegatedStakes,
    current_lamports: u64,
    minimum_lamports: u64,
) -> Option<(u64, u64)> {
    if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
        inflation_point_calc_tracer(&InflationPointCalculationEvent::CreditsObserved(
            stake.credits_observed,
            None,
        ));
    }

    let status = stake.delegation.stake_activating_and_deactivating_v2(
        calculation_environment.rewarded_epoch,
        calculation_environment.stake_history,
        calculation_environment.new_rate_activation_epoch,
    );

    let maybe_rewards = calculate_stake_rewards(
        stake,
        voter_commission_bps,
        latest_accumulated_lamports,
        calculation_environment,
        inflation_point_calc_tracer.as_ref(),
        reward_epoch_delegated_stakes,
        status.clone(),
    )
    .map(|calculated_stake_rewards| {
        if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer {
            inflation_point_calc_tracer(&InflationPointCalculationEvent::CreditsObserved(
                stake.credits_observed,
                Some(calculated_stake_rewards.new_credits_observed),
            ));
        }
        stake.credits_observed = calculated_stake_rewards.new_credits_observed;
        (
            calculated_stake_rewards.staker_rewards,
            calculated_stake_rewards.voter_rewards,
        )
    });

    let staker_rewards = maybe_rewards.map(|x| x.0).unwrap_or(0);
    let new_delegation_with_rewards = stake.delegation.stake.saturating_add(staker_rewards);
    let needs_adjustment = delegation_may_need_adjustment(
        stake.delegation.stake,
        new_delegation_with_rewards,
        current_lamports.saturating_add(staker_rewards),
        minimum_lamports,
        status,
    );
    // If `maybe_rewards.is_some()`, need to drive forward credits, even
    // if rewards are zero
    if needs_adjustment || maybe_rewards.is_some() {
        stake.delegation.stake = new_delegation_with_rewards;
        let voter_rewards = maybe_rewards.map(|x| x.1).unwrap_or(0);
        Some((staker_rewards, voter_rewards))
    } else {
        None
    }
}

/// Returns `true` if stake delegation needs to be adjusted during distribution
/// based on Rent sysvar parameters at epoch boundary
///
/// The actual adjustment happens at distribution, to account for any lamports
/// credited to the account during partitioned epoch rewards, before the
/// distribution has occurred.
pub(crate) fn delegation_may_need_adjustment(
    current_delegation: u64,
    new_delegation_with_rewards: u64,
    lamports_with_rewards: u64,
    minimum_lamports: u64,
    status: StakeActivationStatus,
) -> bool {
    if status.effective == 0 && status.activating == 0 {
        return false;
    }

    let new_delegation = std::cmp::min(
        new_delegation_with_rewards,
        lamports_with_rewards.saturating_sub(minimum_lamports),
    );

    new_delegation != current_delegation
}

/// for a given stake and vote_state, calculate what distributions and what updates should be made
/// returns a tuple in the case of a payout of:
///   * staker_rewards to be distributed
///   * voter_rewards to be distributed
///   * new value for credits_observed in the stake
///
/// returns None if there's no payout or if any deserved payout is < 1 lamport
fn calculate_stake_rewards<'a>(
    stake: &Stake,
    voter_commission_bps: u16,
    latest_accumulated_lamports: Option<AccumulatedLamports>,
    calculation_environment: CalculationEnvironment<'a>,
    inflation_point_calc_tracer: Option<impl Fn(&InflationPointCalculationEvent)>,
    reward_epoch_delegated_stakes: &RewardEpochDelegatedStakes,
    status: StakeActivationStatus,
) -> Option<CalculatedStakeRewards> {
    let CalculationEnvironment {
        stake_history,
        new_rate_activation_epoch,
        total_rewards_for_epoch,
        rewarded_epoch,
        ..
    } = calculation_environment;

    // ensure to run to trigger (optional) inflation_point_calc_tracer
    let CalculatedStakePoints {
        ag_points,
        new_credits_observed,
        mut force_credits_update_with_skipped_reward,
    } = calculate_stake_points_and_credits(
        stake,
        latest_accumulated_lamports,
        stake_history,
        inflation_point_calc_tracer.as_ref(),
        new_rate_activation_epoch,
        reward_epoch_delegated_stakes,
    );

    // Drive credits_observed forward unconditionally when rewards are disabled
    // or when this is the stake's activation epoch
    if total_rewards_for_epoch == 0 {
        if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
            inflation_point_calc_tracer(&SkippedReason::DisabledInflation.into());
        }
        force_credits_update_with_skipped_reward = true;
    } else if stake.delegation.activation_epoch == rewarded_epoch {
        // not assert!()-ed; but points should be zero
        if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
            inflation_point_calc_tracer(&SkippedReason::JustActivated.into());
        }
        force_credits_update_with_skipped_reward = true;
    }

    let has_activating_or_effective = status.effective != 0 || status.activating != 0;
    let advance_credits_for_skipped_reward =
        has_activating_or_effective && new_credits_observed != stake.credits_observed;
    let skipped_reward = || {
        Some(CalculatedStakeRewards {
            staker_rewards: 0,
            voter_rewards: 0,
            new_credits_observed,
        })
    };

    let skip_reward = |reason: SkippedReason| {
        if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
            inflation_point_calc_tracer(&reason.into());
        }
        if advance_credits_for_skipped_reward {
            skipped_reward()
        } else {
            None
        }
    };

    if force_credits_update_with_skipped_reward {
        return skipped_reward();
    }

    if ag_points == 0 {
        return skip_reward(SkippedReason::ZeroPoints);
    }
    // In Alpenglow, `points` represents the actual reward that this `stake` earned.
    let rewards = ag_points;

    let rewards = u64::try_from(rewards).expect("Rewards should fit within u64");

    // don't bother trying to split if fractional lamports got truncated
    if rewards == 0 {
        return skip_reward(SkippedReason::ZeroReward);
    }
    let (voter_rewards, staker_rewards, _is_split) =
        commission_split_preserve_lamports(voter_commission_bps, rewards);
    if let Some(inflation_point_calc_tracer) = inflation_point_calc_tracer.as_ref() {
        inflation_point_calc_tracer(&InflationPointCalculationEvent::SplitRewards(
            rewards,
            voter_rewards,
            staker_rewards,
            total_rewards_for_epoch,
        ));
    }

    Some(CalculatedStakeRewards {
        staker_rewards,
        voter_rewards,
        new_credits_observed,
    })
}

/// returns commission split as (voter_portion, staker_portion, was_split) tuple,
/// assigning any fractional-lamport remainder to the voter so no lamports are lost.
#[cfg_attr(any(test, feature = "dev-context-only-utils"), qualifiers(pub(crate)))]
fn commission_split_preserve_lamports(commission_bps: u16, on: u64) -> (u64, u64, bool) {
    match commission_bps.min(MAX_BPS) {
        0 => (0, on, false),
        MAX_BPS => (on, 0, false),
        split => {
            let staker_bps = MAX_BPS
                .checked_sub(split)
                .expect("commission cannot be greater than MAX_BPS");
            let staker_rewards = u128::from(on)
                .checked_mul(u128::from(staker_bps))
                .expect("multiplication of a u64 and u16 should not overflow")
                / MAX_BPS_U128;
            let staker_rewards = staker_rewards as u64;
            let voter_rewards = on
                .checked_sub(staker_rewards)
                .expect("staker rewards cannot exceed total rewards");

            (voter_rewards, staker_rewards, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        self::points::null_tracer,
        super::*,
        crate::reward_epoch_delegated_stakes::RewardEpochDelegatedStakes,
        proptest::prelude::*,
        solana_clock::Epoch,
        solana_native_token::LAMPORTS_PER_SOL,
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_stake_history::StakeHistory,
        solana_stake_interface::state::{Delegation, StakeStateV2},
        solana_vote::{vote_state_view::VoteStateView, vote_state_view_mut::VoteStateViewMut},
        solana_vote_interface::state::{VoteStateV4, VoteStateVersions},
        std::sync::Arc,
    };

    pub(crate) fn last_accumulated_lamports_v4(
        vote_state: &VoteStateV4,
    ) -> Option<AccumulatedLamports> {
        vote_state
            .epoch_credits
            .last()
            .map(|&(epoch, lamports, prev_lamports)| AccumulatedLamports {
                epoch,
                lamports,
                prev_lamports,
            })
    }

    /// Returns the account data of a default `VoteStateV4`, sized like a real vote account.
    fn new_vote_state_v4() -> Arc<Vec<u8>> {
        let mut data = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(
            &VoteStateVersions::new_v4(VoteStateV4::default()),
            &mut data,
        )
        .unwrap();
        Arc::new(data)
    }

    fn new_vote_state_view(vote_account_data: Arc<Vec<u8>>) -> VoteStateView {
        VoteStateView::try_new(vote_account_data).unwrap()
    }

    fn new_stake(
        stake: u64,
        voter_pubkey: &Pubkey,
        vote_state: &VoteStateView,
        activation_epoch: Epoch,
    ) -> Stake {
        Stake {
            delegation: Delegation::new(voter_pubkey, stake, activation_epoch),
            credits_observed: vote_state
                .latest_accumulated_lamports()
                .map(|a| a.lamports)
                .unwrap_or(0),
        }
    }

    fn get_reward_epoch_delegated_stakes() -> RewardEpochDelegatedStakes {
        RewardEpochDelegatedStakes {
            epoch: 1,
            delegated_stakes: [(Pubkey::default(), 1_000)].into_iter().collect(),
        }
    }

    fn get_ag_params(reward_epoch_delegated_stakes: &RewardEpochDelegatedStakes) -> (u64, Epoch) {
        let total_stake = reward_epoch_delegated_stakes
            .delegated_stakes
            .values()
            .sum::<u64>();
        (total_stake, reward_epoch_delegated_stakes.epoch)
    }

    fn make_reward_epoch_delegated_stakes_for_test(
        vote_state: &VoteStateView,
        ag_total_stake_multiplier: u64,
    ) -> RewardEpochDelegatedStakes {
        RewardEpochDelegatedStakes {
            epoch: vote_state
                .accumulated_lamports_iter()
                .last()
                .map(|item| item.epoch)
                .unwrap_or(1),
            delegated_stakes: [(Pubkey::default(), ag_total_stake_multiplier)]
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn test_stake_state_redeem_rewards() {
        let vote_account_data = new_vote_state_v4();
        let vote_state_view = new_vote_state_view(vote_account_data);
        // assume stake.stake() is right
        // bootstrap means fully-vested stake at epoch 0
        let stake_lamports = 1;
        let mut stake = new_stake(
            stake_lamports,
            &Pubkey::default(),
            &vote_state_view,
            u64::MAX,
        );
        let stake_history = &StakeHistory::default();
        let new_rate_activation_epoch = None;

        let reward_epoch_delegated_stakes = get_reward_epoch_delegated_stakes();
        let (ag_total_stake_multiplier, first_ag_epoch) =
            get_ag_params(&reward_epoch_delegated_stakes);

        let inc_credits = |vote_account_data: &mut [u8], epoch: Epoch, credits: u64| {
            VoteStateViewMut::new_v4(vote_account_data)
                .unwrap()
                .increment_credits(epoch + first_ag_epoch, credits * ag_total_stake_multiplier)
                .unwrap();
        };
        let mut rent = Rent::default();
        let minimum_balance = rent.minimum_balance(StakeStateV2::size_of());

        // Adjust rent down, no impact
        rent.lamports_per_byte /= 2;
        let new_minimum_balance = rent.minimum_balance(StakeStateV2::size_of());

        // this one can't collect now, credits_observed == vote_state.credits()
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            None,
            redeem_stake_rewards(
                &mut stake,
                vote_state_view.inflation_rewards_commission(),
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 1_000_000_000,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                stake_lamports + minimum_balance,
                new_minimum_balance,
            )
        );

        // put 2 credits in at epoch 0
        let mut vote_account_data = Arc::unwrap_or_clone(vote_state_view.deconstruct());
        inc_credits(&mut vote_account_data, 0, 2);
        let vote_state_view = new_vote_state_view(Arc::new(vote_account_data));

        // this one should be able to collect exactly 2
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some((stake_lamports * 2, 0)),
            redeem_stake_rewards(
                &mut stake,
                vote_state_view.inflation_rewards_commission(),
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 1,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                stake_lamports + minimum_balance,
                new_minimum_balance,
            )
        );

        assert_eq!(
            stake.delegation.stake,
            stake_lamports + (stake_lamports * 2)
        );
        assert_eq!(stake.credits_observed, 2 * ag_total_stake_multiplier);
    }

    #[test]
    fn test_stake_state_calculate_rewards() {
        let vote_account_data = new_vote_state_v4();
        let vote_state_view = new_vote_state_view(vote_account_data);
        let mut inflation_rewards_commission_bps = vote_state_view.inflation_rewards_commission();
        // assume stake.stake() is right
        // bootstrap means fully-vested stake at epoch 0
        let mut stake = new_stake(1, &Pubkey::default(), &vote_state_view, u64::MAX);

        let stake_history = &StakeHistory::default();
        let new_rate_activation_epoch = None;

        let reward_epoch_delegated_stakes = get_reward_epoch_delegated_stakes();
        let (ag_total_stake_multiplier, first_ag_epoch) =
            get_ag_params(&reward_epoch_delegated_stakes);

        let inc_credits = |vote_account_data: &mut [u8], epoch: Epoch, credits: u64| {
            VoteStateViewMut::new_v4(vote_account_data)
                .unwrap()
                .increment_credits(epoch + first_ag_epoch, credits * ag_total_stake_multiplier)
                .unwrap();
        };
        // this one can't collect now, credits_observed == vote_state.credits()
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            None,
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 1_000_000_000,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // put 2 credits in at epoch 0
        let mut vote_account_data = Arc::unwrap_or_clone(vote_state_view.deconstruct());
        inc_credits(&mut vote_account_data, 0, 2);
        let vote_state_view = new_vote_state_view(Arc::new(vote_account_data));

        // this one should be able to collect exactly 2
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: stake.delegation.stake * 2,
                voter_rewards: 0,
                new_credits_observed: 2 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 2,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        stake.credits_observed = ag_total_stake_multiplier;
        // this one should be able to collect exactly 1 (already observed one)
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: stake.delegation.stake,
                voter_rewards: 0,
                new_credits_observed: 2 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 1,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // put 1 credit in epoch 1
        let mut vote_account_data = Arc::unwrap_or_clone(vote_state_view.deconstruct());
        inc_credits(&mut vote_account_data, 1, 1);
        let vote_state_view = new_vote_state_view(Arc::new(vote_account_data));

        stake.credits_observed = 2 * ag_total_stake_multiplier;
        // this one should be able to collect the one just added
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: stake.delegation.stake,
                voter_rewards: 0,
                new_credits_observed: 3 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 1,
                    total_rewards_for_epoch: 2,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // put 1 credit in epoch 2
        let mut vote_account_data = Arc::unwrap_or_clone(vote_state_view.deconstruct());
        inc_credits(&mut vote_account_data, 2, 1);
        let vote_state_view = new_vote_state_view(Arc::new(vote_account_data));
        // Alpenglow only considers the latest epoch credit entry.
        let expected_staker_rewards = stake.delegation.stake;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: expected_staker_rewards,
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 2,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        stake.credits_observed = 0;
        // Alpenglow only considers the latest epoch credit entry.
        let expected_staker_rewards = stake.delegation.stake;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: expected_staker_rewards,
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 4,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        let small_redemption_result = || {
            Some(CalculatedStakeRewards {
                staker_rewards: 0,
                voter_rewards: 1,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            })
        };

        // Same as above, but small enough that Alpenglow assigns the remainder to the voter.
        inflation_rewards_commission_bps = 100;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            small_redemption_result(),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 4,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );
        inflation_rewards_commission_bps = 9900;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            small_redemption_result(),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 4,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // now one with inflation disabled. no one gets paid, but we still need
        // to advance the stake state's credits_observed field to prevent back-
        // paying rewards when inflation is turned on.
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: 0,
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 0,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // credits_observed remains at previous level when vote_state credits are
        // not advancing and inflation is disabled
        stake.credits_observed = 4 * ag_total_stake_multiplier;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: 0,
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 0,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            CalculatedStakePoints {
                ag_points: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
                force_credits_update_with_skipped_reward: false,
            },
            calculate_stake_points_and_credits(
                &stake,
                vote_state_view.latest_accumulated_lamports(),
                &StakeHistory::default(),
                null_tracer(),
                None,
                &reward_epoch_delegated_stakes,
            )
        );

        // credits_observed is auto-rewound when vote_state credits are assumed to have been
        // recreated
        stake.credits_observed = 1000 * ag_total_stake_multiplier;
        // this is new behavior 1; return the post-recreation rewound credits from the vote account
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            CalculatedStakePoints {
                ag_points: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
                force_credits_update_with_skipped_reward: true,
            },
            calculate_stake_points_and_credits(
                &stake,
                vote_state_view.latest_accumulated_lamports(),
                &StakeHistory::default(),
                null_tracer(),
                None,
                &reward_epoch_delegated_stakes,
            )
        );
        // this is new behavior 2; don't hint when credits both from stake and vote are identical
        stake.credits_observed = 4 * ag_total_stake_multiplier;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            CalculatedStakePoints {
                ag_points: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
                force_credits_update_with_skipped_reward: false,
            },
            calculate_stake_points_and_credits(
                &stake,
                vote_state_view.latest_accumulated_lamports(),
                &StakeHistory::default(),
                null_tracer(),
                None,
                &reward_epoch_delegated_stakes,
            )
        );

        // get rewards and credits observed when not the activation epoch
        inflation_rewards_commission_bps = 0;
        stake.credits_observed = 3 * ag_total_stake_multiplier;
        stake.delegation.activation_epoch = 1;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: stake.delegation.stake, // epoch 2
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 1,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        // credits_observed is moved forward for the stake's activation epoch,
        // and no rewards are perceived
        stake.delegation.activation_epoch = 2;
        stake.credits_observed = 3 * ag_total_stake_multiplier;
        let reward_epoch_delegated_stakes = make_reward_epoch_delegated_stakes_for_test(
            &vote_state_view,
            ag_total_stake_multiplier,
        );
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: 0,
                voter_rewards: 0,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                inflation_rewards_commission_bps,
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 2,
                    total_rewards_for_epoch: 1,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective_and_activating(0, stake.delegation.stake),
            )
        );
    }

    #[test]
    fn test_stake_state_calculate_points_with_typical_values() {
        let vote_state_view = new_vote_state_view(new_vote_state_v4());

        // bootstrap means fully-vested stake at epoch 0 with
        //  10_000_000 SOL is a big but not unreasaonable stake
        let stake = new_stake(
            10_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::default(),
            &vote_state_view,
            u64::MAX,
        );
        let stake_history = &StakeHistory::default();
        let new_rate_activation_epoch = None;
        let reward_epoch_delegated_stakes = get_reward_epoch_delegated_stakes();
        // this one can't collect now, credits_observed == vote_state.credits()
        assert_eq!(
            None,
            calculate_stake_rewards(
                &stake,
                vote_state_view.inflation_rewards_commission(),
                vote_state_view.latest_accumulated_lamports(),
                CalculationEnvironment {
                    rewarded_epoch: 0,
                    total_rewards_for_epoch: 1_000_000_000,
                    stake_history,
                    new_rate_activation_epoch,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );
    }

    #[test]
    fn test_dust_split_advances_credits() {
        let reward_epoch_delegated_stakes = get_reward_epoch_delegated_stakes();
        let (ag_total_stake_multiplier, _) = get_ag_params(&reward_epoch_delegated_stakes);
        let mut vote_state = VoteStateV4 {
            inflation_rewards_commission_bps: 100,
            epoch_credits: vec![(0, 4 * ag_total_stake_multiplier, 0)],
            ..VoteStateV4::default()
        };
        let stake = Stake {
            delegation: Delegation::new(&Pubkey::default(), 1, u64::MAX),
            credits_observed: 0,
        };
        let total_rewards_for_epoch = 4;
        let stake_history = StakeHistory::default();
        let calculation_environment = || CalculationEnvironment {
            rewarded_epoch: 0,
            total_rewards_for_epoch,
            stake_history: &stake_history,
            new_rate_activation_epoch: None,
        };
        let reward_epoch_delegated_stakes = RewardEpochDelegatedStakes {
            epoch: 0,
            delegated_stakes: [(Pubkey::default(), ag_total_stake_multiplier)]
                .into_iter()
                .collect(),
        };

        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: 3,
                voter_rewards: 1,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                vote_state.inflation_rewards_commission_bps,
                last_accumulated_lamports_v4(&vote_state),
                calculation_environment(),
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );

        vote_state.inflation_rewards_commission_bps = 9_900;
        assert_eq!(
            Some(CalculatedStakeRewards {
                staker_rewards: 0,
                voter_rewards: 4,
                new_credits_observed: 4 * ag_total_stake_multiplier,
            }),
            calculate_stake_rewards(
                &stake,
                vote_state.inflation_rewards_commission_bps,
                last_accumulated_lamports_v4(&vote_state),
                calculation_environment(),
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::with_effective(stake.delegation.stake),
            )
        );
    }

    #[test]
    fn test_alpenglow_excludes_inactive_stake() {
        let reward_epoch_delegated_stakes = get_reward_epoch_delegated_stakes();
        let (_, first_ag_epoch) = get_ag_params(&reward_epoch_delegated_stakes);
        let vote_state = VoteStateV4 {
            epoch_credits: vec![(first_ag_epoch, 4, 0)],
            ..VoteStateV4::default()
        };
        let stake = Stake {
            delegation: Delegation {
                voter_pubkey: Pubkey::default(),
                stake: 1,
                activation_epoch: 0,
                deactivation_epoch: 0,
                ..Delegation::default()
            },
            credits_observed: 0,
        };
        let total_rewards_for_epoch = 1_000_000_000;
        let stake_history = StakeHistory::default();

        // inactive stake does not have credits_observed advanced
        assert_eq!(
            None,
            calculate_stake_rewards(
                &stake,
                vote_state.inflation_rewards_commission_bps,
                last_accumulated_lamports_v4(&vote_state),
                CalculationEnvironment {
                    rewarded_epoch: first_ag_epoch,
                    total_rewards_for_epoch,
                    stake_history: &stake_history,
                    new_rate_activation_epoch: None,
                },
                null_tracer(),
                &reward_epoch_delegated_stakes,
                StakeActivationStatus::default(),
            )
        );
    }

    #[test]
    fn test_commission_split_preserve_lamports_bps() {
        // 0% commission
        assert_eq!(commission_split_preserve_lamports(0, 1), (0, 1, false));
        assert_eq!(commission_split_preserve_lamports(0, 10), (0, 10, false));
        assert_eq!(commission_split_preserve_lamports(0, 100), (0, 100, false));
        assert_eq!(
            commission_split_preserve_lamports(0, u64::MAX),
            (0, u64::MAX, false)
        );

        // 100% commission (10,000 bps)
        assert_eq!(commission_split_preserve_lamports(10_000, 1), (1, 0, false));
        assert_eq!(
            commission_split_preserve_lamports(10_000, 10),
            (10, 0, false)
        );
        assert_eq!(
            commission_split_preserve_lamports(10_000, 100),
            (100, 0, false)
        );
        assert_eq!(
            commission_split_preserve_lamports(10_000, u64::MAX),
            (u64::MAX, 0, false)
        );

        // Values > 10,000 bps are capped at 100%
        assert_eq!(
            commission_split_preserve_lamports(u16::MAX, 1),
            (1, 0, false)
        );
        assert_eq!(
            commission_split_preserve_lamports(u16::MAX, u64::MAX),
            (u64::MAX, 0, false)
        );

        // Remainder lamports go to the voter.
        assert_eq!(commission_split_preserve_lamports(9_900, 1), (1, 0, true));
        assert_eq!(commission_split_preserve_lamports(9_900, 10), (10, 0, true));
        assert_eq!(
            commission_split_preserve_lamports(9_900, 100),
            (99, 1, true)
        );
        assert_eq!(
            commission_split_preserve_lamports(9_900, 1_000),
            (990, 10, true)
        );

        assert_eq!(commission_split_preserve_lamports(100, 1), (1, 0, true));
        assert_eq!(commission_split_preserve_lamports(100, 10), (1, 9, true));
        assert_eq!(commission_split_preserve_lamports(100, 100), (1, 99, true));
        assert_eq!(
            commission_split_preserve_lamports(100, 1_000),
            (10, 990, true)
        );

        assert_eq!(commission_split_preserve_lamports(5_000, 1), (1, 0, true));
        assert_eq!(commission_split_preserve_lamports(5_000, 10), (5, 5, true));
        assert_eq!(
            commission_split_preserve_lamports(5_000, 100),
            (50, 50, true)
        );

        assert_eq!(commission_split_preserve_lamports(1_234, 1), (1, 0, true));
        assert_eq!(commission_split_preserve_lamports(1_234, 10), (2, 8, true));
        assert_eq!(
            commission_split_preserve_lamports(1_234, 1_000),
            (124, 876, true)
        );
        assert_eq!(
            commission_split_preserve_lamports(1_234, 10_000),
            (1_234, 8_766, true)
        );

        assert_eq!(commission_split_preserve_lamports(3_333, 1), (1, 0, true));
        assert_eq!(commission_split_preserve_lamports(3_333, 10), (4, 6, true));
        assert_eq!(
            commission_split_preserve_lamports(3_333, 1_000),
            (334, 666, true)
        );
        assert_eq!(
            commission_split_preserve_lamports(3_333, 10_000),
            (3_333, 6_667, true)
        );
    }

    proptest! {
        #[test]
        fn test_commission_split_properties(
            commission_bps in 0..=u16::MAX,
            rewards in 0..=u64::MAX,
        ) {
            let (voter, staker, was_split) =
                commission_split_preserve_lamports(commission_bps, rewards);

            // Invariant 1: The full reward amount is assigned.
            prop_assert_eq!(voter + staker, rewards);

            // Invariant 2: was_split is false only at the 0% and 100% boundaries.
            let effective_bps = commission_bps.min(10_000);
            if effective_bps == 0 || effective_bps == 10_000 {
                prop_assert!(!was_split);
            } else {
                prop_assert!(was_split);
            }

            // Invariant 3: Boundary - 0% commission gives everything to staker.
            if effective_bps == 0 {
                prop_assert_eq!(voter, 0);
                prop_assert_eq!(staker, rewards);
            }

            // Invariant 4: Boundary - 100% commission gives everything to voter.
            if effective_bps == 10_000 {
                prop_assert_eq!(voter, rewards);
                prop_assert_eq!(staker, 0);
            }

            // Invariant 5: Clamping - values above 10,000 bps behave as 10,000.
            if commission_bps > 10_000 {
                let (clamped_voter, clamped_staker, clamped_ws) =
                    commission_split_preserve_lamports(10_000, rewards);
                prop_assert_eq!(voter, clamped_voter);
                prop_assert_eq!(staker, clamped_staker);
                prop_assert_eq!(was_split, clamped_ws);
            }

            // Invariant 6: Higher commission does not decrease the voter amount.
            if commission_bps > 0 {
                let lower_bps = commission_bps - 1;
                let (lower_voter, _, _) = commission_split_preserve_lamports(lower_bps, rewards);
                prop_assert!(voter >= lower_voter);
            }

            // Invariant 7: The staker side is floored, and the voter gets the remainder.
            let staker_bps = 10_000 - effective_bps;
            let expected_staker =
                (u128::from(rewards) * u128::from(staker_bps) / 10_000) as u64;
            let expected_voter = rewards - expected_staker;
            prop_assert_eq!(voter, expected_voter);
            prop_assert_eq!(staker, expected_staker);
        }
    }
}
