use {
    common::{
        VoteProgramFeatures, VoteStateVersion, create_versioned_test_account_with_authorized,
        deserialize_vote_state, deserialize_vote_state_for_test,
        process_instruction_with_conformance_harness,
    },
    solana_account::{Account, ReadableAccount},
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_rent::Rent,
    solana_vote_interface::state::BLS_PUBLIC_KEY_COMPRESSED_SIZE,
    solana_vote_program::{
        id,
        vote_instruction::VoteInstruction,
        vote_state::{self, VoteStateV4},
    },
    test_case::test_case,
};

mod common;

#[test_case(VoteStateVersion::V4; "v4")]
#[test_case(VoteStateVersion::V5; "v5")]
fn test_vote_update_validator_identity(version: VoteStateVersion) {
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(version);

    let original_block_revenue_collector =
        *deserialize_vote_state(vote_account.data(), &vote_pubkey).block_revenue_collector();

    let node_pubkey = solana_pubkey::new_rand();
    let instruction_data = wincode::serialize(&VoteInstruction::UpdateValidatorIdentity).unwrap();
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (node_pubkey, Account::default()),
        (authorized_withdrawer, Account::default()),
    ];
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
            pubkey: authorized_withdrawer,
            is_signer: true,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        vote_state_v5: true,
        ..Default::default()
    };

    // should fail, node_pubkey didn't sign the transaction
    instruction_accounts[1].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[1].is_signer = true;
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_ne!(vote_state.node_pubkey(), &node_pubkey);

    // should fail, authorized_withdrawer didn't sign the transaction
    instruction_accounts[2].is_signer = false;
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[2].is_signer = true;
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_ne!(vote_state.node_pubkey(), &node_pubkey);

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts),
        transaction_accounts,
        Ok(()),
    );
    let vote_state = deserialize_vote_state(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(vote_state.node_pubkey(), &node_pubkey);
    assert_eq!(
        vote_state.block_revenue_collector(),
        &original_block_revenue_collector,
    );
}

#[test]
fn test_vote_update_validator_identity_preserves_custom_block_revenue_collector() {
    let vote_pubkey = solana_pubkey::new_rand();
    let node_pubkey = solana_pubkey::new_rand();
    let authorized_withdrawer = solana_pubkey::new_rand();
    // Distinct from both the old and new node identities.
    let block_revenue_collector = solana_pubkey::new_rand();
    let vote_account = vote_state::create_v4_account_with_authorized(
        &node_pubkey,
        &vote_pubkey,
        [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        &authorized_withdrawer,
        0,
        &vote_pubkey,
        0,
        &block_revenue_collector,
        Rent::default().minimum_balance(VoteStateV4::size_of()),
    );

    let new_node_pubkey = solana_pubkey::new_rand();
    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures::default(),
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::UpdateValidatorIdentity).unwrap(),
            vec![
                AccountMeta {
                    pubkey: vote_pubkey,
                    is_signer: false,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: new_node_pubkey,
                    is_signer: true,
                    is_writable: false,
                },
                AccountMeta {
                    pubkey: authorized_withdrawer,
                    is_signer: true,
                    is_writable: false,
                },
            ],
        ),
        vec![
            (vote_pubkey, vote_account.into()),
            (new_node_pubkey, Account::default()),
            (authorized_withdrawer, Account::default()),
        ],
        Ok(()),
    );
    let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(vote_state.as_ref_v4().node_pubkey, new_node_pubkey);
    assert_eq!(
        vote_state.as_ref_v4().block_revenue_collector,
        block_revenue_collector,
    );
}
