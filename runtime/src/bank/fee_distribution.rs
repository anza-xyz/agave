use {
    super::Bank,
    crate::{
        bank::CollectorFeeDetails,
        inflation_rewards::{MAX_BPS, MAX_BPS_U128},
        reward_info::RewardInfo,
    },
    agave_reserved_account_keys::ReservedAccountKeys,
    log::debug,
    solana_account::{AccountSharedData, ReadableAccount, WritableAccount},
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_reward_info::RewardType,
    solana_runtime_transaction::{
        transaction_meta::TransactionConfiguration, transaction_with_meta::TransactionWithMeta,
    },
    solana_sdk_ids::incinerator,
    solana_system_interface::program as system_program,
    solana_vote::vote_state_view_mut::VoteStateViewMut,
    std::{result::Result, sync::atomic::Ordering::Relaxed},
    thiserror::Error,
};

#[derive(Error, Debug, PartialEq)]
pub(super) enum DepositFeeError {
    #[error("fee account became rent paying")]
    InvalidRentPayingAccount,
    #[error("lamport overflow")]
    LamportOverflow,
    #[error("invalid fee account owner")]
    InvalidAccountOwner,
    #[error("collector is a reserved account")]
    ReservedCollector,
    #[error("invalid vote account")]
    InvalidVoteAccount,
}

/// Helper enum used to distinguish external collector types allowed by
/// SIMD-0232.
///
/// The term "external" is used to exclude the vote account itself, which is a
/// valid collector.
pub(super) enum ExternalCollectorType {
    /// A rent-exempt, non-incinerator, non-reserved account owned by the system
    /// program
    SystemAccount,
    /// Specifically, the incinerator account, denoted by `incinerator::id()`
    Incinerator,
}

#[derive(Default)]
pub struct FeeDistribution {
    deposit: u64,
    burn: u64,
}

impl FeeDistribution {
    pub fn get_deposit(&self) -> u64 {
        self.deposit
    }
}

pub(crate) fn default_system_account() -> AccountSharedData {
    AccountSharedData::empty(0, &system_program::id())
}

fn report_deposit_error(slot: u64, destination: &Pubkey, deposit: u64, err: DepositFeeError) {
    debug!("Burned {deposit} lamport tx fee instead of sending to {destination} due to {err}");
    datapoint_warn!(
        "bank-burned_fee",
        ("slot", slot, i64),
        ("num_lamports", deposit, i64),
        ("error", err.to_string(), String),
    );
}

impl Bank {
    // Distribute collected transaction fees for this slot to the block revenue collector
    // id for the current leader.
    //
    // Each validator is incentivized to process more transactions to earn more transaction fees.
    // Transaction fees are rewarded for the computing resource utilization cost, directly
    // proportional to their actual processing power.
    //
    // The leader is rotated according to stake-weighted leader schedule. So the opportunity of
    // earning transaction fees are fairly distributed by stake. And missing the opportunity
    // (not producing a block as a leader) earns nothing. So, being online is incentivized as a
    // form of transaction fees as well.
    pub(super) fn distribute_transaction_fee_details(&self) {
        let fee_details = self.collector_fee_details.read().unwrap();

        let FeeDistribution { deposit, burn } =
            self.calculate_reward_and_burn_fee_details(&fee_details);

        let total_burn = self.deposit_or_burn_fee(deposit).saturating_add(burn);
        self.capitalization.fetch_sub(total_burn, Relaxed);
    }

    pub fn calculate_reward_for_transaction(
        &self,
        transaction: &impl TransactionWithMeta,
        transaction_configuration: &TransactionConfiguration,
    ) -> u64 {
        let fee_details = solana_fee::calculate_fee_details(
            transaction,
            self.fee_structure().lamports_per_signature,
            transaction_configuration.priority_fee_lamports,
            self.fee_features(),
        );
        let FeeDistribution {
            deposit: reward,
            burn: _,
        } = self.calculate_reward_and_burn_fee_details(&CollectorFeeDetails::from(fee_details));
        reward
    }

    pub fn calculate_reward_and_burn_fee_details(
        &self,
        fee_details: &CollectorFeeDetails,
    ) -> FeeDistribution {
        let burn = fee_details.transaction_fee * self.burn_percent() / 100;
        let deposit = fee_details
            .priority_fee
            .saturating_add(fee_details.transaction_fee.saturating_sub(burn));
        FeeDistribution { deposit, burn }
    }

    const fn burn_percent(&self) -> u64 {
        // NOTE: burn percent is statically 50%, in case it needs to change in the future,
        // burn_percent can be bank property that being passed down from bank to bank, without
        // needing fee-rate-governor
        static_assertions::const_assert!(solana_fee_calculator::DEFAULT_BURN_PERCENT <= 100);

        solana_fee_calculator::DEFAULT_BURN_PERCENT as u64
    }

    /// Attempts to deposit the given `deposit` amount into the fee collector
    /// and vote accounts.
    ///
    /// With SIMD-0123, the `deposit` amount is split between the collector and
    /// delegators based on the block revenue commission set in the vote account.
    ///
    /// Returns lamports that must be burned if either deposit failed. 0
    /// indicates that both deposits succeeded.
    fn deposit_or_burn_fee(&self, deposit: u64) -> u64 {
        if deposit == 0 {
            return 0;
        }

        // Per SIMD-0232: the commission collector address should be fetched
        // from the state of the vote account at the beginning of the previous
        // epoch. This is the vote account state used to build the leader
        // schedule for the current epoch, which *DOES NOT* correspond to
        // `Bank::current_epoch_stakes()`.
        let feature_snapshot = self.feature_set.snapshot();
        let (collector_id, commission_bps) = {
            // Use cached version of vote account for commission. This account
            // must exist in the cache because it was part of the VAT when
            // the epoch stakes entry was created, so `expect()` is safe.
            let commission_vote_account = self
                .epoch_stakes
                .get(&self.epoch)
                .and_then(|stakes| {
                    stakes
                        .stakes()
                        .vote_accounts()
                        .get(&self.leader.vote_address)
                })
                .expect("The vote account for the leader must exist");

            // For pre-v4 vote states, defaults to the max of 10_000 bps
            let commission_bps = commission_vote_account
                .vote_state_view()
                .block_revenue_commission();

            let collector_id = {
                let stakes = self.stakes_cache.stakes();
                let vote_account = if feature_snapshot.block_rewards_live_commission_collector {
                    // This version of the vote account may be closed before its
                    // leader slots, so we can't `expect()`.
                    let Some(vote_account) = stakes.vote_accounts().get(&self.leader.vote_address)
                    else {
                        report_deposit_error(
                            self.slot(),
                            &self.leader.vote_address,
                            deposit,
                            DepositFeeError::InvalidVoteAccount,
                        );
                        return deposit;
                    };
                    vote_account
                } else {
                    commission_vote_account
                };
                // Protection in case the leader is on a vote state without a
                // collector id, which can happen if a dormant pre-v4 vote state
                // accrues stake.
                vote_account
                    .vote_state_view()
                    .block_revenue_collector()
                    .cloned()
                    .unwrap_or(self.leader.id)
            };
            (collector_id, commission_bps)
        };

        let (validator_fee, delegator_fee) = if feature_snapshot.block_revenue_sharing {
            let clamped_commission_bps = u128::from(commission_bps.min(MAX_BPS));
            let validator_fee = u128::from(deposit)
                .checked_mul(clamped_commission_bps)
                .expect("u64 * u16 fits in a u128")
                / MAX_BPS_U128;
            let validator_fee = u64::try_from(validator_fee)
                .expect("validator fee is a portion of total fee, which fits in a u64");
            (
                validator_fee,
                deposit
                    .checked_sub(validator_fee)
                    .expect("validator fee is a portion of the total fee"),
            )
        } else {
            (deposit, 0)
        };

        let validator_fee_to_burn =
            self.try_deposit_and_report(&collector_id, validator_fee, || {
                self.deposit_fees(&collector_id, validator_fee)
            });

        let delegator_fee_to_burn =
            self.try_deposit_and_report(&self.leader.vote_address, delegator_fee, || {
                self.deposit_delegator_fees(&self.leader.vote_address, delegator_fee)
            });

        validator_fee_to_burn + delegator_fee_to_burn
    }

    fn try_deposit_and_report(
        &self,
        destination: &Pubkey,
        amount: u64,
        deposit_and_return_post_balance_fn: impl FnOnce() -> Result<u64, DepositFeeError>,
    ) -> u64 {
        if amount == 0 {
            return 0;
        }
        match deposit_and_return_post_balance_fn() {
            Ok(post_balance) => {
                self.report_reward(destination, amount, post_balance);
                0
            }
            Err(err) => {
                report_deposit_error(self.slot(), destination, amount, err);
                amount
            }
        }
    }

    fn report_reward(&self, destination: &Pubkey, lamports: u64, post_balance: u64) {
        self.rewards.write().unwrap().push((
            *destination,
            RewardInfo {
                reward_type: RewardType::Fee,
                lamports: lamports as i64,
                post_balance,
                commission_bps: None,
            },
        ));
    }

    // Deposits fees into a specified account and if successful, returns the new balance of that account
    fn deposit_fees(&self, collector_id: &Pubkey, fees: u64) -> Result<u64, DepositFeeError> {
        let mut account = self
            .get_account_do_not_populate_read_cache(collector_id)
            .unwrap_or_else(default_system_account);

        let pre_lamports = account.lamports();
        account
            .checked_add_lamports(fees)
            .map_err(|_| DepositFeeError::LamportOverflow)?;
        if collector_id != &self.leader.vote_address {
            Bank::collector_type_checked(
                collector_id,
                pre_lamports,
                &account,
                &self.reserved_account_keys,
                &self.rent_collector().rent,
            )?;
        }

        self.store_account(collector_id, &account);
        Ok(account.lamports())
    }

    // Deposits delegator fees into the specified vote account and increments
    // pending delegator rewards. If successful, returns the new balance of that
    // account
    fn deposit_delegator_fees(
        &self,
        vote_address: &Pubkey,
        fees: u64,
    ) -> Result<u64, DepositFeeError> {
        let mut account = self
            .get_account_do_not_populate_read_cache(vote_address)
            .ok_or(DepositFeeError::InvalidVoteAccount)?;

        if *account.owner() != solana_sdk_ids::vote::id() {
            return Err(DepositFeeError::InvalidVoteAccount);
        }

        let account_data = account.data_as_mut_slice();
        let mut vote_state = VoteStateViewMut::new_v4(account_data)
            .map_err(|_| DepositFeeError::InvalidVoteAccount)?;

        vote_state
            .increment_pending_delegator_rewards_checked(fees)
            .ok_or(DepositFeeError::LamportOverflow)?;

        account
            .checked_add_lamports(fees)
            .map_err(|_| DepositFeeError::LamportOverflow)?;

        self.store_account(vote_address, &account);
        Ok(account.lamports())
    }

    /// Checks if a collector account adheres to the rules outlined in SIMD-0232:
    /// * system program owned account
    /// * rent-exempt after depositing inflation rewards commission
    /// * not a reserved account
    ///
    /// Returns the kind of collector
    pub(super) fn collector_type_checked(
        collector_id: &Pubkey,
        pre_lamports: u64,
        account: &AccountSharedData,
        reserved_account_keys: &ReservedAccountKeys,
        rent: &Rent,
    ) -> Result<ExternalCollectorType, DepositFeeError> {
        if !system_program::check_id(account.owner()) {
            return Err(DepositFeeError::InvalidAccountOwner);
        }

        if reserved_account_keys.is_reserved(collector_id) {
            return Err(DepositFeeError::ReservedCollector);
        }

        // Don't perform rent check on the incinerator, so that the deposit
        // always works. The incinerator is run at the end of a block
        if *collector_id == incinerator::id() {
            Ok(ExternalCollectorType::Incinerator)
        } else {
            if !rent.is_exempt(account.lamports(), account.data().len()) && pre_lamports == 0 {
                Err(DepositFeeError::InvalidRentPayingAccount)
            } else {
                Ok(ExternalCollectorType::SystemAccount)
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use {
        super::*,
        crate::genesis_utils::{create_genesis_config, create_genesis_config_with_leader},
        agave_feature_set::FeatureSet,
        proptest::prelude::*,
        solana_account::state_traits::StateMutWincode,
        solana_pubkey as pubkey,
        solana_rent::Rent,
        solana_signer::Signer,
        solana_vote_interface::state::{VoteStateV3, VoteStateV4, VoteStateVersions},
        std::sync::{Arc, RwLock},
        test_case::test_case,
    };

    #[test]
    fn test_deposit_or_burn_zero_fee() {
        let genesis = create_genesis_config(0);
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        assert_eq!(bank.deposit_or_burn_fee(0), 0);
    }

    #[test]
    fn test_deposit_or_burn_fee() {
        #[derive(PartialEq)]
        enum Scenario {
            Normal,
            InvalidOwner,
            RentPayingAccount,
            NonDefault,
            VoteAccount,
            Incinerator,
            DeletedVoteAccount,
        }

        struct TestCase {
            scenario: Scenario,
        }

        impl TestCase {
            fn new(scenario: Scenario) -> Self {
                Self { scenario }
            }
        }

        for test_case in [
            TestCase::new(Scenario::Normal),
            TestCase::new(Scenario::InvalidOwner),
            TestCase::new(Scenario::RentPayingAccount),
            TestCase::new(Scenario::NonDefault),
            TestCase::new(Scenario::VoteAccount),
            TestCase::new(Scenario::Incinerator),
            TestCase::new(Scenario::DeletedVoteAccount),
        ] {
            let initial_balance = 1000;
            let mut genesis =
                create_genesis_config_with_leader(0, &pubkey::new_rand(), initial_balance);
            let rent = Rent::default();
            let min_rent_exempt_balance = rent.minimum_balance(0);
            genesis.genesis_config.rent = rent; // Ensure rent is non-zero, as genesis_utils sets Rent::free by default

            // update collector id at genesis for some cases
            let mut maybe_collector_id = None;
            for (address, account) in genesis.genesis_config.accounts.iter_mut() {
                if account.owner == solana_sdk_ids::vote::id() {
                    let mut vote_state =
                        VoteStateV4::deserialize(account.data(), &Pubkey::default()).unwrap();
                    let collector_id = match test_case.scenario {
                        Scenario::Normal => vote_state.block_revenue_collector,
                        Scenario::InvalidOwner
                        | Scenario::RentPayingAccount
                        | Scenario::NonDefault => Pubkey::new_unique(),
                        Scenario::Incinerator => incinerator::id(),
                        Scenario::VoteAccount | Scenario::DeletedVoteAccount => *address,
                    };
                    vote_state.block_revenue_collector = collector_id;
                    maybe_collector_id = Some(collector_id);
                    let versioned = VoteStateVersions::V4(Box::new(vote_state));
                    account.set_state(&versioned).unwrap();
                }
            }

            let mut bank = Bank::new_for_tests(&genesis.genesis_config);
            bank.feature_set = Arc::new(FeatureSet::all_enabled());

            let collector_id = maybe_collector_id.unwrap_or(*bank.leader_id());

            let deposit = 100;
            let mut burn = 100;

            match test_case.scenario {
                Scenario::RentPayingAccount => {
                    // ensure that the account is rent-paying
                    let account =
                        AccountSharedData::new_with_data(1, vec![0; 1_000], &Pubkey::new_unique());
                    bank.store_account(&collector_id, &account);
                }
                Scenario::InvalidOwner => {
                    // ensure that account owner is invalid and fee distribution will fail
                    let account =
                        AccountSharedData::empty(min_rent_exempt_balance, &Pubkey::new_unique());
                    bank.store_account(&collector_id, &account);
                }
                Scenario::VoteAccount => {
                    // nothing to do, collector id already set, and vote account
                    // already exists
                }
                Scenario::Incinerator => {
                    // nothing to do, incinerator already exists
                }
                Scenario::NonDefault | Scenario::Normal => {
                    let account =
                        AccountSharedData::empty(min_rent_exempt_balance, &system_program::id());
                    bank.store_account(&collector_id, &account);
                }
                Scenario::DeletedVoteAccount => {
                    bank.store_account(
                        &collector_id,
                        &AccountSharedData::new_with_data(0, vec![], &solana_sdk_ids::vote::id()),
                    );
                }
            }

            let initial_burn = burn;
            let initial_collector_balance = bank.get_balance(&collector_id);
            burn += bank.deposit_or_burn_fee(deposit);
            let new_collector_balance = bank.get_balance(&collector_id);

            match test_case.scenario {
                Scenario::InvalidOwner
                | Scenario::RentPayingAccount
                | Scenario::DeletedVoteAccount => {
                    assert_eq!(initial_collector_balance, new_collector_balance);
                    assert_eq!(initial_burn + deposit, burn);
                    let locked_rewards = bank.rewards.read().unwrap();
                    assert!(
                        locked_rewards.is_empty(),
                        "There should be no rewards distributed"
                    );
                }
                Scenario::NonDefault
                | Scenario::Normal
                | Scenario::VoteAccount
                | Scenario::Incinerator => {
                    assert_eq!(initial_collector_balance + deposit, new_collector_balance);

                    assert_eq!(initial_burn, burn);

                    let locked_rewards = bank.rewards.read().unwrap();
                    assert_eq!(
                        locked_rewards.len(),
                        1,
                        "There should be one reward distributed"
                    );

                    let reward_info = &locked_rewards[0];
                    assert_eq!(
                        reward_info.1.lamports, deposit as i64,
                        "The reward amount should match the expected deposit"
                    );
                    assert_eq!(
                        reward_info.1.reward_type,
                        RewardType::Fee,
                        "The reward type should be Fee"
                    );
                }
            }
        }
    }

    proptest! {
        #[test]
        fn test_deposit_or_burn_fee_with_delegator_rewards(
            commission in 0..=u16::MAX,
            total_fee in 0..=u64::MAX,
        ) {
            let initial_balance = 1000;
            let mut genesis =
                create_genesis_config_with_leader(0, &Pubkey::new_unique(), initial_balance);
            let rent = Rent::default();
            let min_rent_exempt_balance = rent.minimum_balance(0);
            genesis.genesis_config.rent = rent; // Ensure rent is non-zero

            let collector_id = Pubkey::new_unique();
            let mut pre_vote_account_lamports = 0;
            let mut vote_address = Pubkey::default();

            for (address, account) in genesis.genesis_config.accounts.iter_mut() {
                if account.owner == solana_sdk_ids::vote::id() {
                    let mut vote_state =
                        VoteStateV4::deserialize(account.data(), &Pubkey::default()).unwrap();
                    vote_state.block_revenue_collector = collector_id;
                    vote_state.block_revenue_commission_bps = commission;
                    let versioned = VoteStateVersions::V4(Box::new(vote_state));
                    account.set_state(&versioned).unwrap();
                    pre_vote_account_lamports = account.lamports();
                    vote_address = *address;
                    break;
                }
            };

            let mut bank = Bank::new_for_tests(&genesis.genesis_config);
            bank.feature_set = Arc::new(FeatureSet::all_enabled());

            let pre_collector_account = AccountSharedData::empty(min_rent_exempt_balance, &system_program::id());
            bank.store_account(&collector_id, &pre_collector_account);

            let burn = bank.deposit_or_burn_fee(total_fee);
            let new_collector_balance = bank.get_balance(&collector_id);
            let new_vote_account = bank.get_account(&vote_address).unwrap();
            let new_vote_state =
                VoteStateV4::deserialize(new_vote_account.data(), &Pubkey::default()).unwrap();
            let expected_validator_fee = u64::try_from((total_fee as u128).checked_mul(commission.min(10_000) as u128).unwrap() / 10_000u128).unwrap();
            let expected_delegator_fee = total_fee - expected_validator_fee;

            prop_assert_eq!(new_collector_balance - pre_collector_account.lamports() + new_vote_account.lamports() - pre_vote_account_lamports + burn, total_fee);

            if burn == total_fee {
                // neither deposit worked
                prop_assert_eq!(new_collector_balance, pre_collector_account.lamports());
                prop_assert_eq!(new_vote_account.lamports(), pre_vote_account_lamports);
                prop_assert_eq!(new_vote_state.pending_delegator_rewards, 0);
            } else if burn == 0 {
                // both deposits worked
                prop_assert_eq!(new_vote_state.pending_delegator_rewards, expected_delegator_fee);
                prop_assert_eq!(new_vote_account.lamports(), pre_vote_account_lamports + expected_delegator_fee);
                prop_assert_eq!(new_collector_balance, pre_collector_account.lamports() + expected_validator_fee);
            } else if burn == expected_validator_fee {
                // validator fee deposit failed
                prop_assert_eq!(new_collector_balance, pre_collector_account.lamports());
                prop_assert_eq!(new_vote_account.lamports(), pre_vote_account_lamports +expected_delegator_fee);
                prop_assert_eq!(new_vote_state.pending_delegator_rewards, expected_delegator_fee);
            } else if burn == expected_delegator_fee {
                // delegator fee deposit failed
                prop_assert_eq!(new_collector_balance, pre_collector_account.lamports() + expected_validator_fee);
                prop_assert_eq!(new_vote_account.lamports(), pre_vote_account_lamports);
                prop_assert_eq!(new_vote_state.pending_delegator_rewards, 0);
            } else {
                panic!("No other value should be possible for the burn");
            }
        }
    }

    #[test]
    fn test_deposit_fees() {
        let initial_balance = 1_000_000_000;
        let genesis = create_genesis_config(initial_balance);
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let pubkey = genesis.mint_keypair.pubkey();
        let deposit_amount = 500;

        assert_eq!(
            bank.deposit_fees(&pubkey, deposit_amount),
            Ok(initial_balance + deposit_amount),
            "New balance should be the sum of the initial balance and deposit amount"
        );
    }

    #[test]
    fn test_deposit_fees_with_overflow() {
        let initial_balance = u64::MAX;
        let genesis = create_genesis_config(initial_balance);
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let pubkey = genesis.mint_keypair.pubkey();
        let deposit_amount = 500;

        assert_eq!(
            bank.deposit_fees(&pubkey, deposit_amount),
            Err(DepositFeeError::LamportOverflow),
            "Expected an error due to lamport overflow"
        );
    }

    #[test]
    fn test_deposit_fees_to_vote_account() {
        let initial_balance = 1000;
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), initial_balance);
        let mut bank = Bank::new_for_tests(&genesis.genesis_config);
        bank.feature_set = Arc::new(FeatureSet::all_enabled());

        let pubkey = genesis.voting_keypair.pubkey();
        let deposit_amount = 500;
        let pre_lamports = bank.get_balance(&pubkey);
        assert_eq!(
            pre_lamports.saturating_add(deposit_amount),
            bank.deposit_fees(&pubkey, deposit_amount).unwrap()
        );
    }

    #[test]
    fn test_deposit_fees_reserved_account() {
        let initial_balance = 1000;
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), initial_balance);
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let deposit_amount = 500;

        for id in bank.get_reserved_account_keys() {
            assert!(matches!(
                bank.deposit_fees(id, deposit_amount),
                Err(DepositFeeError::ReservedCollector) | Err(DepositFeeError::InvalidAccountOwner),
            ));
        }
    }

    #[test]
    fn test_deposit_fees_to_nonexistent_account_rent_exempt() {
        let mut genesis = create_genesis_config(0);
        let rent = Rent::default();
        genesis.genesis_config.rent = rent.clone();
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let nonexistent_pubkey = Pubkey::new_unique();

        // Fee is sufficient to make the new account rent-exempt
        let deposit_amount = rent.minimum_balance(0);

        assert!(
            bank.get_account(&nonexistent_pubkey).is_none(),
            "Account should not exist before deposit"
        );

        assert_eq!(
            bank.deposit_fees(&nonexistent_pubkey, deposit_amount),
            Ok(deposit_amount),
            "Deposit should succeed when fee is sufficient for rent-exemption"
        );

        let account = bank.get_account(&nonexistent_pubkey).unwrap();
        assert_eq!(account.lamports(), deposit_amount);
        assert_eq!(account.owner(), &system_program::id());
    }

    #[test]
    fn test_deposit_fees_to_nonexistent_account_not_rent_exempt() {
        let mut genesis = create_genesis_config(0);
        let rent = Rent::default();
        genesis.genesis_config.rent = rent.clone();
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let nonexistent_pubkey = Pubkey::new_unique();

        // Fee is insufficient to make the new account rent-exempt
        let deposit_amount = rent.minimum_balance(0) - 1;

        assert!(
            bank.get_account(&nonexistent_pubkey).is_none(),
            "Account should not exist before deposit"
        );

        assert_eq!(
            bank.deposit_fees(&nonexistent_pubkey, deposit_amount),
            Err(DepositFeeError::InvalidRentPayingAccount),
            "Deposit should fail when fee is insufficient for rent-exemption"
        );

        assert!(
            bank.get_account(&nonexistent_pubkey).is_none(),
            "Account should still not exist after failed deposit"
        );
    }

    #[test]
    fn test_deposit_or_burn_fee_respects_relaxed_post_exec_min_balance_check() {
        enum CollectorState {
            InitializedToSubRentExemptMinimum,
            UninitializedToSubRentExemptMinimum,
            UninitializedToRentExempt,
        }

        for collector_state in [
            CollectorState::InitializedToSubRentExemptMinimum,
            CollectorState::UninitializedToSubRentExemptMinimum,
            CollectorState::UninitializedToRentExempt,
        ] {
            let mut genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), 1000);
            let rent = Rent::default();
            genesis.genesis_config.rent = rent.clone();

            let initialized_data_len = 64;
            let rent_exempt_minimum = rent.minimum_balance(initialized_data_len);
            assert!(rent_exempt_minimum > 1);

            let (pre_balance, deposit, should_succeed) = match collector_state {
                CollectorState::InitializedToSubRentExemptMinimum => {
                    (rent_exempt_minimum - 2, 1, true)
                }
                CollectorState::UninitializedToSubRentExemptMinimum => (0, 1, false),
                CollectorState::UninitializedToRentExempt => (0, rent_exempt_minimum, true),
            };
            let post_balance = pre_balance + deposit;
            let mut maybe_collector_id = None;
            for account in genesis.genesis_config.accounts.values_mut() {
                if account.owner == solana_sdk_ids::vote::id() {
                    let mut vote_state =
                        VoteStateV4::deserialize(account.data(), &Pubkey::default()).unwrap();
                    let collector_id = Pubkey::new_unique();
                    vote_state.block_revenue_collector = collector_id;
                    maybe_collector_id = Some(collector_id);
                    let versioned = VoteStateVersions::V4(Box::new(vote_state));
                    account.set_state(&versioned).unwrap();
                }
            }

            let mut bank = Bank::new_for_tests(&genesis.genesis_config);
            bank.feature_set = Arc::new(FeatureSet::all_enabled());

            let collector_id = maybe_collector_id.unwrap_or(*bank.leader_id());
            let account = AccountSharedData::new_with_data(
                pre_balance,
                vec![0; initialized_data_len],
                &system_program::id(),
            );
            bank.store_account(&collector_id, &account);

            let burned = bank.deposit_or_burn_fee(deposit);
            let rewards = bank.rewards.read().unwrap();

            // post simd-392, deposits to existing accounts are always valid because
            // they are rent-exempt before and after the deposit takes place.
            // Deposits to uninitialized accounts still must make the account rent-exempt.
            // pre simd-392, if a deposit to a rent-paying account isn't sufficient to
            // make it rent-exempt then it fails and the deposit is burned.
            if should_succeed {
                assert_eq!(burned, 0);
                assert_eq!(bank.get_balance(&collector_id), post_balance);
                assert_eq!(rewards.len(), 1, "fee should be distributed to the leader");
                assert_eq!(rewards[0].1.post_balance, post_balance);
            } else {
                assert_eq!(burned, deposit);
                assert_eq!(bank.get_balance(&collector_id), pre_balance);
                assert!(
                    rewards.is_empty(),
                    "fee should be burned when the rent transition is invalid"
                );
            }
        }
    }

    #[test_case(true; "enabled")]
    #[test_case(false; "disabled")]
    fn test_deposit_fees_uses_live_collector(enabled: bool) {
        let mut genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), 1000);
        let rent = Rent::default();
        genesis.genesis_config.rent = rent.clone();

        let rent_exempt_minimum = rent.minimum_balance(0);
        assert!(rent_exempt_minimum > 1);

        let mut maybe_collector_id = None;
        let mut maybe_vote_address = None;
        for (pubkey, account) in genesis.genesis_config.accounts.iter_mut() {
            if account.owner == solana_sdk_ids::vote::id() {
                let mut vote_state =
                    VoteStateV4::deserialize(account.data(), &Pubkey::default()).unwrap();
                let collector_id = Pubkey::new_unique();
                vote_state.block_revenue_collector = collector_id;
                maybe_collector_id = Some(collector_id);
                maybe_vote_address = Some(*pubkey);
                let versioned = VoteStateVersions::V4(Box::new(vote_state));
                account.set_state(&versioned).unwrap();
            }
        }

        let mut bank = Bank::new_for_tests(&genesis.genesis_config);
        let mut feature_set = FeatureSet::all_enabled();
        if !enabled {
            feature_set
                .deactivate(&agave_feature_set::block_rewards_live_commission_collector::id());
        }
        bank.feature_set = Arc::new(feature_set);

        let collector_id = maybe_collector_id.unwrap_or(*bank.leader_id());
        let vote_address = maybe_vote_address.unwrap();

        let burned = bank.deposit_or_burn_fee(rent_exempt_minimum);
        assert_eq!(burned, 0);
        assert_eq!(bank.get_balance(&collector_id), rent_exempt_minimum);

        // Change the collector, it gets used right away
        let mut vote_account = bank.get_account(&vote_address).unwrap();
        let mut vote_state =
            VoteStateV4::deserialize(vote_account.data(), &Pubkey::default()).unwrap();
        let new_collector_id = Pubkey::new_unique();
        vote_state.block_revenue_collector = new_collector_id;
        // Also set the commission to 0 to make sure the previous cached
        // commission of 100% is used
        vote_state.block_revenue_commission_bps = 0;
        vote_account
            .set_state(&VoteStateVersions::V4(Box::new(vote_state)))
            .unwrap();
        bank.store_account(&vote_address, &vote_account);

        let burned = bank.deposit_or_burn_fee(rent_exempt_minimum);
        assert_eq!(burned, 0);
        if enabled {
            assert_eq!(bank.get_balance(&new_collector_id), rent_exempt_minimum);
            assert_eq!(bank.get_balance(&collector_id), rent_exempt_minimum);
        } else {
            assert_eq!(bank.get_balance(&new_collector_id), 0);
            assert_eq!(bank.get_balance(&collector_id), rent_exempt_minimum * 2);
        }
    }

    #[test]
    fn test_distribute_transaction_fee_details_normal() {
        let initial_balance = 1000;
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), initial_balance);
        let mut bank = Bank::new_for_tests(&genesis.genesis_config);
        let transaction_fee = 100;
        let priority_fee = 200;
        bank.collector_fee_details = RwLock::new(CollectorFeeDetails {
            transaction_fee,
            priority_fee,
        });
        let expected_burn = transaction_fee * bank.burn_percent() / 100;
        let expected_rewards = transaction_fee - expected_burn + priority_fee;

        let collector_id = *bank.leader_id();

        let initial_capitalization = bank.capitalization();
        let initial_collector_balance = bank.get_balance(&collector_id);
        bank.distribute_transaction_fee_details();
        let new_collector_balance = bank.get_balance(&collector_id);

        assert_eq!(
            initial_collector_balance + expected_rewards,
            new_collector_balance
        );
        assert_eq!(
            initial_capitalization - expected_burn,
            bank.capitalization()
        );
        let locked_rewards = bank.rewards.read().unwrap();
        assert_eq!(
            locked_rewards.len(),
            1,
            "There should be one reward distributed"
        );

        let reward_info = &locked_rewards[0];
        assert_eq!(
            reward_info.1.lamports, expected_rewards as i64,
            "The reward amount should match the expected deposit"
        );
        assert_eq!(
            reward_info.1.reward_type,
            RewardType::Fee,
            "The reward type should be Fee"
        );
    }

    #[test]
    fn test_distribute_transaction_fee_details_zero() {
        let genesis = create_genesis_config(0);
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        assert_eq!(
            *bank.collector_fee_details.read().unwrap(),
            CollectorFeeDetails::default()
        );

        let initial_capitalization = bank.capitalization();
        let initial_leader_id_balance = bank.get_balance(bank.leader_id());
        bank.distribute_transaction_fee_details();
        let new_leader_id_balance = bank.get_balance(bank.leader_id());

        assert_eq!(initial_leader_id_balance, new_leader_id_balance);
        assert_eq!(initial_capitalization, bank.capitalization());
        let locked_rewards = bank.rewards.read().unwrap();
        assert!(
            locked_rewards.is_empty(),
            "There should be no rewards distributed"
        );
    }

    #[test]
    fn test_distribute_transaction_fee_details_overflow_failure() {
        let initial_balance = 1000;
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), initial_balance);
        let mut bank = Bank::new_for_tests(&genesis.genesis_config);
        let transaction_fee = 100;
        let priority_fee = 200;
        bank.collector_fee_details = RwLock::new(CollectorFeeDetails {
            transaction_fee,
            priority_fee,
        });

        let collector_id = *bank.leader_id();

        // ensure that account balance will overflow and fee distribution will fail
        let mut account = bank.get_account(&collector_id).unwrap_or_default();
        account.set_lamports(u64::MAX);
        bank.store_account(&collector_id, &account);

        let initial_capitalization = bank.capitalization();
        let initial_collector_balance = bank.get_balance(&collector_id);
        bank.distribute_transaction_fee_details();
        let new_collector_balance = bank.get_balance(&collector_id);

        assert_eq!(initial_collector_balance, new_collector_balance);
        assert_eq!(
            initial_capitalization - transaction_fee - priority_fee,
            bank.capitalization()
        );
        let locked_rewards = bank.rewards.read().unwrap();
        assert!(
            locked_rewards.is_empty(),
            "There should be no rewards distributed"
        );
    }

    #[test]
    fn test_deposit_delegator_fees_success() {
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), 1000);
        let vote_address = Pubkey::new_unique();
        let vote_state = VoteStateV4::default();
        let pre_pending_delegator_rewards = vote_state.pending_delegator_rewards;
        let versioned = VoteStateVersions::V4(Box::new(vote_state));

        let pre_balance = 1_000_000_000;
        let pre_account = AccountSharedData::new_data_with_space(
            pre_balance,
            &versioned,
            VoteStateV4::size_of(),
            &solana_sdk_ids::vote::id(),
        )
        .unwrap();

        let bank = Bank::new_for_tests(&genesis.genesis_config);
        bank.store_account(&vote_address, &pre_account);

        let deposit_amount = 1;
        let post_balance = bank
            .deposit_delegator_fees(&vote_address, deposit_amount)
            .unwrap();

        let post_account = bank.get_account(&vote_address).unwrap();
        assert_eq!(post_account.lamports(), pre_balance + deposit_amount);
        assert_eq!(post_account.lamports(), post_balance);
        let post_state = VoteStateV4::deserialize(post_account.data(), &vote_address).unwrap();
        assert_eq!(
            post_state.pending_delegator_rewards,
            pre_pending_delegator_rewards + deposit_amount
        );
    }

    #[test]
    fn test_deposit_delegator_fees_failure() {
        let genesis = create_genesis_config_with_leader(0, &pubkey::new_rand(), 1000);
        let vote_address = Pubkey::new_unique();
        let vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::V4(Box::new(vote_state));

        let pre_balance = 1_000_000_000;
        let mut pre_account = AccountSharedData::new_data_with_space(
            pre_balance,
            &versioned,
            VoteStateV4::size_of(),
            &solana_sdk_ids::vote::id(),
        )
        .unwrap();

        let bank = Bank::new_for_tests(&genesis.genesis_config);

        // non-existent account fails
        assert_eq!(
            bank.deposit_delegator_fees(&vote_address, 1).unwrap_err(),
            DepositFeeError::InvalidVoteAccount,
        );

        bank.store_account(&vote_address, &pre_account);

        // overflow lamports
        assert_eq!(
            bank.deposit_delegator_fees(&vote_address, u64::MAX)
                .unwrap_err(),
            DepositFeeError::LamportOverflow,
        );

        // non-vote program owner fails
        pre_account.set_owner(Pubkey::new_unique());
        bank.store_account(&vote_address, &pre_account);
        assert_eq!(
            bank.deposit_delegator_fees(&vote_address, 1).unwrap_err(),
            DepositFeeError::InvalidVoteAccount,
        );

        // non-vote state v4 fails
        let vote_state = VoteStateV3::default();
        let versioned = VoteStateVersions::V3(Box::new(vote_state));

        let pre_balance = 1_000_000_000;
        let pre_account = AccountSharedData::new_data_with_space(
            pre_balance,
            &versioned,
            VoteStateV3::size_of(),
            &solana_sdk_ids::vote::id(),
        )
        .unwrap();
        bank.store_account(&vote_address, &pre_account);

        assert_eq!(
            bank.deposit_delegator_fees(&vote_address, 1).unwrap_err(),
            DepositFeeError::InvalidVoteAccount,
        );
    }
}
