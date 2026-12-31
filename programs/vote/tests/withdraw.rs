use {
    common::{
        VoteProgramFeatures, create_default_clock_account, create_default_rent_account,
        create_sysvar_account, create_test_account, create_test_account_with_authorized,
        process_instruction_with_conformance_harness, vote_state_size_of,
    },
    solana_account::{
        Account, ReadableAccount, WritableAccount, state_traits::StateMutWincode as _,
    },
    solana_clock::Clock,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_program::{
        id,
        vote_error::VoteError,
        vote_instruction::VoteInstruction,
        vote_state::{
            VoteAuthorize, VoteInit, VoteInitV2, VoteState1_14_11, VoteStateV3, VoteStateV4,
            VoteStateVersions,
            handler::VoteStateHandler,
            vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
        },
    },
    test_case::test_case,
};

mod common;

fn create_test_account_with_epoch_credits(credits_to_append: &[u64]) -> (Pubkey, Account) {
    let vote_pubkey = solana_pubkey::new_rand();
    let node_pubkey = solana_pubkey::new_rand();

    let vote_init = VoteInit {
        node_pubkey,
        authorized_voter: vote_pubkey,
        authorized_withdrawer: vote_pubkey,
        commission: 0,
    };
    let clock = Clock::default();

    let space = vote_state_size_of();
    let lamports = Rent::default().minimum_balance(space);

    let mut v4 = VoteStateV4::new_with_defaults(&vote_pubkey, &vote_init, &clock);

    let epoch_credits = &mut v4.epoch_credits;
    epoch_credits.clear();

    let mut current_epoch_credits: u64 = 0;
    let mut previous_epoch_credits = 0;
    for (epoch, credits) in credits_to_append.iter().enumerate() {
        current_epoch_credits = current_epoch_credits.saturating_add(*credits);
        epoch_credits.push((
            u64::try_from(epoch).unwrap(),
            current_epoch_credits,
            previous_epoch_credits,
        ));
        previous_epoch_credits = current_epoch_credits;
    }

    let vote_state = VoteStateHandler::new_v4(v4);
    let account = Account::new_with_data(lamports, vote_state.serialize(), &id());

    (vote_pubkey, account)
}

#[test]
fn test_vote_withdraw() {
    let (vote_pubkey, vote_account) = create_test_account();
    let lamports = vote_account.lamports();
    let authorized_withdrawer_pubkey = solana_pubkey::new_rand();
    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (sysvar::clock::id(), create_default_clock_account()),
        (sysvar::rent::id(), create_default_rent_account()),
        (authorized_withdrawer_pubkey, Account::default()),
    ];
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        ..Default::default()
    };

    // should pass, withdraw using authorized_withdrawer to authorized_withdrawer's account
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                authorized_withdrawer_pubkey,
                VoteAuthorize::Withdrawer,
            ))
            .unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );
    instruction_accounts[0].is_signer = false;
    instruction_accounts[1] = AccountMeta {
        pubkey: authorized_withdrawer_pubkey,
        is_signer: true,
        is_writable: true,
    };
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(accounts[0].1.lamports(), 0);
    assert_eq!(accounts[3].1.lamports(), lamports);
    let post_state: VoteStateVersions = accounts[0].1.state().unwrap();
    // State has been deinitialized since balance is zero
    assert!(post_state.is_uninitialized());

    // should fail, unsigned
    transaction_accounts[0] = (vote_pubkey, vote_account);
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should fail, insufficient funds
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports + 1)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InsufficientFunds),
    );

    // should pass, partial withdraw
    let withdraw_lamports = 42;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(withdraw_lamports)).unwrap(),
            instruction_accounts,
        ),
        transaction_accounts,
        Ok(()),
    );
    assert_eq!(accounts[0].1.lamports(), lamports - withdraw_lamports);
    assert_eq!(accounts[3].1.lamports(), withdraw_lamports);
}

#[test]
fn test_vote_state_withdraw() {
    let authorized_withdrawer_pubkey = solana_pubkey::new_rand();
    let (vote_pubkey_1, vote_account_with_epoch_credits_1) =
        create_test_account_with_epoch_credits(&[2, 1]);
    let (vote_pubkey_2, vote_account_with_epoch_credits_2) =
        create_test_account_with_epoch_credits(&[2, 1, 3]);
    let clock = Clock {
        epoch: 3,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let rent_sysvar = Rent::default();
    let minimum_balance = rent_sysvar
        .minimum_balance(vote_account_with_epoch_credits_1.data().len())
        .max(1);
    let lamports = vote_account_with_epoch_credits_1.lamports();
    let transaction_accounts = vec![
        (vote_pubkey_1, vote_account_with_epoch_credits_1),
        (vote_pubkey_2, vote_account_with_epoch_credits_2),
        (sysvar::clock::id(), clock_account),
        (sysvar::rent::id(), create_sysvar_account(&rent_sysvar)),
        (authorized_withdrawer_pubkey, Account::default()),
    ];
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey_1,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer_pubkey,
            is_signer: false,
            is_writable: true,
        },
    ];

    let features = VoteProgramFeatures {
        ..Default::default()
    };

    // non rent exempt withdraw, with 0 credit epoch
    instruction_accounts[0].pubkey = vote_pubkey_1;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports - minimum_balance + 1))
                .unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InsufficientFunds),
    );

    // non rent exempt withdraw, without 0 credit epoch
    instruction_accounts[0].pubkey = vote_pubkey_2;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports - minimum_balance + 1))
                .unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InsufficientFunds),
    );

    // full withdraw, with 0 credit epoch
    instruction_accounts[0].pubkey = vote_pubkey_1;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );

    // full withdraw, without 0 credit epoch
    instruction_accounts[0].pubkey = vote_pubkey_2;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            instruction_accounts,
        ),
        transaction_accounts,
        Err(VoteError::ActiveVoteAccountClose.into()),
    );
}

#[test]
#[allow(clippy::arithmetic_side_effects)]
fn test_vote_withdraw_rent_exempt_boundary() {
    let rent = Rent::default();
    let rent_minimum_balance = rent.minimum_balance(VoteStateV4::size_of());

    // Withdraws `withdraw_lamports` from a vote account funded with
    // `surplus_lamports` above the rent-exempt minimum.
    let withdraw_with_surplus =
        |surplus_lamports: u64,
         withdraw_lamports: u64,
         expected_result: Result<(), InstructionError>| {
            let (vote_pubkey, _authorized_voter, authorized_withdrawer, mut vote_account) =
                create_test_account_with_authorized();
            vote_account.set_lamports(rent_minimum_balance + surplus_lamports);
            process_instruction_with_conformance_harness(
                VoteProgramFeatures::default(),
                Instruction::new_with_bytes(
                    id(),
                    &wincode::serialize(&VoteInstruction::Withdraw(withdraw_lamports)).unwrap(),
                    vec![
                        AccountMeta {
                            pubkey: vote_pubkey,
                            is_signer: false,
                            is_writable: true,
                        },
                        AccountMeta {
                            pubkey: authorized_withdrawer,
                            is_signer: true,
                            is_writable: true,
                        },
                    ],
                ),
                vec![
                    (vote_pubkey, vote_account),
                    (authorized_withdrawer, Account::default()),
                    (sysvar::clock::id(), create_default_clock_account()),
                    (sysvar::rent::id(), create_sysvar_account(&rent)),
                ],
                expected_result,
            )
        };

    // Should fail - account at exact rent-exempt minimum, withdraw 1.
    withdraw_with_surplus(0, 1, Err(InstructionError::InsufficientFunds));

    // Should pass - account at exact rent-exempt minimum, withdraw all
    // (deinitialize).
    let accounts = withdraw_with_surplus(0, rent_minimum_balance, Ok(()));
    assert_eq!(accounts[0].1.lamports(), 0);

    // Should pass - account at rent-exempt minimum + 100, withdraw 100.
    let accounts = withdraw_with_surplus(100, 100, Ok(()));
    assert_eq!(accounts[0].1.lamports(), rent_minimum_balance);

    // Should fail - account at rent-exempt minimum + 100, withdraw 101.
    withdraw_with_surplus(100, 101, Err(InstructionError::InsufficientFunds));
}

/// Vote state versions that the SIMD-0123 pending-delegator-rewards withdraw rules apply to.
#[derive(Clone, Copy, Debug)]
enum Version {
    V4,
    V5,
}

impl Version {
    fn size_of(self) -> usize {
        match self {
            Version::V4 => VoteStateV4::size_of(),
            Version::V5 => VOTE_STATE_V5_SIZE,
        }
    }
}

/// Creates a rent-exempt vote account of `version` with no epoch credits / accumulated lamports
/// history. Returns `(vote_pubkey, authorized_withdrawer, account)`.
fn create_test_account_with_withdrawer(version: Version) -> (Pubkey, Pubkey, Account) {
    match version {
        Version::V4 => {
            let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
                create_test_account_with_authorized();
            (vote_pubkey, authorized_withdrawer, vote_account)
        }
        Version::V5 => {
            let authorized_withdrawer = solana_pubkey::new_rand();
            let vote_account =
                create_v5_account_with_accumulated_lamports(authorized_withdrawer, 0, &[]);
            (
                solana_pubkey::new_rand(),
                authorized_withdrawer,
                vote_account,
            )
        }
    }
}

/// Overwrites `pending_delegator_rewards` in `vote_account`, keeping the account's size.
fn set_pending_delegator_rewards(
    version: Version,
    vote_account: &mut Account,
    vote_pubkey: &Pubkey,
    pending_delegator_rewards: u64,
) {
    match version {
        Version::V4 => {
            let mut vote_state =
                VoteStateV4::deserialize(vote_account.data(), vote_pubkey).unwrap();
            vote_state.pending_delegator_rewards = pending_delegator_rewards;
            vote_account.data = VoteStateHandler::new_v4(vote_state).serialize();
        }
        Version::V5 => {
            let mut vote_state =
                VoteStateV5::from_account_data_unaligned(vote_account.data()).unwrap();
            vote_state.pending_delegator_rewards = pending_delegator_rewards;
            vote_state
                .write_account_data(&mut vote_account.data)
                .unwrap();
        }
    }
}

#[test_case(Version::V4; "v4")]
#[test_case(Version::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_withdraw_pending_delegator_rewards(version: Version) {
    let rent_sysvar = Rent::default();
    let rent_minimum_balance = rent_sysvar.minimum_balance(version.size_of());

    let pending_rewards = 500_000;
    let extra_for_withdraw = 100_000;
    let vote_account_lamports = rent_minimum_balance + pending_rewards + extra_for_withdraw;

    let (vote_pubkey, authorized_withdrawer, mut vote_account) =
        create_test_account_with_withdrawer(version);

    // Set some pending delegator rewards.
    set_pending_delegator_rewards(version, &mut vote_account, &vote_pubkey, pending_rewards);
    vote_account.set_lamports(vote_account_lamports);

    let features = VoteProgramFeatures::all_enabled();

    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: true,
        },
    ];

    let rent_account = create_sysvar_account(&rent_sysvar);
    let transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (authorized_withdrawer, Account::default()),
        (sysvar::clock::id(), create_default_clock_account()),
        (sysvar::rent::id(), rent_account.clone()),
    ];

    // Should fail, can't close vote account when
    // pending_delegator_rewards > 0.
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(vote_account_lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InsufficientFunds),
    );

    // Should fail, can't withdraw more than
    // (lamports - pending_delegator_rewards - rent_exempt).
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(vote_account_lamports + 1)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InsufficientFunds),
    );

    // Should pass, can withdraw up to the max withdrawable amount.
    for i in 1..10 {
        let withdraw_amount = 1 + i * extra_for_withdraw / 10;

        let accounts = process_instruction_with_conformance_harness(
            features,
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::Withdraw(withdraw_amount)).unwrap(),
                instruction_accounts.clone(),
            ),
            transaction_accounts.clone(),
            Ok(()),
        );

        assert_eq!(
            accounts[0].1.lamports(),
            vote_account_lamports - withdraw_amount
        );
        assert!(accounts[0].1.lamports() >= rent_minimum_balance + pending_rewards);
        assert_eq!(accounts[1].1.lamports(), withdraw_amount);
    }

    // Now clear pending delegator rewards.
    set_pending_delegator_rewards(version, &mut vote_account, &vote_pubkey, 0);
    vote_account.set_lamports(vote_account_lamports);

    // Should pass, no pending delegator rewards, so we can close the whole
    // thing out.
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(vote_account_lamports)).unwrap(),
            instruction_accounts.clone(),
        ),
        vec![
            (vote_pubkey, vote_account.clone()),
            (authorized_withdrawer, Account::default()),
            (sysvar::clock::id(), create_default_clock_account()),
            (sysvar::rent::id(), rent_account),
        ],
        Ok(()),
    );

    assert_eq!(accounts[0].1.lamports(), 0);
    assert_eq!(accounts[0].1.data(), vec![0; version.size_of()]);
    assert_eq!(accounts[1].1.lamports(), vote_account_lamports);
}

#[test_case(Version::V4; "v4")]
#[test_case(Version::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_withdraw_pending_delegator_rewards_boundary(version: Version) {
    // Withdrawable balance is `lamports - rent_exempt_minimum -
    // pending_delegator_rewards`, and full close is blocked while any rewards
    // are pending (SIMD-0123).
    let rent = Rent::default();
    let rent_minimum_balance = rent.minimum_balance(version.size_of());

    // Withdraws `withdraw_lamports` from a vote account holding
    // `pending_delegator_rewards`, funded with `surplus_lamports` above the
    // rent-exempt minimum.
    let withdraw_with_pending =
        |pending_delegator_rewards: u64,
         surplus_lamports: u64,
         withdraw_lamports: u64,
         expected_result: Result<(), InstructionError>| {
            let (vote_pubkey, authorized_withdrawer, mut vote_account) =
                create_test_account_with_withdrawer(version);
            set_pending_delegator_rewards(
                version,
                &mut vote_account,
                &vote_pubkey,
                pending_delegator_rewards,
            );
            vote_account.set_lamports(rent_minimum_balance + surplus_lamports);
            process_instruction_with_conformance_harness(
                VoteProgramFeatures::default(),
                Instruction::new_with_bytes(
                    id(),
                    &wincode::serialize(&VoteInstruction::Withdraw(withdraw_lamports)).unwrap(),
                    vec![
                        AccountMeta {
                            pubkey: vote_pubkey,
                            is_signer: false,
                            is_writable: true,
                        },
                        AccountMeta {
                            pubkey: authorized_withdrawer,
                            is_signer: true,
                            is_writable: true,
                        },
                    ],
                ),
                vec![
                    (vote_pubkey, vote_account),
                    (authorized_withdrawer, Account::default()),
                    (sysvar::clock::id(), create_default_clock_account()),
                    (sysvar::rent::id(), create_sysvar_account(&rent)),
                ],
                expected_result,
            )
        };

    // Should fail - pending = 1,000, surplus = 1,000, so withdrawable = 0.
    withdraw_with_pending(1_000, 1_000, 1, Err(InstructionError::InsufficientFunds));

    // Should pass - pending = 1,000, surplus = 1,001, so withdrawable = 1.
    withdraw_with_pending(1_000, 1_001, 1, Ok(()));

    // Should fail - pending = 1,000, surplus = 1,001, withdraw 2.
    withdraw_with_pending(1_000, 1_001, 2, Err(InstructionError::InsufficientFunds));

    // Should fail - full close blocked when pending > 0.
    withdraw_with_pending(
        1,
        1_000_000,
        rent_minimum_balance + 1_000_000,
        Err(InstructionError::InsufficientFunds),
    );

    // Should pass - full close when pending = 0.
    let accounts = withdraw_with_pending(0, 100, rent_minimum_balance + 100, Ok(()));
    assert_eq!(accounts[0].1.lamports(), 0);
    assert_eq!(accounts[0].1.data(), vec![0; version.size_of()]);
}

#[test_case(
    VoteState1_14_11::size_of(),
    |v3| VoteStateVersions::V1_14_11(Box::new(v3.into()));
    "v1_14_11"
)]
#[test_case(
    VoteStateV3::size_of(),
    |v3| VoteStateVersions::V3(Box::new(v3));
    "v3"
)]
#[allow(clippy::arithmetic_side_effects)]
fn test_vote_withdraw_legacy_vote_state(
    space: usize,
    to_versions: fn(VoteStateV3) -> VoteStateVersions,
) {
    // Withdraw reads legacy vote states by converting them to V4, but never
    // writes the converted state back.
    let vote_pubkey = solana_pubkey::new_rand();
    let v3 = VoteStateV3::new(
        &VoteInit {
            node_pubkey: solana_pubkey::new_rand(),
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    let mut data = vec![0; space];
    wincode::serialize_into(&mut data[..], &to_versions(v3)).unwrap();

    let rent = Rent::default();
    let rent_minimum_balance = rent.minimum_balance(space);
    let surplus = 100;
    let vote_account = Account::new_with_data(rent_minimum_balance + surplus, data.clone(), &id());

    let recipient_pubkey = solana_pubkey::new_rand();
    let withdraw = |lamports: u64| {
        process_instruction_with_conformance_harness(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
                vec![
                    AccountMeta {
                        pubkey: vote_pubkey,
                        is_signer: true,
                        is_writable: true,
                    },
                    AccountMeta {
                        pubkey: recipient_pubkey,
                        is_signer: false,
                        is_writable: true,
                    },
                ],
            ),
            vec![
                (vote_pubkey, vote_account.clone()),
                (recipient_pubkey, Account::default()),
                (sysvar::clock::id(), create_default_clock_account()),
                (sysvar::rent::id(), create_sysvar_account(&rent)),
            ],
            Ok(()),
        )
    };

    // Partial withdraw leaves the legacy state untouched.
    let accounts = withdraw(surplus);
    assert_eq!(accounts[0].1.lamports(), rent_minimum_balance);
    assert_eq!(accounts[0].1.data(), data);

    // Full withdraw deinitializes the account, zeroing it in place, as per
    // SIMD-0185.
    let accounts = withdraw(rent_minimum_balance + surplus);
    assert_eq!(accounts[0].1.lamports(), 0);
    assert_eq!(accounts[0].1.data(), vec![0; space]);
}

/// Byte offsets of the accumulated-lamports history in the V5 layout
/// (asserted in `solana-vote-interface`).
const V5_ACCUMULATED_LAMPORTS_LEN_OFFSET: usize = 276;
const V5_ACCUMULATED_LAMPORTS_OFFSET: usize = 280;
const MIGRATION_MARKER: (u64, u64, u64) = (u64::MAX, u64::MAX, u64::MAX);

/// Builds a V5 vote account whose withdrawer is `withdrawer` and whose raw accumulated-lamports
/// history is `len` followed by `entries` (written as-is, so it may be invalid).
#[allow(clippy::arithmetic_side_effects)]
fn create_v5_account_with_accumulated_lamports(
    withdrawer: Pubkey,
    len: u32,
    entries: &[(u64, u64, u64)],
) -> Account {
    let vote_init = VoteInitV2 {
        node_pubkey: solana_pubkey::new_rand(),
        authorized_voter: solana_pubkey::new_rand(),
        authorized_withdrawer: withdrawer,
        ..VoteInitV2::default()
    };
    let v5 = VoteStateV5::new(
        &vote_init,
        solana_pubkey::new_rand(),
        solana_pubkey::new_rand(),
        &Clock::default(),
    );
    let mut data = vec![0; VOTE_STATE_V5_SIZE];
    v5.write_account_data(&mut data).unwrap();
    data[V5_ACCUMULATED_LAMPORTS_LEN_OFFSET..V5_ACCUMULATED_LAMPORTS_LEN_OFFSET + 4]
        .copy_from_slice(&len.to_le_bytes());
    for (i, (epoch, lamports, prev_lamports)) in entries.iter().enumerate() {
        let offset = V5_ACCUMULATED_LAMPORTS_OFFSET + i * 24;
        data[offset..offset + 8].copy_from_slice(&epoch.to_le_bytes());
        data[offset + 8..offset + 16].copy_from_slice(&lamports.to_le_bytes());
        data[offset + 16..offset + 24].copy_from_slice(&prev_lamports.to_le_bytes());
    }

    let lamports = Rent::default().minimum_balance(VOTE_STATE_V5_SIZE);
    Account::new_with_data(lamports, data, &id())
}

// Full withdraw of a V5 account, at epoch 10, by history:
// - no history at all: it never earned rewards, so it can close
#[test_case(0, &[], Ok(()); "no_entries")]
// - a full history with the marker in the middle: the last real entry decides
#[test_case(
    5, &[(1, 10, 0), (2, 20, 10), MIGRATION_MARKER, (6, 30, 20), (7, 40, 30)],
    Ok(());
    "full_history_marker_in_middle_inactive"
)]
#[test_case(
    5, &[(1, 10, 0), (2, 20, 10), MIGRATION_MARKER, (8, 30, 20), (9, 40, 30)],
    Err(VoteError::ActiveVoteAccountClose.into());
    "full_history_marker_in_middle_active"
)]
// - only a migration marker: no rewards history, so it can close
#[test_case(1, &[MIGRATION_MARKER], Ok(()); "marker_only")]
// - marker after an old entry: the marker is skipped and the old entry decides
#[test_case(2, &[(5, 10, 0), MIGRATION_MARKER], Ok(()); "marker_after_inactive_entry")]
#[test_case(
    2, &[(9, 10, 0), MIGRATION_MARKER],
    Err(VoteError::ActiveVoteAccountClose.into());
    "marker_after_active_entry"
)]
#[test_case(
    3, &[(5, 10, 0), MIGRATION_MARKER, (10, 20, 10)],
    Err(VoteError::ActiveVoteAccountClose.into());
    "active_entry_after_marker"
)]
// - corrupt history must not be read as "never earned rewards"
#[test_case(
    6, &[(10, 10, 0)],
    Err(InstructionError::InvalidAccountData);
    "len_exceeds_max"
)]
#[test_case(
    0, &[(10, 10, 0)],
    Err(InstructionError::InvalidAccountData);
    "nonzero_entry_past_len"
)]
fn test_vote_withdraw_close_v5(
    len: u32,
    entries: &[(u64, u64, u64)],
    expected_result: Result<(), InstructionError>,
) {
    let vote_pubkey = solana_pubkey::new_rand();
    let withdrawer_pubkey = solana_pubkey::new_rand();
    let recipient_pubkey = solana_pubkey::new_rand();
    let vote_account = create_v5_account_with_accumulated_lamports(withdrawer_pubkey, len, entries);
    let lamports = vote_account.lamports();
    let clock = Clock {
        epoch: 10,
        ..Clock::default()
    };

    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures::all_enabled(),
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Withdraw(lamports)).unwrap(),
            vec![
                AccountMeta::new(vote_pubkey, false),
                AccountMeta::new(recipient_pubkey, false),
                AccountMeta::new_readonly(withdrawer_pubkey, true),
            ],
        ),
        vec![
            (vote_pubkey, vote_account),
            (recipient_pubkey, Account::default()),
            (withdrawer_pubkey, Account::default()),
            (sysvar::clock::id(), create_sysvar_account(&clock)),
            (sysvar::rent::id(), create_default_rent_account()),
        ],
        expected_result.clone(),
    );
    if expected_result.is_ok() {
        assert_eq!(accounts[0].1.lamports(), 0);
        assert!(accounts[0].1.data().iter().all(|byte| *byte == 0));
    }
}
