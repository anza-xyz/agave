use {
    common::{VoteProgramFeatures, process_instruction_with_conformance_harness},
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_vote_program::id,
};

mod common;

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
