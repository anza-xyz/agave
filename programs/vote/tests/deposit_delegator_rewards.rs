use {
    common::{
        VoteProgramFeatures, create_test_account_with_authorized,
        process_instruction_with_conformance_harness,
    },
    solana_account::Account,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_vote_program::{id, vote_instruction::VoteInstruction},
};
mod common;

#[test]
fn test_deposit_delegator_rewards_fails() {
    let (vote_pubkey, _authorized_voter, _authorized_withdrawer, vote_account_v4) =
        create_test_account_with_authorized();

    // Create source account with enough lamports to transfer.
    let source_pubkey = Pubkey::new_unique();
    let source_lamports = 1_000_000;
    let source_account = Account::empty(source_lamports, &solana_sdk_ids::system_program::id());

    let deposit_amount = 100_000;

    let instruction_data = wincode::serialize(&VoteInstruction::DepositDelegatorRewards {
        deposit: deposit_amount,
    })
    .unwrap();

    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: source_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: solana_sdk_ids::system_program::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    let transaction_accounts = vec![
        (vote_pubkey, vote_account_v4),
        (source_pubkey, source_account),
        (
            solana_sdk_ids::system_program::id(),
            Account::empty(0, &solana_sdk_ids::native_loader::id()),
        ),
    ];

    process_instruction_with_conformance_harness(
        VoteProgramFeatures::all_enabled(),
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts),
        transaction_accounts,
        Err(InstructionError::InvalidInstructionData),
    );
}
