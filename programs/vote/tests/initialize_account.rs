use {
    common::{
        VoteProgramFeatures, create_default_clock_account, create_default_rent_account,
        create_sysvar_account, deserialize_vote_state_for_test,
        process_instruction_with_conformance_harness,
        process_instruction_with_conformance_harness_and_cu_check, vote_state_size_of,
    },
    solana_account::{Account, ReadableAccount},
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_interface::state::{
        BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE,
    },
    solana_vote_program::{
        id,
        vote_instruction::{CreateVoteAccountConfig, VoteInstruction, create_account_with_config},
        vote_processor::{
            BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS, DEFAULT_COMPUTE_UNITS,
        },
        vote_state::{
            self, VoteInit, VoteInitV2, VoteStateV4, create_bls_pubkey_and_proof_of_possession,
        },
    },
    test_case::test_matrix,
};

mod common;

#[test_matrix(
    [false, true],
    [false, true]
)]
#[allow(clippy::arithmetic_side_effects)]
fn test_initialize_vote_account(block_revenue_sharing: bool, vote_account_initialize_v2: bool) {
    let vote_pubkey = solana_pubkey::new_rand();
    let vote_account = Account::new_with_data(100, vec![0; vote_state_size_of()], &id());
    let node_pubkey = solana_pubkey::new_rand();
    let node_account = Account::default();
    let instruction_data = wincode::serialize(&VoteInstruction::InitializeAccount(VoteInit {
        node_pubkey,
        authorized_voter: vote_pubkey,
        authorized_withdrawer: vote_pubkey,
        commission: 0,
    }))
    .unwrap();
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::rent::id(),
            is_signer: false,
            is_writable: false,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
        AccountMeta {
            pubkey: node_pubkey,
            is_signer: true,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        block_revenue_sharing,
        vote_account_initialize_v2,
    };

    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, vote_account.clone()),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
            (node_pubkey, node_account.clone()),
        ],
        Ok(()),
    );

    // reinit should fail
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
            (node_pubkey, accounts[3].1.clone()),
        ],
        Err(InstructionError::AccountAlreadyInitialized),
    );

    // init should fail, account is too big
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (
                vote_pubkey,
                Account::new_with_data(100, vec![0; 2 * vote_state_size_of()], &id()),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
            (node_pubkey, node_account.clone()),
        ],
        Err(InstructionError::InvalidAccountData),
    );

    // init should fail, node_pubkey didn't sign the transaction
    instruction_accounts[3].is_signer = false;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, vote_account),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
            (node_pubkey, node_account),
        ],
        Err(InstructionError::MissingRequiredSignature),
    );
}

#[test_matrix(
    [false, true],
    [false, true]
)]
#[allow(clippy::arithmetic_side_effects)]
fn test_initialize_vote_account_v2(block_revenue_sharing: bool, vote_account_initialize_v2: bool) {
    let vote_pubkey = solana_pubkey::new_rand();
    let vote_account = Account::new_with_data(100, vec![0; vote_state_size_of()], &id());
    let node_pubkey = solana_pubkey::new_rand();
    let node_account = Account::default();
    let authorized_voter = solana_pubkey::new_rand();
    let authorized_withdrawer = solana_pubkey::new_rand();
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let inflation_rewards_collector = solana_pubkey::new_rand();
    let inflation_rewards_collector_account =
        Account::empty(0, &solana_sdk_ids::system_program::id());
    let block_revenue_collector = solana_pubkey::new_rand();
    let block_revenue_collector_account = Account::empty(0, &solana_sdk_ids::system_program::id());
    let inflation_rewards_commission_bps = 1_234;
    let block_revenue_commission_bps = 5_678;
    let vote_init = VoteInitV2 {
        node_pubkey,
        authorized_voter,
        authorized_voter_bls_pubkey: bls_pubkey,
        authorized_voter_bls_proof_of_possession: bls_proof_of_possession,
        authorized_withdrawer,
        inflation_rewards_commission_bps,
        block_revenue_commission_bps,
    };
    let instruction_data =
        wincode::serialize(&VoteInstruction::InitializeAccountV2(vote_init)).unwrap();
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: node_pubkey,
            is_signer: true,
            is_writable: false,
        },
        AccountMeta {
            pubkey: inflation_rewards_collector,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: block_revenue_collector,
            is_signer: false,
            is_writable: true,
        },
    ];

    let features = VoteProgramFeatures {
        block_revenue_sharing,
        vote_account_initialize_v2,
    };

    let all_v2_features_enabled = block_revenue_sharing && vote_account_initialize_v2;

    // If any v2 feature is disabled, the new instruction should be rejected
    if !all_v2_features_enabled {
        process_instruction_with_conformance_harness(
            features,
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            vec![
                (vote_pubkey, vote_account),
                (node_pubkey, node_account),
                (
                    inflation_rewards_collector,
                    inflation_rewards_collector_account,
                ),
                (block_revenue_collector, block_revenue_collector_account),
                (sysvar::rent::id(), create_default_rent_account().into()),
                (sysvar::clock::id(), create_default_clock_account().into()),
            ],
            Err(InstructionError::InvalidInstructionData),
        );
        return;
    }

    // Verify every field in the V4 state matches VoteInitV2 and the
    // collector accounts.
    let assert_v4_fields = |vote_account: &Account,
                            expected_inflation_rewards_collector: Pubkey,
                            expected_block_revenue_collector: Pubkey| {
        let v4 = deserialize_vote_state_for_test(vote_account.data(), &vote_pubkey);
        let v4 = v4.as_ref_v4();
        assert_eq!(v4.node_pubkey, node_pubkey);
        assert_eq!(v4.authorized_withdrawer, authorized_withdrawer);
        assert_eq!(v4.bls_pubkey_compressed, Some(bls_pubkey));
        assert_eq!(
            v4.inflation_rewards_commission_bps,
            inflation_rewards_commission_bps
        );
        assert_eq!(
            v4.inflation_rewards_collector,
            expected_inflation_rewards_collector
        );
        assert_eq!(
            v4.block_revenue_commission_bps,
            block_revenue_commission_bps
        );
        assert_eq!(v4.block_revenue_collector, expected_block_revenue_collector);
        assert_eq!(v4.pending_delegator_rewards, 0);
        assert!(v4.votes.is_empty());
        assert!(v4.epoch_credits.is_empty());
        assert_eq!(v4.root_slot, None);
    };

    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_v4_fields(
        &accounts[0].1,
        inflation_rewards_collector,
        block_revenue_collector,
    );

    // reinit should fail, and the existing state must be untouched
    let reinit_instruction_data =
        wincode::serialize(&VoteInstruction::InitializeAccountV2(VoteInitV2 {
            inflation_rewards_commission_bps: 4_321,
            block_revenue_commission_bps: 8_765,
            ..vote_init
        }))
        .unwrap();
    let reinit_accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &reinit_instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (node_pubkey, accounts[1].1.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::AccountAlreadyInitialized),
    );
    assert_eq!(reinit_accounts[0].1.data(), accounts[0].1.data());

    // init should fail, account is too big
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (
                vote_pubkey,
                Account::new_with_data(100, vec![0; 2 * vote_state_size_of()], &id()),
            ),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::InvalidAccountData),
    );

    // init should fail, not a valid vote state
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (
                vote_pubkey,
                Account::new_with_data(100, vec![0xFF; vote_state_size_of()], &id()),
            ),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::InvalidAccountData),
    );

    // init should fail, node_pubkey didn't sign the transaction
    instruction_accounts[1].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::MissingRequiredSignature),
    );
    assert_eq!(accounts[0].1.data(), vote_account.data()); // Still uninitialized
    instruction_accounts[1].is_signer = true;

    // init should fail, fewer than 4 instruction accounts
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts[..3].to_vec()),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::MissingAccount),
    );

    // init should pass with the inflation rewards collector aliased to the
    // vote account.
    let mut aliased_instruction_accounts = instruction_accounts.clone();
    aliased_instruction_accounts[2].pubkey = vote_pubkey;
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, aliased_instruction_accounts),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_v4_fields(&accounts[0].1, vote_pubkey, block_revenue_collector);

    // init should pass with the block revenue collector aliased to the vote
    // account.
    let mut aliased_instruction_accounts = instruction_accounts.clone();
    aliased_instruction_accounts[3].pubkey = vote_pubkey;
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, aliased_instruction_accounts),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_v4_fields(&accounts[0].1, inflation_rewards_collector, vote_pubkey);

    // init should pass with both collectors aliased to the vote account.
    let mut aliased_instruction_accounts = instruction_accounts.clone();
    aliased_instruction_accounts[2].pubkey = vote_pubkey;
    aliased_instruction_accounts[3].pubkey = vote_pubkey;
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, aliased_instruction_accounts),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account.clone()),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_v4_fields(&accounts[0].1, vote_pubkey, vote_pubkey);

    // init should pass with both collectors aliased to the same external
    // account.
    let mut aliased_instruction_accounts = instruction_accounts.clone();
    aliased_instruction_accounts[2].pubkey = inflation_rewards_collector;
    aliased_instruction_accounts[3].pubkey = inflation_rewards_collector;
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, aliased_instruction_accounts),
        vec![
            (vote_pubkey, vote_account),
            (node_pubkey, node_account),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account,
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_v4_fields(
        &accounts[0].1,
        inflation_rewards_collector,
        inflation_rewards_collector,
    );
}

#[test]
fn test_initialize_vote_account_v2_bad_proof_of_possession() {
    let vote_pubkey = solana_pubkey::new_rand();
    let vote_account = Account::new_with_data(100, vec![0; VoteStateV4::size_of()], &id());
    let node_pubkey = solana_pubkey::new_rand();
    let node_account = Account::default();
    let inflation_rewards_collector = solana_pubkey::new_rand();
    let inflation_rewards_collector_account =
        Account::empty(0, &solana_sdk_ids::system_program::id());
    let block_revenue_collector = solana_pubkey::new_rand();
    let block_revenue_collector_account = Account::empty(0, &solana_sdk_ids::system_program::id());
    let instruction_with_bad_pop =
        wincode::serialize(&VoteInstruction::InitializeAccountV2(VoteInitV2 {
            node_pubkey,
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            authorized_voter_bls_pubkey: [1u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            authorized_voter_bls_proof_of_possession: [2u8;
                BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
            ..Default::default()
        }))
        .unwrap();
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: node_pubkey,
            is_signer: true,
            is_writable: false,
        },
        AccountMeta {
            pubkey: inflation_rewards_collector,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: block_revenue_collector,
            is_signer: false,
            is_writable: true,
        },
    ];
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        VoteProgramFeatures::all_enabled(),
        Instruction::new_with_bytes(id(), &instruction_with_bad_pop, instruction_accounts),
        vec![
            (vote_pubkey, vote_account.clone()),
            (node_pubkey, node_account),
            (
                inflation_rewards_collector,
                inflation_rewards_collector_account.clone(),
            ),
            (
                block_revenue_collector,
                block_revenue_collector_account.clone(),
            ),
            (sysvar::rent::id(), create_default_rent_account().into()),
            (sysvar::clock::id(), create_default_clock_account().into()),
        ],
        Err(InstructionError::InvalidArgument),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    assert_eq!(accounts[0].1.data(), vote_account.data()); // Still uninitialized
}

#[test]
fn test_initialize_vote_account_v2_bad_collector() {
    // Per SIMD-0464, both collector accounts are validated with the same
    // checks as `UpdateCommissionCollector` (SIMD-0232).
    const INFLATION_REWARDS_COLLECTOR_INDEX: usize = 2;
    const BLOCK_REVENUE_COLLECTOR_INDEX: usize = 3;

    let rent = Rent::default();
    let vote_pubkey = solana_pubkey::new_rand();
    let vote_account = Account::new_with_data(
        rent.minimum_balance(VoteStateV4::size_of()),
        vec![0; VoteStateV4::size_of()],
        &id(),
    );
    let node_pubkey = solana_pubkey::new_rand();
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let instruction_data = wincode::serialize(&VoteInstruction::InitializeAccountV2(VoteInitV2 {
        node_pubkey,
        authorized_voter: vote_pubkey,
        authorized_withdrawer: vote_pubkey,
        authorized_voter_bls_pubkey: bls_pubkey,
        authorized_voter_bls_proof_of_possession: bls_proof_of_possession,
        ..Default::default()
    }))
    .unwrap();
    let valid_collector_account = || {
        Account::empty(
            rent.minimum_balance(0),
            &solana_sdk_ids::system_program::id(),
        )
    };

    // Transaction accounts are ordered to match the instruction accounts.
    let transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (node_pubkey, Account::default()),
        (solana_pubkey::new_rand(), valid_collector_account()),
        (solana_pubkey::new_rand(), valid_collector_account()),
        (sysvar::rent::id(), create_sysvar_account(&rent).into()),
        (sysvar::clock::id(), create_default_clock_account().into()),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: node_pubkey,
            is_signer: true,
            is_writable: false,
        },
        AccountMeta {
            pubkey: transaction_accounts[INFLATION_REWARDS_COLLECTOR_INDEX].0,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: transaction_accounts[BLOCK_REVENUE_COLLECTOR_INDEX].0,
            is_signer: false,
            is_writable: true,
        },
    ];

    // Collector checks run before proof of possession verification, so only
    // the default CUs are charged.
    let fail_with_bad_collector =
        |collector_index: usize,
         collector_account: Account,
         collector_is_writable: bool,
         expected_error: InstructionError| {
            let mut transaction_accounts = transaction_accounts.clone();
            transaction_accounts[collector_index].1 = collector_account;
            let mut instruction_accounts = instruction_accounts.clone();
            instruction_accounts[collector_index].is_writable = collector_is_writable;
            let accounts = process_instruction_with_conformance_harness(
                VoteProgramFeatures::all_enabled(),
                Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts),
                transaction_accounts,
                Err(expected_error),
            );
            assert_eq!(accounts[0].1.data(), vote_account.data()); // Still uninitialized
        };

    for collector_index in [
        INFLATION_REWARDS_COLLECTOR_INDEX,
        BLOCK_REVENUE_COLLECTOR_INDEX,
    ] {
        // Should fail - collector not system program owned.
        fail_with_bad_collector(
            collector_index,
            Account::empty(rent.minimum_balance(0), &Pubkey::new_unique()),
            true,
            InstructionError::InvalidAccountOwner,
        );

        // Should fail - collector not rent-exempt.
        fail_with_bad_collector(
            collector_index,
            Account::empty(0, &solana_sdk_ids::system_program::id()),
            true,
            InstructionError::InsufficientFunds,
        );

        // Should fail - collector not writable (reserved account check).
        fail_with_bad_collector(
            collector_index,
            valid_collector_account(),
            false,
            InstructionError::InvalidArgument,
        );
    }
}

#[test]
fn test_create_account_vote_state_1_14_11() {
    let node_pubkey = Pubkey::new_unique();
    let vote_pubkey = Pubkey::new_unique();
    let instructions = create_account_with_config(
        &node_pubkey,
        &vote_pubkey,
        &VoteInit {
            node_pubkey,
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        101,
        CreateVoteAccountConfig {
            space: vote_state::VoteState1_14_11::size_of() as u64,
            ..CreateVoteAccountConfig::default()
        },
    );
    // grab the `space` value from SystemInstruction::CreateAccount by directly indexing, for
    // expediency
    let space = usize::from_le_bytes(instructions[0].data[12..20].try_into().unwrap());
    assert_eq!(space, vote_state::VoteState1_14_11::size_of());
    let empty_vote_account = Account::new_with_data(101, vec![0; space], &id());

    let transaction_accounts = vec![
        (vote_pubkey, empty_vote_account),
        (node_pubkey, Account::default()),
        (sysvar::clock::id(), create_default_clock_account().into()),
        (sysvar::rent::id(), create_default_rent_account().into()),
    ];

    // should fail, since VoteState1_14_11 isn't supported anymore
    process_instruction_with_conformance_harness(
        VoteProgramFeatures {
            ..Default::default()
        },
        instructions[1].clone(),
        transaction_accounts,
        Err(InstructionError::InvalidAccountData),
    );
}

#[test]
fn test_create_account_vote_state_current() {
    let node_pubkey = Pubkey::new_unique();
    let vote_pubkey = Pubkey::new_unique();
    let instructions = create_account_with_config(
        &node_pubkey,
        &vote_pubkey,
        &VoteInit {
            node_pubkey,
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        101,
        CreateVoteAccountConfig {
            space: vote_state_size_of() as u64,
            ..CreateVoteAccountConfig::default()
        },
    );
    // grab the `space` value from SystemInstruction::CreateAccount by directly indexing, for
    // expediency
    let space = usize::from_le_bytes(instructions[0].data[12..20].try_into().unwrap());
    assert_eq!(space, vote_state_size_of());
    let empty_vote_account = Account::new_with_data(101, vec![0; space], &id());

    let transaction_accounts = vec![
        (vote_pubkey, empty_vote_account),
        (node_pubkey, Account::default()),
        (sysvar::clock::id(), create_default_clock_account().into()),
        (sysvar::rent::id(), create_default_rent_account().into()),
    ];

    process_instruction_with_conformance_harness(
        VoteProgramFeatures {
            ..Default::default()
        },
        instructions[1].clone(),
        transaction_accounts,
        Ok(()),
    );
}
