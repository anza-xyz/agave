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

#[test]
fn test_authorize_voter() {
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

    let features = VoteProgramFeatures::default();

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

#[test]
fn test_authorize_voter_with_bls_bad_proof_of_possession() {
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
            VoteProgramFeatures::default(),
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

// Tests (and essentially documents) BLS pubkey rotation characteristics
// by testing the end-to-end behavior of `Authorize::VoterWithBls` in the
// program.
//
// All rotations reuse the existing authorized voter to simulate an
// operator's desire to only change their BLS pubkey.
//
// TL;DR: Since authorized voter rotations are capped at once per epoch,
// so too are BLS pubkey rotations.
#[test]
fn test_bls_pubkey_rotation() {
    let features = VoteProgramFeatures::default();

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

    // == Same epoch again ==
    // Epoch: 1
    // Leader Schedule Epoch: 2
    //   Rotation fails with `TooSoonToReauthorize`
    //   BLS pubkey is NOT set
    //   34,500 CUs still charged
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
            (sysvar::clock::id(), clock_epoch_1),
        ],
        Err(VoteError::TooSoonToReauthorize.into()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_1)); // <-- Still BLS key 1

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

/// V5 stores a single authorized voter (SIMD-0701). Authorizing a new voter replaces the stored
/// one and its BLS key, and the new voter can act immediately, even before its target epoch.
/// Authorizing again for the same target epoch fails with `TooSoonToReauthorize`.
#[test]
fn test_authorize_voter_with_bls_v5() {
    use solana_vote_program::vote_state::{
        VoteInitV2,
        vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
    };

    let vote_pubkey = solana_pubkey::new_rand();
    let withdrawer = solana_pubkey::new_rand();
    let original_voter = solana_pubkey::new_rand();
    let new_voter = solana_pubkey::new_rand();
    let (original_bls_pubkey, _) = create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let v5 = VoteStateV5::new(
        &VoteInitV2 {
            node_pubkey: solana_pubkey::new_rand(),
            authorized_voter: original_voter,
            authorized_voter_bls_pubkey: original_bls_pubkey,
            authorized_withdrawer: withdrawer,
            ..VoteInitV2::default()
        },
        solana_pubkey::new_rand(),
        solana_pubkey::new_rand(),
        &Clock::default(),
    );
    let mut data = vec![0; VOTE_STATE_V5_SIZE];
    v5.write_account_data(&mut data).unwrap();
    let mut vote_account = Account::new_with_data(
        Rent::default().minimum_balance(VOTE_STATE_V5_SIZE),
        data,
        &id(),
    );

    // Authorizes `authorized` as voter at `epoch` (target epoch `epoch + 2`), signed by `signer`,
    // with a freshly generated BLS key, and returns the resulting account.
    //
    // On success, checks that the stored voter, its target epoch and the BLS key were replaced,
    // and that nothing else in the account changed. On failure, checks the account is untouched.
    let authorize = |vote_account: Account,
                     epoch: u64,
                     authorized: Pubkey,
                     signer: Pubkey,
                     expected_result: Result<(), InstructionError>| {
        let (bls_pubkey, bls_proof_of_possession) =
            create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
        let clock = Clock {
            epoch,
            leader_schedule_epoch: epoch + 1,
            ..Clock::default()
        };
        let accounts = process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::Authorize(
                    authorized,
                    VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                        bls_pubkey,
                        bls_proof_of_possession,
                    }),
                ))
                .unwrap(),
                vec![
                    AccountMeta::new(vote_pubkey, false),
                    AccountMeta::new_readonly(sysvar::clock::id(), false),
                    AccountMeta::new_readonly(signer, true),
                ],
            ),
            vec![
                (vote_pubkey, vote_account.clone()),
                (sysvar::clock::id(), create_sysvar_account(&clock)),
                (signer, Account::default()),
            ],
            expected_result.clone(),
            DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        );
        let result_account = accounts[0].1.clone();

        if expected_result.is_ok() {
            let before = VoteStateV5::from_account_data_unaligned(vote_account.data()).unwrap();
            let after = VoteStateV5::from_account_data_unaligned(result_account.data()).unwrap();
            let target_epoch = epoch + 2;

            assert_eq!(after.authorized_voter().pubkey, authorized);
            assert_eq!(after.authorized_voter().epoch, target_epoch);
            assert_eq!(after.bls_pubkey_compressed, bls_pubkey);
            assert_ne!(after.bls_pubkey_compressed, before.bls_pubkey_compressed);

            // Every other field, the withdrawer included, is preserved.
            let mut expected = before;
            expected
                .set_authorized_voter(target_epoch, authorized)
                .unwrap();
            expected.bls_pubkey_compressed = bls_pubkey;
            assert_eq!(after, expected);
            assert_eq!(after.authorized_withdrawer, withdrawer);
            assert_eq!(result_account.data().len(), VOTE_STATE_V5_SIZE);
        } else {
            assert_eq!(result_account, vote_account);
        }
        result_account
    };

    // Epoch 1: the original voter authorizes `new_voter` for epoch 3.
    vote_account = authorize(vote_account, 1, new_voter, original_voter, Ok(()));

    // Epoch 1: the original voter has been replaced, so it can no longer sign.
    authorize(
        vote_account.clone(),
        1,
        solana_pubkey::new_rand(),
        original_voter,
        Err(InstructionError::MissingRequiredSignature),
    );

    // Epoch 1: `new_voter` is already the authorized voter, but epoch 3 already has a voter.
    // The same holds when the withdrawer signs.
    for signer in [new_voter, withdrawer] {
        authorize(
            vote_account.clone(),
            1,
            solana_pubkey::new_rand(),
            signer,
            Err(VoteError::TooSoonToReauthorize.into()),
        );
    }

    // Epoch 2: an unrelated signer is rejected.
    authorize(
        vote_account.clone(),
        2,
        solana_pubkey::new_rand(),
        solana_pubkey::new_rand(),
        Err(InstructionError::MissingRequiredSignature),
    );

    // Epoch 2: the withdrawer can authorize a voter for epoch 4.
    authorize(
        vote_account.clone(),
        2,
        solana_pubkey::new_rand(),
        withdrawer,
        Ok(()),
    );

    // Epoch 2: `new_voter` can authorize a voter for epoch 4, before its own target epoch.
    authorize(
        vote_account,
        2,
        solana_pubkey::new_rand(),
        new_voter,
        Ok(()),
    );
}
