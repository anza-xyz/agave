use {
    common::{
        VoteProgramFeatures, VoteStateVersion, create_versioned_test_account_with_authorized,
        process_instruction_with_conformance_harness,
    },
    solana_account::{Account, ReadableAccount},
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_vote_interface::instruction::CommissionKind,
    solana_vote_program::vote_instruction,
    test_case::test_case,
};

mod common;

#[test_case(|vote, withdrawer| vote_instruction::update_commission(vote, withdrawer, 42); "update_commission")]
#[test_case(|vote, withdrawer| vote_instruction::update_commission_bps(vote, withdrawer, CommissionKind::InflationRewards, 42); "update_commission_bps_inflation_rewards")]
#[test_case(|vote, withdrawer| vote_instruction::update_commission_bps(vote, withdrawer, CommissionKind::BlockRevenue, 42); "update_commission_bps_block_revenue")]
#[test_case(|vote, withdrawer| vote_instruction::update_commission_collector(vote, withdrawer, &Pubkey::new_unique(), CommissionKind::InflationRewards); "update_commission_collector_inflation_rewards")]
#[test_case(|vote, withdrawer| vote_instruction::update_commission_collector(vote, withdrawer, &Pubkey::new_unique(), CommissionKind::BlockRevenue); "update_commission_collector_block_revenue")]
#[test_case(|vote, withdrawer| vote_instruction::update_validator_identity(vote, withdrawer, &Pubkey::new_unique()); "update_validator_identity")]
fn test_v5_disabled(build_instruction: fn(&Pubkey, &Pubkey) -> Instruction) {
    // Without the vote state v5 feature, V5 accounts are rejected and left
    // untouched.
    let (vote_pubkey, _authorized_voter, authorized_withdrawer, vote_account) =
        create_versioned_test_account_with_authorized(VoteStateVersion::V5);
    let instruction = build_instruction(&vote_pubkey, &authorized_withdrawer);
    let transaction_accounts = instruction
        .accounts
        .iter()
        .map(|meta| {
            let account = if meta.pubkey == vote_pubkey {
                vote_account.clone()
            } else {
                Account::default()
            };
            (meta.pubkey, account)
        })
        .collect();
    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures {
            vote_state_v5: false,
            ..VoteProgramFeatures::all_enabled()
        },
        instruction,
        transaction_accounts,
        Err(InstructionError::InvalidAccountData),
    );
    let (_, post_vote_account) = accounts
        .iter()
        .find(|(pubkey, _)| *pubkey == vote_pubkey)
        .unwrap();
    assert_eq!(post_vote_account.data(), vote_account.data());
}
