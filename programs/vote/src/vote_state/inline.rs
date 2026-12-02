//! Unboxed vote state versions.

#[cfg(feature = "stable-abi")]
use {
    solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi},
    wincode::SchemaWrite,
};
use {
    solana_instruction_error::InstructionError,
    solana_vote_interface::state::{VoteState1_14_11, VoteStateV3, VoteStateV4},
    wincode::SchemaRead,
};

/// Copy of `VoteStateVersions` except that state is without a `Box`.
/// Eliminates the cost of the `Box` when deserializing a `VoteAccount`.
#[cfg_attr(
    feature = "stable-abi",
    frozen_abi(
        abi_digest = "292pqhdmS6k7yrk5pUSQBpiQq1MLHb15pu6oM5WnWcug",
        abi_serializer = "wincode"
    ),
    derive(StableAbi, StableAbiSample, SchemaWrite)
)]
#[derive(Debug, PartialEq, Eq, SchemaRead)]
pub enum VoteStateVersionsInline {
    Uninitialized,
    V1_14_11(VoteState1_14_11),
    V3(VoteStateV3),
    V4(VoteStateV4),
}

impl VoteStateVersionsInline {
    pub(crate) fn deserialize(input: &[u8]) -> Result<Self, InstructionError> {
        let versioned =
            wincode::deserialize(input).map_err(|_| InstructionError::InvalidAccountData)?;
        match versioned {
            // Preserve VoteStateVersions::deserialize's rejection of discriminant 0.
            Self::Uninitialized => Err(InstructionError::InvalidAccountData),
            _ => Ok(versioned),
        }
    }

    pub fn is_uninitialized(&self) -> bool {
        match self {
            Self::Uninitialized => true,
            Self::V1_14_11(vote_state) => vote_state.is_uninitialized(),
            Self::V3(vote_state) => vote_state.is_uninitialized(),
            // As per SIMD-0185, v4 is always initialized.
            Self::V4(_) => false,
        }
    }
}
