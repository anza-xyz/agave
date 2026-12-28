#[cfg(feature = "stable-abi")]
use solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi};
use {
    solana_clock::Clock,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::state::{
        LandedVote, Lockout, VoteInit, VoteInitV2, VoteState1_14_11, VoteStateV3, VoteStateV4,
    },
    std::collections::VecDeque,
    wincode::{SchemaRead, SchemaWrite},
};

/// Copy of `VoteStateVersions` except that state is without a `Box`.
/// Eliminates the cost of the `Box` when deserializing a `VoteAccount`.
#[cfg_attr(
    feature = "stable-abi",
    frozen_abi(
        abi_digest = "292pqhdmS6k7yrk5pUSQBpiQq1MLHb15pu6oM5WnWcug",
        abi_serializer = "wincode"
    ),
    derive(StableAbi, StableAbiSample, SchemaWrite)
)]
#[derive(Debug, PartialEq, Eq, SchemaRead)]
pub enum VoteStateVersionsInline {
    Uninitialized,
    V1_14_11(VoteState1_14_11),
    V3(VoteStateV3),
    V4(VoteStateV4),
}

impl VoteStateVersionsInline {
    pub(crate) fn deserialize(input: &[u8]) -> Result<Self, InstructionError> {
        let versioned =
            wincode::deserialize(input).map_err(|_| InstructionError::InvalidAccountData)?;
        match versioned {
            // Preserve VoteStateVersions::deserialize's rejection of discriminant 0.
            Self::Uninitialized => Err(InstructionError::InvalidAccountData),
            _ => Ok(versioned),
        }
    }

    pub fn is_uninitialized(&self) -> bool {
        match self {
            Self::Uninitialized => true,
            Self::V1_14_11(vote_state) => vote_state.is_uninitialized(),
            Self::V3(vote_state) => vote_state.is_uninitialized(),
            // As per SIMD-0185, v4 is always initialized.
            Self::V4(_) => false,
        }
    }
}

/// Copy of `VoteStateVersions` except that references to state are stored.
/// Allows for faster serialization as data doesn't have to be moved around.
#[derive(SchemaWrite)]
pub(crate) enum VoteStateVersionsRef<'a> {
    #[wincode(tag = 3)]
    V4(&'a VoteStateV4),
}

pub(crate) fn deserialize_and_maybe_upgrade_to_v4(
    vote_account: &BorrowedInstructionAccount,
) -> Result<VoteStateV4, InstructionError> {
    // New flow after v4 feature gate activation:
    // 1. Deserialize as `VoteStateVersions`
    // 2. Check for uninitialized
    // 3. Convert
    let versioned = VoteStateVersionsInline::deserialize(vote_account.get_data())?;
    if versioned.is_uninitialized() {
        return Err(InstructionError::UninitializedAccount);
    }
    try_convert_to_vote_state_v4(versioned, vote_account.get_key())
}

pub(crate) fn serialize_v4_checked(
    vote_account: &mut BorrowedInstructionAccount,
    state: &VoteStateV4,
) -> Result<(), InstructionError> {
    // If the account is not large enough to store the vote state, then attempt a realloc to make it large enough.
    // The realloc can only proceed if the vote account has balance sufficient for rent exemption at the new size.
    if (vote_account.get_data().len() < VoteStateV4::size_of())
        && (!vote_account.is_rent_exempt_at_data_length(VoteStateV4::size_of())
            || vote_account
                .set_data_length(VoteStateV4::size_of())
                .is_err())
    {
        // Unlike with conversions to v3, we will not gracefully default to
        // storing a v1_14_11. Instead, throw an error, as per SIMD-0185.
        return Err(InstructionError::AccountNotRentExempt);
    }
    // Vote account is large enough to store the newest version of vote state
    vote_account.set_state(&VoteStateVersionsRef::V4(state))
}

pub(crate) fn init_v4_account(
    vote_account: &mut BorrowedInstructionAccount,
    vote_init: &VoteInit,
    clock: &Clock,
) -> Result<(), InstructionError> {
    let vote_state = VoteStateV4::new_with_defaults(vote_account.get_key(), vote_init, clock);
    serialize_v4_checked(vote_account, &vote_state)
}

pub(crate) fn init_v4_account_with_collectors(
    vote_account: &mut BorrowedInstructionAccount,
    vote_init: &VoteInitV2,
    inflation_rewards_collector: &Pubkey,
    block_revenue_collector: &Pubkey,
    clock: &Clock,
) -> Result<(), InstructionError> {
    let vote_state = VoteStateV4::new(
        vote_init,
        inflation_rewards_collector,
        block_revenue_collector,
        clock,
    );
    serialize_v4_checked(vote_account, &vote_state)
}

pub(crate) fn try_convert_to_vote_state_v4(
    versioned: VoteStateVersionsInline,
    vote_pubkey: &Pubkey,
) -> Result<VoteStateV4, InstructionError> {
    match versioned {
        VoteStateVersionsInline::Uninitialized => Err(InstructionError::UninitializedAccount),
        VoteStateVersionsInline::V1_14_11(state) => Ok(VoteStateV4 {
            node_pubkey: state.node_pubkey,
            authorized_withdrawer: state.authorized_withdrawer,
            inflation_rewards_collector: *vote_pubkey,
            block_revenue_collector: state.node_pubkey,
            inflation_rewards_commission_bps: u16::from(state.commission).saturating_mul(100),
            block_revenue_commission_bps: 10_000u16,
            pending_delegator_rewards: 0,
            bls_pubkey_compressed: None,
            votes: landed_votes_from_lockouts(state.votes),
            root_slot: state.root_slot,
            authorized_voters: state.authorized_voters.clone(),
            epoch_credits: state.epoch_credits,
            last_timestamp: state.last_timestamp,
        }),
        VoteStateVersionsInline::V3(state) => Ok(VoteStateV4 {
            node_pubkey: state.node_pubkey,
            authorized_withdrawer: state.authorized_withdrawer,
            inflation_rewards_collector: *vote_pubkey,
            block_revenue_collector: state.node_pubkey,
            inflation_rewards_commission_bps: u16::from(state.commission).saturating_mul(100),
            block_revenue_commission_bps: 10_000u16,
            pending_delegator_rewards: 0,
            bls_pubkey_compressed: None,
            votes: state.votes,
            root_slot: state.root_slot,
            authorized_voters: state.authorized_voters,
            epoch_credits: state.epoch_credits,
            last_timestamp: state.last_timestamp,
        }),
        VoteStateVersionsInline::V4(state) => Ok(state),
    }
}

fn landed_votes_from_lockouts(lockouts: VecDeque<Lockout>) -> VecDeque<LandedVote> {
    lockouts.into_iter().map(|lockout| lockout.into()).collect()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::id,
        solana_account::AccountSharedData,
        solana_rent::Rent,
        solana_sdk_ids::native_loader,
        solana_transaction_context::{
            instruction_accounts::InstructionAccount, transaction::TransactionContext,
        },
        solana_vote_interface::{
            authorized_voters::AuthorizedVoters,
            state::{
                BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE,
                BlockTimestamp, VoteStateVersions,
            },
        },
        test_case::test_case,
    };

    /// Default block revenue commission rate in basis points (100%) per SIMD-0185.
    const DEFAULT_BLOCK_REVENUE_COMMISSION_BPS: u16 = 10_000;

    #[test]
    fn test_commission_v3_v4_preserved() {
        // Verify commission is preserved through V3→V4 migration.
        let vote_pubkey = Pubkey::new_unique();
        for n in [0u8, 1, 50, 100, 101, 255] {
            let v3 = VoteStateV3 {
                commission: n,
                ..Default::default()
            };

            let versioned = VoteStateVersionsInline::V3(v3);
            let migrated = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();
            assert_eq!(migrated.inflation_rewards_commission_bps, n as u16 * 100);
        }
    }

    #[test]
    fn test_v4_conversion_from_all_versions() {
        // Test conversion from all vote state versions to v4 per SIMD-0185.
        let vote_pubkey = Pubkey::new_unique();
        let node_pubkey = Pubkey::new_unique();
        let authorized_voter = Pubkey::new_unique();
        let authorized_withdrawer = Pubkey::new_unique();
        let commission = 42u8;
        let votes = vec![Lockout::new(100)];
        let votes_deque: VecDeque<Lockout> = votes.iter().cloned().collect();
        let epoch_credits = vec![(5, 200, 100)];
        let root_slot = Some(50);

        // Helper to verify v4 defaults per SIMD-0185.
        let verify_v4_defaults = |v4_state: &VoteStateV4, expected_commission_bps: u16| {
            assert_eq!(
                v4_state.inflation_rewards_commission_bps,
                expected_commission_bps
            );
            assert_eq!(v4_state.inflation_rewards_collector, vote_pubkey);
            assert_eq!(v4_state.block_revenue_collector, node_pubkey);
            assert_eq!(
                v4_state.block_revenue_commission_bps,
                DEFAULT_BLOCK_REVENUE_COMMISSION_BPS
            );
            assert_eq!(v4_state.pending_delegator_rewards, 0);
            assert_eq!(v4_state.bls_pubkey_compressed, None);
        };

        // V0_23_5
        // NOTE: On target_os = "solana", VoteState0_23_5::deserialize should
        // fail, but we can't replicate that in these unit tests. This should
        // be tested in the program's processor tests.

        // V1_14_11
        {
            let vote_state_v2 = VoteState1_14_11 {
                node_pubkey,
                authorized_withdrawer,
                commission,
                authorized_voters: AuthorizedVoters::new(0, authorized_voter),
                votes: votes_deque,
                epoch_credits: epoch_credits.clone(),
                root_slot,
                ..VoteState1_14_11::default()
            };

            let versioned = VoteStateVersionsInline::V1_14_11(vote_state_v2.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Compare fields that were already present in V1_14_11.
            assert_eq!(vote_state_v4.node_pubkey, node_pubkey);
            assert_eq!(vote_state_v4.authorized_withdrawer, authorized_withdrawer);
            assert_eq!(
                vote_state_v4.authorized_voters,
                vote_state_v2.authorized_voters
            );
            assert_eq!(vote_state_v4.epoch_credits, epoch_credits);
            assert_eq!(vote_state_v4.root_slot, root_slot);
            assert_eq!(vote_state_v4.votes.len(), vote_state_v2.votes.len());
            for (v4_vote, v2_vote) in vote_state_v4.votes.iter().zip(vote_state_v2.votes.iter()) {
                assert_eq!(v4_vote.lockout, *v2_vote);
            }

            // Verify SIMD-0185 defaults.
            verify_v4_defaults(&vote_state_v4, (commission as u16) * 100);
        }

        // V3
        {
            let vote_init = VoteInit {
                node_pubkey,
                authorized_voter,
                authorized_withdrawer,
                commission,
            };
            let mut vote_state_v3 = VoteStateV3::new(&vote_init, &Clock::default());
            for lockout in &votes {
                vote_state_v3.votes.push_back(LandedVote {
                    latency: 1,
                    lockout: *lockout,
                });
            }
            vote_state_v3.epoch_credits = epoch_credits.clone();
            vote_state_v3.root_slot = root_slot;

            let versioned = VoteStateVersionsInline::V3(vote_state_v3.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Compare fields that were already present in V3.
            assert_eq!(vote_state_v4.node_pubkey, node_pubkey);
            assert_eq!(vote_state_v4.authorized_withdrawer, authorized_withdrawer);
            assert_eq!(
                vote_state_v4.authorized_voters,
                vote_state_v3.authorized_voters
            );
            assert_eq!(vote_state_v4.epoch_credits, epoch_credits);
            assert_eq!(vote_state_v4.root_slot, root_slot);
            assert_eq!(vote_state_v4.last_timestamp, vote_state_v3.last_timestamp);
            assert_eq!(vote_state_v4.votes, vote_state_v3.votes);

            // Verify SIMD-0185 defaults.
            verify_v4_defaults(&vote_state_v4, (commission as u16) * 100);
        }

        // V4
        {
            let mut initial_vote_state_v4 = VoteStateV4 {
                node_pubkey,
                authorized_withdrawer,
                inflation_rewards_commission_bps: 1234,
                block_revenue_commission_bps: 5678,
                inflation_rewards_collector: Pubkey::new_unique(),
                block_revenue_collector: Pubkey::new_unique(),
                pending_delegator_rewards: 999,
                bls_pubkey_compressed: Some([42; BLS_PUBLIC_KEY_COMPRESSED_SIZE]),
                authorized_voters: AuthorizedVoters::new(0, authorized_voter),
                epoch_credits,
                root_slot,
                ..VoteStateV4::default()
            };
            for lockout in &votes {
                initial_vote_state_v4.votes.push_back(LandedVote {
                    latency: 1,
                    lockout: *lockout,
                });
            }

            let versioned = VoteStateVersionsInline::V4(initial_vote_state_v4.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Should be an exact copy.
            assert_eq!(vote_state_v4, initial_vote_state_v4);
        }
    }

    fn mock_transaction_context(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        rent: Rent,
    ) -> TransactionContext<'static> {
        let program_account = AccountSharedData::empty(0, &native_loader::id());
        let mut transaction_context = TransactionContext::new(
            vec![(id(), program_account), (vote_pubkey, vote_account)],
            rent,
            0,
            0,
            1,
        );
        transaction_context
            .configure_top_level_instruction_for_tests(
                0,
                vec![InstructionAccount::new(1, false, true)],
                vec![],
            )
            .unwrap();
        transaction_context
    }

    fn init_vote_account_state_v4_and_assert(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        vote_init: &VoteInit,
        clock: &Clock,
        rent: Rent,
        expected_result: Result<(), InstructionError>,
    ) {
        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        // Initialize.
        let result = init_v4_account(&mut vote_account, vote_init, clock);
        assert_eq!(result, expected_result);

        if result.is_ok() {
            let vote_state_versions = vote_account.get_state::<VoteStateVersions>().unwrap();
            assert!(matches!(vote_state_versions, VoteStateVersions::V4(_)));
            assert!(!vote_state_versions.is_uninitialized());

            // Verify fields.
            if let VoteStateVersions::V4(v4) = vote_state_versions {
                assert_eq!(v4.node_pubkey, vote_init.node_pubkey);
                assert_eq!(
                    v4.authorized_voters.get_authorized_voter(clock.epoch),
                    Some(vote_init.authorized_voter)
                );
                assert_eq!(v4.authorized_withdrawer, vote_init.authorized_withdrawer);
                assert_eq!(
                    v4.inflation_rewards_commission_bps,
                    (vote_init.commission as u16) * 100
                );

                // SIMD-0185 fields
                assert_eq!(v4.inflation_rewards_collector, vote_pubkey);
                assert_eq!(v4.block_revenue_collector, vote_init.node_pubkey);
                assert_eq!(
                    v4.block_revenue_commission_bps,
                    DEFAULT_BLOCK_REVENUE_COMMISSION_BPS
                );

                // Fields that should be default
                assert_eq!(v4.pending_delegator_rewards, 0);
                assert_eq!(v4.bls_pubkey_compressed, None);
                assert!(v4.votes.is_empty());
                assert_eq!(v4.root_slot, None);
                assert!(v4.epoch_credits.is_empty());
                assert_eq!(v4.last_timestamp, BlockTimestamp::default());
            } else {
                panic!("should be v4");
            }
        }
    }

    #[test]
    fn test_init_vote_account_state_v4() {
        let vote_pubkey = Pubkey::new_unique();
        let vote_init = VoteInit {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_withdrawer: Pubkey::new_unique(),
            commission: 5,
        };
        let clock = Clock::default();
        let rent = Rent::default();

        // First create a vote account that's too small for v4.
        let v1_14_11_size = VoteState1_14_11::size_of();
        let lamports = rent.minimum_balance(v1_14_11_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Initialize - should fail.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent.clone(),
            Err(InstructionError::AccountNotRentExempt),
        );

        // Create a vote account that's too small for v4, but has enough
        // lamports for resize.
        let v4_size = VoteStateV4::size_of();
        let lamports = rent.minimum_balance(v4_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Initialize - should resize and create v4.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent.clone(),
            Ok(()),
        );

        // Now create a vote account that's large enough for v4.
        let lamports = rent.minimum_balance(v4_size);
        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; v4_size], &id());

        // Initialize - should create v4.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent,
            Ok(()),
        );
    }

    #[test_case(
        VoteState1_14_11::size_of(),
        false,
        Err(InstructionError::AccountNotRentExempt);
        "v1_14_11 size insufficient lamports - no fallback"
    )]
    #[test_case(
        VoteState1_14_11::size_of(),
        true,
        Ok(());
        "v1_14_11 size sufficient lamports - resize and succeed"
    )]
    #[test_case(
        VoteStateV4::size_of(),
        true,
        Ok(());
        "v4 properly sized with rent-exempt lamports - succeed"
    )]
    fn test_v4_resize_behavior(
        account_size: usize,
        sufficient_lamports: bool,
        expected_result: Result<(), InstructionError>,
    ) {
        let vote_pubkey = Pubkey::new_unique();
        let node_pubkey = Pubkey::new_unique();
        let authorized_voter = Pubkey::new_unique();
        let authorized_withdrawer = Pubkey::new_unique();
        let rent = Rent::default();

        let vote_init = VoteInit {
            node_pubkey,
            authorized_voter,
            authorized_withdrawer,
            commission: 42,
        };

        let lamports = if sufficient_lamports {
            rent.minimum_balance(VoteStateV4::size_of())
        } else {
            rent.minimum_balance(account_size)
        };

        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; account_size], &id());

        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account_borrowed = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        let result = init_v4_account(&mut vote_account_borrowed, &vote_init, &Clock::default());

        assert_eq!(result, expected_result);
    }

    #[test]
    fn test_init_vote_account_state_v2() {
        let vote_pubkey = Pubkey::new_unique();
        let inflation_rewards_collector = Pubkey::new_unique();
        let block_revenue_collector = Pubkey::new_unique();
        let vote_init = VoteInitV2 {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_voter_bls_pubkey: [7u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            authorized_voter_bls_proof_of_possession: [8u8;
                BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
            authorized_withdrawer: Pubkey::new_unique(),
            inflation_rewards_commission_bps: 1_234,
            block_revenue_commission_bps: 5_678,
        };
        let clock = Clock::default();
        let rent = Rent::default();

        let v4_size = VoteStateV4::size_of();
        let lamports = rent.minimum_balance(v4_size);
        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; v4_size], &id());

        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        init_v4_account_with_collectors(
            &mut vote_account,
            &vote_init,
            &inflation_rewards_collector,
            &block_revenue_collector,
            &clock,
        )
        .unwrap();

        let VoteStateVersions::V4(v4) = vote_account.get_state::<VoteStateVersions>().unwrap()
        else {
            panic!("should be v4");
        };

        assert_eq!(v4.node_pubkey, vote_init.node_pubkey);
        assert_eq!(
            v4.authorized_voters.get_authorized_voter(clock.epoch),
            Some(vote_init.authorized_voter),
        );
        assert_eq!(v4.authorized_withdrawer, vote_init.authorized_withdrawer);
        assert_eq!(
            v4.bls_pubkey_compressed,
            Some(vote_init.authorized_voter_bls_pubkey),
        );
        assert_eq!(
            v4.inflation_rewards_commission_bps,
            vote_init.inflation_rewards_commission_bps,
        );
        assert_eq!(
            v4.block_revenue_commission_bps,
            vote_init.block_revenue_commission_bps,
        );
        assert_eq!(v4.inflation_rewards_collector, inflation_rewards_collector);
        assert_eq!(v4.block_revenue_collector, block_revenue_collector);
        assert_eq!(v4.pending_delegator_rewards, 0);
        assert!(v4.votes.is_empty());
        assert_eq!(v4.root_slot, None);
        assert!(v4.epoch_credits.is_empty());
        assert_eq!(v4.last_timestamp, BlockTimestamp::default());
    }
}
