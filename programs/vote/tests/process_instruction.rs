use {
    common::{
        VoteProgramFeatures, create_test_account, process_instruction_with_conformance_harness,
    },
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_packet::PACKET_DATA_SIZE,
    solana_pubkey::Pubkey,
    solana_vote_program::{id, vote_instruction, vote_state::VoteAuthorize},
};

mod common;

#[test]
fn test_registration_does_not_raise_other_instruction_limits() {
    let (vote, account) = create_test_account();
    let instruction = vote_instruction::authorize_with_seed(
        &vote,
        &vote,
        &Pubkey::new_unique(),
        &"a".repeat(PACKET_DATA_SIZE),
        &Pubkey::new_unique(),
        VoteAuthorize::Voter,
    );
    process_instruction_with_conformance_harness(
        VoteProgramFeatures::all_enabled(),
        instruction,
        vec![(vote, account)],
        Err(InstructionError::InvalidInstructionData),
    );
}

#[test]
fn test_vote_process_instruction_decode_bail() {
    process_instruction_with_conformance_harness(
        VoteProgramFeatures {
            ..Default::default()
        },
        Instruction::new_with_bytes(id(), &[], Vec::new()),
        Vec::new(),
        Err(InstructionError::MissingAccount),
    );
}
