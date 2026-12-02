use solana_instruction_error::InstructionError;

// TODO: Replace with `solana_vote_interface::state::vote_state_v5` once
// available (anza-xyz/solana-sdk#1059).
pub(crate) const VOTE_STATE_V5_DISCRIMINANT: u32 = 4;

pub(crate) enum VoteStateV5 {}

impl VoteStateV5 {
    pub(crate) fn from_account_data_mut(_bytes: &mut [u8]) -> Result<&mut Self, InstructionError> {
        Err(InstructionError::InvalidAccountData)
    }
}
