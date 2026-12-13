use {
    common::{VoteProgramFeatures, process_instruction},
    solana_instruction_error::InstructionError,
};

mod common;

#[test]
fn test_vote_process_instruction_decode_bail() {
    process_instruction(
        VoteProgramFeatures {
            ..Default::default()
        },
        &[],
        Vec::new(),
        Vec::new(),
        Err(InstructionError::MissingAccount),
    );
}
