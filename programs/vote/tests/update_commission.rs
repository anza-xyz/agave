use {
    common::{
        VoteProgramFeatures, VoteStateVersion, create_sysvar_account,
        create_versioned_test_account_with_authorized,
        create_versioned_test_account_with_provided_authorized, deserialize_vote_state,
        deserialize_vote_state_for_test, process_instruction_with_conformance_harness,
    },
    solana_account::{Account, ReadableAccount},
    solana_clock::Clock,
    solana_epoch_schedule::EpochSchedule,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_interface::instruction::CommissionKind,
    solana_vote_program::{
        id,
        vote_instruction::VoteInstruction,
        vote_state::{VoteInit, VoteStateV3, VoteStateV4, VoteStateVersions},
    },
    test_case::test_case,
};

mod common;

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_commission(version: VoteStateVersion) {
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(version);
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommission(42)).unwrap();
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (authorized_withdrawer, Account::default()),
        // Add the sysvar accounts so they're in the cache for mock processing
        (
            sysvar::clock::id(),
            create_sysvar_account(&Clock::default()),
        ),
        (
            sysvar::epoch_schedule::id(),
            create_sysvar_account(&EpochSchedule::without_warmup()),
        ),
    ];
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        vote_state_v5: true,
        ..Default::default()
    };

    let (original_inflation_rewards_collector, original_block_revenue_collector) = {
        let vote_state = deserialize_vote_state(transaction_accounts[0].1.data(), &vote_pubkey);
        (
            *vote_state.inflation_rewards_collector(),
            *vote_state.block_revenue_collector(),
        )
    };

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::UpdateCommission(200)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(vote_state.inflation_rewards_commission_bps(), 20_000);
    // Collectors are untouched.
    assert_eq!(
        vote_state.inflation_rewards_collector(),
        &original_inflation_rewards_collector,
    );
    assert_eq!(
        vote_state.block_revenue_collector(),
        &original_block_revenue_collector,
    );

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(vote_state.inflation_rewards_commission_bps(), 4_200);

    // should fail, authorized_withdrawer didn't sign the transaction
    instruction_accounts[1].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts),
        transaction_accounts,
        Err(InstructionError::MissingRequiredSignature),
    );
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(vote_state.inflation_rewards_commission_bps(), 0);
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_commission_conversions_to_bps(version: VoteStateVersion) {
    // Commission is stored in basis points (multiplied by 100), as per
    // SIMD-0185.
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(version);
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (authorized_withdrawer, Account::default()),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    for (commission, expected_bps) in [
        (0, 0),
        (1, 100),
        (5, 500),
        (10, 1_000),
        (25, 2_500),
        (50, 5_000),
        (75, 7_500),
        (100, 10_000),
        (255, 25_500),
    ] {
        let accounts = process_instruction_with_conformance_harness(
            VoteProgramFeatures {
                vote_state_v5: true,
                ..Default::default()
            },
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::UpdateCommission(commission)).unwrap(),
                instruction_accounts.clone(),
            ),
            transaction_accounts.clone(),
            Ok(()),
        );
        let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
        assert_eq!(vote_state.inflation_rewards_commission_bps(), expected_bps);
    }
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_commission_bps(version: VoteStateVersion) {
    // Test UpdateCommissionBps instruction (SIMD-0291).
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(version);

    let transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (authorized_withdrawer, Account::default()),
    ];

    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures::all_enabled();

    let get_commission_bps = |vote_account: &Account, kind: &CommissionKind| {
        let vote_state = deserialize_vote_state(vote_account.data(), &vote_pubkey);
        match kind {
            CommissionKind::InflationRewards => vote_state.inflation_rewards_commission_bps(),
            CommissionKind::BlockRevenue => vote_state.block_revenue_commission_bps(),
        }
    };

    let original_commission_bps =
        get_commission_bps(&vote_account, &CommissionKind::InflationRewards);

    let commission_bps = 200; // 2%

    for kind in [
        CommissionKind::InflationRewards,
        CommissionKind::BlockRevenue,
    ] {
        let other_kind = match kind {
            CommissionKind::InflationRewards => CommissionKind::BlockRevenue,
            CommissionKind::BlockRevenue => CommissionKind::InflationRewards,
        };

        // Get the original commission for the other kind.
        let original_other_commission_bps = get_commission_bps(&vote_account, &other_kind);

        let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionBps {
            commission_bps,
            kind: kind.clone(),
        })
        .unwrap();

        // Should pass.
        let accounts = process_instruction_with_conformance_harness(
            features,
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            transaction_accounts.clone(),
            Ok(()),
        );
        assert_eq!(get_commission_bps(&accounts[0].1, &kind), commission_bps);

        // Verify the other commission kind was not affected.
        assert_eq!(
            get_commission_bps(&accounts[0].1, &other_kind),
            original_other_commission_bps,
        );

        // Same value - should pass.
        let accounts = process_instruction_with_conformance_harness(
            features,
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            vec![
                (vote_pubkey, accounts[0].1.clone()),
                (authorized_withdrawer, accounts[1].1.clone()),
            ],
            Ok(()),
        );
        assert_eq!(get_commission_bps(&accounts[0].1, &kind), commission_bps);

        // Verify the other commission kind is still unchanged.
        assert_eq!(
            get_commission_bps(&accounts[0].1, &other_kind),
            original_other_commission_bps,
        );
    }

    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionBps {
        commission_bps,
        kind: CommissionKind::InflationRewards,
    })
    .unwrap();

    // Should fail - `CommissionKind::BlockRevenue` disallowed (SIMD-0123 disabled).
    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures {
            block_revenue_sharing: false,
            ..features
        },
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::UpdateCommissionBps {
                commission_bps,
                kind: CommissionKind::BlockRevenue,
            })
            .unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Err(InstructionError::InvalidInstructionData),
    );
    let stored_commission_bps = get_commission_bps(&accounts[0].1, &CommissionKind::BlockRevenue);
    assert_eq!(stored_commission_bps, 0); // BlockRevenue starts at 0
    assert_ne!(stored_commission_bps, commission_bps); // New value not set

    // Should fail - authorized withdrawer didn't sign the transaction.
    let mut unsigned_instruction_accounts = instruction_accounts;
    unsigned_instruction_accounts[1].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, unsigned_instruction_accounts),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    let stored_commission_bps =
        get_commission_bps(&accounts[0].1, &CommissionKind::InflationRewards);
    assert_eq!(stored_commission_bps, original_commission_bps); // Matches original
    assert_ne!(stored_commission_bps, commission_bps); // New value not set

    // Should fail - wrong signature for authorized withdrawer.
    let wrong_signer = Pubkey::new_unique();
    let mut wrong_signer_transaction_accounts = transaction_accounts;
    wrong_signer_transaction_accounts.push((wrong_signer, Account::default()));
    let wrong_signer_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: wrong_signer,
            is_signer: true,
            is_writable: false,
        },
    ];
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, wrong_signer_instruction_accounts),
        wrong_signer_transaction_accounts,
        Err(InstructionError::MissingRequiredSignature),
    );
    let stored_commission_bps =
        get_commission_bps(&accounts[0].1, &CommissionKind::InflationRewards);
    assert_eq!(stored_commission_bps, original_commission_bps); // Matches original
    assert_ne!(stored_commission_bps, commission_bps); // New value not set
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_commission_bps_sequential_updates(version: VoteStateVersion) {
    // Unlike `UpdateCommission`, SIMD-0291 has no timing restrictions (per
    // SIMD-0249). Updates are always allowed regardless of epoch position.
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, mut vote_account) =
        create_versioned_test_account_with_authorized(version);
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    let mut commission_bps_roundtrip = |commission_bps: u16| {
        for kind in [
            CommissionKind::InflationRewards,
            CommissionKind::BlockRevenue,
        ] {
            let accounts = process_instruction_with_conformance_harness(
                VoteProgramFeatures::all_enabled(),
                Instruction::new_with_bytes(
                    id(),
                    &wincode::serialize(&VoteInstruction::UpdateCommissionBps {
                        commission_bps,
                        kind,
                    })
                    .unwrap(),
                    instruction_accounts.clone(),
                ),
                vec![
                    (vote_pubkey, vote_account.clone()),
                    (authorized_withdrawer, Account::default()),
                ],
                Ok(()),
            );
            vote_account = accounts[0].1.clone();
        }
        let vote_state = deserialize_vote_state(vote_account.data(), &vote_pubkey);
        assert_eq!(
            vote_state.inflation_rewards_commission_bps(),
            commission_bps
        );
        assert_eq!(vote_state.block_revenue_commission_bps(), commission_bps);
    };

    // There's no timing check for SIMD-0291, so just go back and forth
    // with new values.
    commission_bps_roundtrip(1_100); // Increase to 11%
    commission_bps_roundtrip(5_000); // Increase to 50%
    commission_bps_roundtrip(4_400); // Decrease to 44%
    commission_bps_roundtrip(4_600); // Increase to 46%

    // Values > 10,000 bps are allowed at program level.
    commission_bps_roundtrip(15_000); // 150%
    commission_bps_roundtrip(50_000); // 500%
}

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_commission_collector(version: VoteStateVersion) {
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(version);

    // Create a valid collector account: system-owned and rent-exempt.
    let new_collector_pubkey = Pubkey::new_unique();
    let rent = Rent::default();
    let rent_sysvar_account = create_sysvar_account(&rent);
    let collector_lamports = rent.minimum_balance(0);
    let new_collector_account =
        Account::empty(collector_lamports, &solana_sdk_ids::system_program::id());

    let transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (new_collector_pubkey, new_collector_account),
        (authorized_withdrawer, Account::default()),
        (sysvar::rent::id(), rent_sysvar_account),
    ];

    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: new_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        vote_state_v5: true,
        ..Default::default()
    };

    let get_commission_collector = |vote_account: &Account, kind: CommissionKind| {
        let vote_state = deserialize_vote_state(vote_account.data(), &vote_pubkey);
        match kind {
            CommissionKind::InflationRewards => *vote_state.inflation_rewards_collector(),
            CommissionKind::BlockRevenue => *vote_state.block_revenue_collector(),
        }
    };

    let original_inflation_collector =
        get_commission_collector(&vote_account, CommissionKind::InflationRewards);
    let original_block_revenue_collector =
        get_commission_collector(&vote_account, CommissionKind::BlockRevenue);

    // Should pass - InflationRewards kind.
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::InflationRewards,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        new_collector_pubkey,
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should pass - BlockRevenue kind.
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::BlockRevenue,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector, // Unchanged
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        new_collector_pubkey,
    );

    // Should pass - setting collector to vote account (InflationRewards).
    let vote_as_collector_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: vote_pubkey, // Collector is the vote account.
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::InflationRewards,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &instruction_data,
            vote_as_collector_instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        vote_pubkey
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should pass - setting collector to vote account (BlockRevenue).
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::BlockRevenue,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &instruction_data,
            vote_as_collector_instruction_accounts,
        ),
        transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector, // Unchanged
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        vote_pubkey
    );

    // Should pass - all three accounts can alias.
    let aliased_vote_account =
        create_versioned_test_account_with_provided_authorized(version, &vote_pubkey, &vote_pubkey);
    let aliased_original_inflation_collector =
        get_commission_collector(&aliased_vote_account, CommissionKind::InflationRewards);
    let aliased_original_block_revenue_collector =
        get_commission_collector(&aliased_vote_account, CommissionKind::BlockRevenue);
    let aliased_transaction_accounts = vec![
        (vote_pubkey, aliased_vote_account),
        (sysvar::rent::id(), create_sysvar_account(&rent)),
    ];
    let aliased_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey, // Vote account
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: vote_pubkey, // New collector
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: vote_pubkey, // Authorized withdrawer
            is_signer: true,     // (Signer)
            is_writable: false,
        },
    ];

    // InflationRewards (triple alias)
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::InflationRewards,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &instruction_data,
            aliased_instruction_accounts.clone(),
        ),
        aliased_transaction_accounts.clone(),
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        vote_pubkey
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        aliased_original_block_revenue_collector, // Unchanged
    );

    // BlockRevenue (triple alias)
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::BlockRevenue,
    ))
    .unwrap();
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, aliased_instruction_accounts),
        aliased_transaction_accounts,
        Ok(()),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        aliased_original_inflation_collector, // Unchanged
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        vote_pubkey
    );

    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::InflationRewards,
    ))
    .unwrap();

    // Should fail - fewer than 3 account inputs (SIMD-0232).
    let too_few_instruction_accounts = vec![AccountMeta {
        pubkey: vote_pubkey,
        is_signer: false,
        is_writable: true,
    }];
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, too_few_instruction_accounts),
        transaction_accounts.clone(),
        Err(InstructionError::MissingAccount),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector, // Unchanged
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should fail - authorized withdrawer didn't sign.
    let mut unsigned_instruction_accounts = instruction_accounts.clone();
    unsigned_instruction_accounts[2].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, unsigned_instruction_accounts),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should fail - wrong signer (not the authorized withdrawer).
    let wrong_signer = Pubkey::new_unique();
    let mut wrong_signer_transaction_accounts = transaction_accounts.clone();
    wrong_signer_transaction_accounts.push((wrong_signer, Account::default()));
    let wrong_signer_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: new_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: wrong_signer,
            is_signer: true,
            is_writable: false,
        },
    ];
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, wrong_signer_instruction_accounts),
        wrong_signer_transaction_accounts,
        Err(InstructionError::MissingRequiredSignature),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should fail - new collector not system program owned.
    let non_system_owner = Pubkey::new_unique();
    let non_system_collector_pubkey = Pubkey::new_unique();
    let non_system_collector_account = Account::empty(collector_lamports, &non_system_owner);
    let mut non_system_transaction_accounts = transaction_accounts.clone();
    non_system_transaction_accounts[1] =
        (non_system_collector_pubkey, non_system_collector_account);
    let non_system_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: non_system_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, non_system_instruction_accounts),
        non_system_transaction_accounts,
        Err(InstructionError::InvalidAccountOwner),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should fail - new collector not rent-exempt.
    let not_rent_exempt_collector_pubkey = Pubkey::new_unique();
    let not_rent_exempt_collector_account =
        Account::empty(0, &solana_sdk_ids::system_program::id()); // 0 lamports
    let mut not_rent_exempt_transaction_accounts = transaction_accounts.clone();
    not_rent_exempt_transaction_accounts[1] = (
        not_rent_exempt_collector_pubkey,
        not_rent_exempt_collector_account,
    );
    let not_rent_exempt_instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: not_rent_exempt_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &instruction_data,
            not_rent_exempt_instruction_accounts,
        ),
        not_rent_exempt_transaction_accounts,
        Err(InstructionError::InsufficientFunds),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );

    // Should fail - new collector not writable (reserved account check).
    let mut not_writable_instruction_accounts = instruction_accounts;
    not_writable_instruction_accounts[1].is_writable = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, not_writable_instruction_accounts),
        transaction_accounts,
        Err(InstructionError::InvalidArgument),
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::InflationRewards),
        original_inflation_collector
    );
    assert_eq!(
        get_commission_collector(&accounts[0].1, CommissionKind::BlockRevenue),
        original_block_revenue_collector, // Unchanged
    );
}

#[test]
fn test_vote_update_commission_collector_v3_to_v4_conversion() {
    // Updating one collector on a V3 account converts it to V4, so the other
    // collector is written with its V4 conversion default
    // (`inflation_rewards_collector` = vote account, `block_revenue_collector`
    // = node pubkey).
    let vote_pubkey = Pubkey::new_unique();
    let node_pubkey = Pubkey::new_unique();
    let authorized_withdrawer = Pubkey::new_unique();
    let v3 = VoteStateV3::new(
        &VoteInit {
            node_pubkey,
            authorized_voter: Pubkey::new_unique(),
            authorized_withdrawer,
            commission: 10,
        },
        &Clock::default(),
    );

    let rent = Rent::default();
    let v4_size = VoteStateV4::size_of();
    let mut v3_data = vec![0; v4_size];
    wincode::serialize_into(&mut v3_data[..], &VoteStateVersions::V3(Box::new(v3))).unwrap();
    let v3_vote_account = Account::new_with_data(rent.minimum_balance(v4_size), v3_data, &id());

    let new_collector_pubkey = Pubkey::new_unique();
    let new_collector_account = Account::empty(
        rent.minimum_balance(0),
        &solana_sdk_ids::system_program::id(),
    );

    let transaction_accounts = vec![
        (vote_pubkey, v3_vote_account),
        (new_collector_pubkey, new_collector_account),
        (authorized_withdrawer, Account::default()),
        (sysvar::rent::id(), create_sysvar_account(&rent)),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: new_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    for (kind, expected_inflation_rewards_collector, expected_block_revenue_collector) in [
        (
            CommissionKind::InflationRewards,
            new_collector_pubkey,
            node_pubkey, // V4 default
        ),
        (
            CommissionKind::BlockRevenue,
            vote_pubkey, // V4 default
            new_collector_pubkey,
        ),
    ] {
        let accounts = process_instruction_with_conformance_harness(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::UpdateCommissionCollector(kind)).unwrap(),
                instruction_accounts.clone(),
            ),
            transaction_accounts.clone(),
            Ok(()),
        );
        let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
        assert_eq!(
            vote_state.as_ref_v4().inflation_rewards_collector,
            expected_inflation_rewards_collector,
        );
        assert_eq!(
            vote_state.as_ref_v4().block_revenue_collector,
            expected_block_revenue_collector,
        );
    }
}

#[test]
fn test_vote_update_commission_collector_invalid_vote_state() {
    let vote_pubkey = Pubkey::new_unique();
    let authorized_withdrawer = Pubkey::new_unique();
    let rent = Rent::default();

    let new_collector_pubkey = Pubkey::new_unique();
    let new_collector_account = Account::empty(
        rent.minimum_balance(0),
        &solana_sdk_ids::system_program::id(),
    );

    let instruction_data = wincode::serialize(&VoteInstruction::UpdateCommissionCollector(
        CommissionKind::InflationRewards,
    ))
    .unwrap();
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: new_collector_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    // Vote account data holding only the version discriminant and a short,
    // undecodable body.
    let fail_with_variant = |variant: u32| {
        let mut data = vec![0u8; 8];
        data[..4].copy_from_slice(&variant.to_le_bytes());
        let vote_account = Account::new_with_data(rent.minimum_balance(data.len()), data, &id());
        process_instruction_with_conformance_harness(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            vec![
                (vote_pubkey, vote_account),
                (new_collector_pubkey, new_collector_account.clone()),
                (authorized_withdrawer, Account::default()),
                (sysvar::rent::id(), create_sysvar_account(&rent)),
            ],
            Err(InstructionError::InvalidAccountData),
        );
    };

    // Should fail - V0_23_5 not supported.
    fail_with_variant(0);

    // Should fail - Invalid V1_14_11 state.
    fail_with_variant(1);

    // Should fail - Invalid V3 state.
    fail_with_variant(2);

    // Should fail - Invalid V4 state.
    fail_with_variant(3);
}
