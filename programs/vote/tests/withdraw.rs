use {
    common::{
        VoteProgramFeatures, VoteStateVersion, create_default_clock_account,
        create_default_rent_account, create_sysvar_account, create_versioned_test_account,
        create_versioned_test_account_with_authorized,
        process_instruction_with_conformance_harness, vote_state_size_of,
    },
    solana_account::{Account, ReadableAccount, WritableAccount},
    solana_clock::Clock,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_interface::state::vote_state_v5::VoteStateV5,
    solana_vote_program::{
        id,
        vote_error::VoteError,
        vote_instruction::VoteInstruction,
        vote_state::{
            VoteAuthorize, VoteInit, VoteState1_14_11, VoteStateV3, VoteStateV4, VoteStateVersions,
            handler::VoteStateHandler,
        },
    },
    test_case::test_case,
};

mod common;

fn create_test_account_with_epoch_credits(
    version: VoteStateVersion,
    credits_to_append: &[u64],
) -> (Pubkey, Account) {
    match version {
        VoteStateVersion::V4 => {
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
        VoteStateVersion::V5 => {
            let (vote_pubkey, mut account) = create_versioned_test_account(version);
            let mut vote_state = VoteStateV5::from_account_data_unaligned(account.data()).unwrap();
            {
                let mut accumulated_lamports = vote_state.accumulated_lamports_mut().unwrap();
                for (epoch, credits) in credits_to_append.iter().enumerate() {
                    accumulated_lamports
                        .update(u64::try_from(epoch).unwrap(), *credits)
                        .unwrap();
                }
            }
            vote_state.write_account_data(&mut account.data).unwrap();
            (vote_pubkey, account)
        }
    }
}

fn set_pending_delegator_rewards(
    version: VoteStateVersion,
    vote_account: &mut Account,
    vote_pubkey: &Pubkey,
    pending_delegator_rewards: u64,
) {
    match version {
        VoteStateVersion::V4 => {
            let mut vote_state =
                VoteStateV4::deserialize(vote_account.data(), vote_pubkey).unwrap();
            vote_state.pending_delegator_rewards = pending_delegator_rewards;
            vote_account.data = VoteStateHandler::new_v4(vote_state).serialize();
        }
        VoteStateVersion::V5 => {
            let mut vote_state =
                VoteStateV5::from_account_data_unaligned(vote_account.data()).unwrap();
            vote_state.pending_delegator_rewards = pending_delegator_rewards;
            vote_state
                .write_account_data(&mut vote_account.data)
                .unwrap();
        }
    }
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_vote_withdraw(version: VoteStateVersion) {
    let (vote_pubkey, vote_account) = create_versioned_test_account(version);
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
        vote_state_v5: true,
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
    // State has been deinitialized since balance is zero
    assert!(accounts[0].1.data().iter().all(|byte| *byte == 0));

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

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_vote_state_withdraw(version: VoteStateVersion) {
    let authorized_withdrawer_pubkey = solana_pubkey::new_rand();
    let (vote_pubkey_1, vote_account_with_epoch_credits_1) =
        create_test_account_with_epoch_credits(version, &[2, 1]);
    let (vote_pubkey_2, vote_account_with_epoch_credits_2) =
        create_test_account_with_epoch_credits(version, &[2, 1, 3]);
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
        vote_state_v5: true,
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

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_vote_withdraw_rent_exempt_boundary(version: VoteStateVersion) {
    let rent = Rent::default();
    let rent_minimum_balance = rent.minimum_balance(version.size());

    // Withdraws `withdraw_lamports` from a vote account funded with
    // `surplus_lamports` above the rent-exempt minimum.
    let withdraw_with_surplus =
        |surplus_lamports: u64,
         withdraw_lamports: u64,
         expected_result: Result<(), InstructionError>| {
            let (vote_pubkey, _authorized_voter, authorized_withdrawer, mut vote_account) =
                create_versioned_test_account_with_authorized(version);
            vote_account.set_lamports(rent_minimum_balance + surplus_lamports);
            process_instruction_with_conformance_harness(
                VoteProgramFeatures {
                    vote_state_v5: true,
                    ..Default::default()
                },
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

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_withdraw_pending_delegator_rewards(version: VoteStateVersion) {
    let rent_sysvar = Rent::default();
    let rent_minimum_balance = rent_sysvar.minimum_balance(version.size());

    let pending_rewards = 500_000;
    let extra_for_withdraw = 100_000;
    let vote_account_lamports = rent_minimum_balance + pending_rewards + extra_for_withdraw;

    let (vote_pubkey, _authorized_voter, authorized_withdrawer, mut vote_account) =
        create_versioned_test_account_with_authorized(version);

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
    assert_eq!(accounts[0].1.data(), vec![0; version.size()]);
    assert_eq!(accounts[1].1.lamports(), vote_account_lamports);
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
#[allow(clippy::arithmetic_side_effects)]
fn test_withdraw_pending_delegator_rewards_boundary(version: VoteStateVersion) {
    // Withdrawable balance is `lamports - rent_exempt_minimum -
    // pending_delegator_rewards`, and full close is blocked while any rewards
    // are pending (SIMD-0123).
    let rent = Rent::default();
    let rent_minimum_balance = rent.minimum_balance(version.size());

    // Withdraws `withdraw_lamports` from a vote account holding
    // `pending_delegator_rewards`, funded with `surplus_lamports` above the
    // rent-exempt minimum.
    let withdraw_with_pending =
        |pending_delegator_rewards: u64,
         surplus_lamports: u64,
         withdraw_lamports: u64,
         expected_result: Result<(), InstructionError>| {
            let (vote_pubkey, _authorized_voter, authorized_withdrawer, mut vote_account) =
                create_versioned_test_account_with_authorized(version);
            set_pending_delegator_rewards(
                version,
                &mut vote_account,
                &vote_pubkey,
                pending_delegator_rewards,
            );
            vote_account.set_lamports(rent_minimum_balance + surplus_lamports);
            process_instruction_with_conformance_harness(
                VoteProgramFeatures {
                    vote_state_v5: true,
                    ..Default::default()
                },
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
