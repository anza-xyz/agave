use {
    common::{
        VoteProgramFeatures, create_default_clock_account, create_sysvar_account,
        create_test_account, deserialize_vote_state_for_test,
        process_instruction_with_conformance_harness,
        process_instruction_with_conformance_harness_and_cu_check,
    },
    solana_account::{Account, ReadableAccount, state_traits::StateMutWincode as _},
    solana_clock::Clock,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_interface::state::{
        BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoterWithBLSArgs,
    },
    solana_vote_program::{
        id,
        vote_error::VoteError,
        vote_instruction::{VoteInstruction, authorize_checked},
        vote_processor::{
            BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS, DEFAULT_COMPUTE_UNITS,
        },
        vote_state::{
            VoteAuthorize, VoteInit, VoteStateV4, VoteStateVersions,
            create_bls_pubkey_and_proof_of_possession,
        },
    },
    test_case::test_case,
};

mod common;

fn create_default_account() -> Account {
    Account::empty(0, &Pubkey::new_unique())
}

/// Create a V4 vote account with `bls_pubkey_compressed: None`, mirroring
/// what an account looks like after `InitializeAccount` (the v1
/// instruction) but before any BLS pubkey has been registered.
fn create_test_account_no_bls_key() -> (Pubkey, Account) {
    let rent = Rent::default();
    let vote_pubkey = solana_pubkey::new_rand();
    let node_pubkey = solana_pubkey::new_rand();
    let balance = rent.minimum_balance(VoteStateV4::size_of());

    let vote_state = VoteStateV4::new_with_defaults(
        &vote_pubkey,
        &VoteInit {
            node_pubkey,
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    let account = Account::new_data_with_space(
        balance,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap();

    (vote_pubkey, account)
}

#[test_case(false)]
#[test_case(true)]
fn test_authorize_voter(bls_key_rotation: bool) {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    let clock = Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();

    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (sysvar::clock::id(), clock_account.clone()),
        (authorized_voter_pubkey, Account::default()),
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
        bls_key_rotation,
        ..Default::default()
    };

    // should fail, unsigned
    instruction_accounts[0].is_signer = false;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should fail, already set an authorized voter earlier for leader_schedule_epoch == 2
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(VoteError::TooSoonToReauthorize.into()),
    );

    // should pass, verify authorized_voter_pubkey can authorize authorized_voter_pubkey ;)
    instruction_accounts[0].is_signer = false;
    instruction_accounts.push(AccountMeta {
        pubkey: authorized_voter_pubkey,
        is_signer: true,
        is_writable: false,
    });
    let clock = Clock {
        // The authorized voter was set when leader_schedule_epoch == 2, so will
        // take effect when epoch == 3
        epoch: 3,
        leader_schedule_epoch: 4,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    transaction_accounts[1] = (sysvar::clock::id(), clock_account);
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
    instruction_accounts[0].is_signer = true;
    instruction_accounts.pop();
}

#[test]
fn test_authorize_voter_with_bls() {
    agave_logger::setup();
    let (vote_pubkey, vote_account) = create_test_account();
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    let clock = Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    ))
    .unwrap();

    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (sysvar::clock::id(), clock_account.clone()),
        (authorized_voter_pubkey, Account::default()),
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

    let features = VoteProgramFeatures::default();

    // Legacy authorization is accepted when the account has no BLS key.
    let (new_vote_pubkey, vote_account_no_bls_key) = create_test_account_no_bls_key();
    let new_authorized_voter_pubkey = solana_pubkey::new_rand();
    let old_instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        new_authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &old_instruction_data,
            vec![
                AccountMeta {
                    pubkey: new_vote_pubkey,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: sysvar::clock::id(),
                    is_signer: false,
                    is_writable: false,
                },
            ],
        ),
        vec![
            (new_vote_pubkey, vote_account_no_bls_key),
            (sysvar::clock::id(), clock_account.clone()),
            (new_authorized_voter_pubkey, Account::default()),
        ],
        Ok(()),
    );
    // However, once the BLS key is set, the old instruction should be rejected
    let (new_vote_pubkey, vote_account_with_bls_key) = create_test_account();
    let new_authorized_voter_pubkey = solana_pubkey::new_rand();
    let old_instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        new_authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &old_instruction_data,
            vec![
                AccountMeta {
                    pubkey: new_vote_pubkey,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: sysvar::clock::id(),
                    is_signer: false,
                    is_writable: false,
                },
            ],
        ),
        vec![
            (new_vote_pubkey, vote_account_with_bls_key),
            (sysvar::clock::id(), clock_account),
            (new_authorized_voter_pubkey, Account::default()),
        ],
        Err(InstructionError::InvalidInstructionData),
    );

    // should fail, unsigned
    instruction_accounts[0].is_signer = false;
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(
        vote_state.as_ref_v4().bls_pubkey_compressed,
        Some(bls_pubkey)
    );

    // should fail, already set an authorized voter earlier for leader_schedule_epoch == 2
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(VoteError::TooSoonToReauthorize.into()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );

    // should pass, verify authorized_voter_pubkey can authorize authorized_voter_pubkey
    // while rotating to a new BLS pubkey
    let (new_bls_pubkey, new_bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey: new_bls_pubkey,
            bls_proof_of_possession: new_bls_proof_of_possession,
        }),
    ))
    .unwrap();
    instruction_accounts[0].is_signer = false;
    instruction_accounts.push(AccountMeta {
        pubkey: authorized_voter_pubkey,
        is_signer: true,
        is_writable: false,
    });
    let clock = Clock {
        // The authorized voter was set when leader_schedule_epoch == 2, so will
        // take effect when epoch == 3
        epoch: 3,
        leader_schedule_epoch: 4,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    transaction_accounts[1] = (sysvar::clock::id(), clock_account);
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(
        vote_state.as_ref_v4().bls_pubkey_compressed,
        Some(new_bls_pubkey)
    );
    instruction_accounts[0].is_signer = true;
    instruction_accounts.pop();
}

#[test_case(false)]
#[test_case(true)]
fn test_authorize_voter_with_bls_bad_proof_of_possession(bls_key_rotation: bool) {
    let (vote_pubkey, vote_account) = create_test_account();
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    let clock = Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (sysvar::clock::id(), clock_account),
        (authorized_voter_pubkey, Account::default()),
    ];
    let instruction_accounts = vec![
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

    // Proof of possession verification CUs are charged even on failure.
    let fail_with_bls_args = |bls_pubkey, bls_proof_of_possession| {
        let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
            authorized_voter_pubkey,
            VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                bls_pubkey,
                bls_proof_of_possession,
            }),
        ))
        .unwrap();
        process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures {
                bls_key_rotation,
                ..Default::default()
            },
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            transaction_accounts.clone(),
            Err(InstructionError::InvalidArgument),
            DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        );
    };

    // Should fail - all-zero BLS pubkey and proof of possession.
    fail_with_bls_args(
        [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [0u8; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - garbage BLS pubkey and proof of possession.
    fail_with_bls_args(
        [1u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [2u8; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - random garbage BLS pubkey and proof of possession.
    fail_with_bls_args(
        [0xAB; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [0xCD; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - valid BLS pubkey but proof of possession for the wrong
    // vote account (replay).
    let other_vote_pubkey = Pubkey::new_unique();
    let (other_bls_pubkey, other_bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&other_vote_pubkey);
    fail_with_bls_args(other_bls_pubkey, other_bls_proof_of_possession);
}

#[test_case(false)]
#[test_case(true)]
fn test_bls_pubkey_rotation(bls_key_rotation: bool) {
    let features = VoteProgramFeatures {
        bls_key_rotation,
        ..Default::default()
    };

    // Start out with no BLS pubkey set.
    // Authorized voter is already set to vote pubkey.
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let authorized_voter = vote_pubkey;

    // Two distinct BLS keypairs for rotation.
    let (bls_1, pop_1) = create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let (bls_2, pop_2) = create_bls_pubkey_and_proof_of_possession(&vote_pubkey);

    let ix_accounts = vec![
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

    // Epoch: 1
    // Leader Schedule Epoch: 2
    //   Rotation schedules for target epoch 3
    //   BLS pubkey is set immediately
    let clock_epoch_1 = create_sysvar_account(&Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    });
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                authorized_voter,
                VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                    bls_pubkey: bls_1,
                    bls_proof_of_possession: pop_1,
                }),
            ))
            .unwrap(),
            ix_accounts.clone(),
        ),
        vec![
            (vote_pubkey, vote_account),
            (sysvar::clock::id(), clock_epoch_1.clone()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_1));

    // The second rotation in epoch 1 replaces the pending voter for epoch 3
    // only after feature activation. Both paths pay for proof verification.
    let replacement_voter = Pubkey::new_unique();
    let rotation = wincode::serialize(&VoteInstruction::Authorize(
        replacement_voter,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey: bls_2,
            bls_proof_of_possession: pop_2,
        }),
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &rotation, ix_accounts.clone()),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::clock::id(), clock_epoch_1.clone()),
        ],
        if bls_key_rotation {
            Ok(())
        } else {
            Err(VoteError::TooSoonToReauthorize.into())
        },
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    let v4 = v4.as_ref_v4();
    let (expected_bls, expected_voter) = if bls_key_rotation {
        (bls_2, replacement_voter)
    } else {
        (bls_1, authorized_voter)
    };
    assert_eq!(v4.bls_pubkey_compressed, Some(expected_bls));
    assert_eq!(
        v4.authorized_voters.get_authorized_voter(1),
        Some(authorized_voter)
    );
    assert_eq!(
        v4.authorized_voters.get_authorized_voter(2),
        Some(authorized_voter)
    );
    assert_eq!(
        v4.authorized_voters.get_authorized_voter(3),
        Some(expected_voter)
    );

    // The pending voter cannot authorize another rotation before epoch 3.
    let mut pending_signed = ix_accounts.clone();
    pending_signed[0].is_signer = false;
    pending_signed.push(AccountMeta::new_readonly(replacement_voter, true));
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &rotation, pending_signed),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::clock::id(), clock_epoch_1),
            (replacement_voter, Account::default()),
        ],
        Err(InstructionError::MissingRequiredSignature),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );

    // == New epoch ==
    // Epoch: 2
    // Leader Schedule Epoch: 3
    //   Rotation schedules for target epoch 4
    //   BLS pubkey is set immediately
    let clock_epoch_2 = create_sysvar_account(&Clock {
        epoch: 2,
        leader_schedule_epoch: 3,
        ..Clock::default()
    });
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                authorized_voter,
                VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                    bls_pubkey: bls_2,
                    bls_proof_of_possession: pop_2,
                }),
            ))
            .unwrap(),
            ix_accounts.clone(),
        ),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::clock::id(), clock_epoch_2),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_2)); // <-- Now BLS key 2
}

#[test]
fn test_authorize_withdrawer() {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let authorized_withdrawer_pubkey = solana_pubkey::new_rand();
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_withdrawer_pubkey,
        VoteAuthorize::Withdrawer,
    ))
    .unwrap();
    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (sysvar::clock::id(), create_default_clock_account()),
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

    // should fail, unsigned
    instruction_accounts[0].is_signer = false;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should pass, verify authorized_withdrawer can authorize authorized_withdrawer ;)
    instruction_accounts[0].is_signer = false;
    instruction_accounts.push(AccountMeta {
        pubkey: authorized_withdrawer_pubkey,
        is_signer: true,
        is_writable: false,
    });
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should pass, verify authorized_withdrawer can authorize a new authorized_voter
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    transaction_accounts.push((authorized_voter_pubkey, Account::default()));
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
}

#[test]
fn test_vote_authorize_checked() {
    let vote_pubkey = Pubkey::new_unique();
    let authorized_pubkey = Pubkey::new_unique();
    let new_authorized_pubkey = Pubkey::new_unique();

    let features = VoteProgramFeatures::default();
    let transaction_accounts = vec![
        (
            vote_pubkey,
            Account {
                owner: id(),
                ..Account::default()
            },
        ),
        (
            sysvar::clock::id(),
            create_sysvar_account(&Clock::default()),
        ),
        (authorized_pubkey, Account::default()),
        (new_authorized_pubkey, Account::default()),
    ];

    // Test with vanilla authorize accounts
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    );
    instruction.accounts = instruction.accounts[0..2].to_vec();
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingAccount),
    );

    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::Withdrawer,
    );
    instruction.accounts = instruction.accounts[0..2].to_vec();
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingAccount),
    );

    // Test with non-signing new_authorized_pubkey
    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    );
    instruction.accounts[3] = AccountMeta::new_readonly(new_authorized_pubkey, false);
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );

    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::Withdrawer,
    );
    instruction.accounts[3] = AccountMeta::new_readonly(new_authorized_pubkey, false);
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );

    // Test with new_authorized_pubkey signer
    let default_authorized_pubkey = Pubkey::default();
    let vote_state = VoteStateV4::new_with_defaults(
        &vote_pubkey,
        &VoteInit {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: default_authorized_pubkey,
            authorized_withdrawer: default_authorized_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    let vote_account = Account::new_data_with_space(
        100,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap();
    let clock_address = sysvar::clock::id();
    let clock_account = create_sysvar_account(&Clock::default());
    let authorized_account = create_default_account();
    let new_authorized_account = create_default_account();
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (clock_address, clock_account),
        (default_authorized_pubkey, authorized_account),
        (new_authorized_pubkey, new_authorized_account),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: clock_address,
            is_signer: false,
            is_writable: false,
        },
        AccountMeta {
            pubkey: default_authorized_pubkey,
            is_signer: true,
            is_writable: false,
        },
        AccountMeta {
            pubkey: new_authorized_pubkey,
            is_signer: true,
            is_writable: false,
        },
    ];
    let (authorize_type, expected_cus) = (
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::AuthorizeChecked(authorize_type)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
        expected_cus,
    );
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::AuthorizeChecked(
                VoteAuthorize::Withdrawer,
            ))
            .unwrap(),
            instruction_accounts,
        ),
        transaction_accounts,
        Ok(()),
    );
}

#[test]
fn test_authorize_preserves_collectors_and_pending_delegator_rewards() {
    let vote_pubkey = solana_pubkey::new_rand();
    let inflation_rewards_collector = solana_pubkey::new_rand();
    let block_revenue_collector = solana_pubkey::new_rand();
    let pending_delegator_rewards = 1_000;

    let mut vote_state = VoteStateV4::new_with_defaults(
        &vote_pubkey,
        &VoteInit {
            node_pubkey: solana_pubkey::new_rand(),
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    vote_state.inflation_rewards_collector = inflation_rewards_collector;
    vote_state.block_revenue_collector = block_revenue_collector;
    vote_state.pending_delegator_rewards = pending_delegator_rewards;
    let vote_account = Account::new_data_with_space(
        Rent::default().minimum_balance(VoteStateV4::size_of()) + pending_delegator_rewards,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap();

    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);

    for (vote_authorize, expected_cus) in [
        (VoteAuthorize::Voter, DEFAULT_COMPUTE_UNITS),
        (VoteAuthorize::Withdrawer, DEFAULT_COMPUTE_UNITS),
        (
            VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                bls_pubkey,
                bls_proof_of_possession,
            }),
            DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        ),
    ] {
        let accounts = process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::Authorize(
                    solana_pubkey::new_rand(),
                    vote_authorize,
                ))
                .unwrap(),
                vec![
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
                ],
            ),
            vec![
                (vote_pubkey, vote_account.clone()),
                (sysvar::clock::id(), create_default_clock_account()),
            ],
            Ok(()),
            expected_cus,
        );

        let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
        assert_eq!(
            vote_state.as_ref_v4().inflation_rewards_collector,
            inflation_rewards_collector,
        );
        assert_eq!(
            vote_state.as_ref_v4().block_revenue_collector,
            block_revenue_collector,
        );
        assert_eq!(
            vote_state.as_ref_v4().pending_delegator_rewards,
            pending_delegator_rewards,
        );
    }
}
