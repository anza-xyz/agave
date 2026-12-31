use {
    solana_instruction_error::InstructionError,
    solana_vote_interface::state::vote_state_v5::{AccumulatedLamports, VoteStateV5},
};

pub(crate) fn deserialize_v5(data: &[u8]) -> Result<VoteStateV5, InstructionError> {
    VoteStateV5::from_account_data_unaligned(data)
}

/// Writes `state` in place. Unlike v4, the account is never resized: it must already be exactly
/// the v5 size, otherwise `Err(InstructionError::InvalidAccountData)` is returned.
pub(crate) fn serialize_v5_checked(
    data: &mut [u8],
    state: &VoteStateV5,
) -> Result<(), InstructionError> {
    state
        .write_account_data(data)
        .map_err(|_| InstructionError::InvalidAccountData)
}

pub(crate) fn is_alpenglow_migration_marker(entry: &AccumulatedLamports) -> bool {
    entry.epoch == u64::MAX && entry.lamports == u64::MAX && entry.prev_lamports == u64::MAX
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        solana_clock::Clock,
        solana_pubkey::Pubkey,
        solana_vote_interface::state::{
            BLS_PUBLIC_KEY_COMPRESSED_SIZE, BlockTimestamp, VoteInitV2, VoteStateV4,
            vote_state_v5::VOTE_STATE_V5_SIZE,
        },
    };

    pub(crate) fn new_test_vote_state_v5() -> VoteStateV5 {
        let vote_init = VoteInitV2 {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_voter_bls_pubkey: [7; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            authorized_withdrawer: Pubkey::new_unique(),
            inflation_rewards_commission_bps: 500,
            block_revenue_commission_bps: 1_000,
            ..VoteInitV2::default()
        };
        let mut v5 = VoteStateV5::new(
            &vote_init,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &Clock::default(),
        );
        v5.pending_delegator_rewards = 42;
        v5.last_timestamp = BlockTimestamp {
            slot: 10,
            timestamp: 1_234,
        };
        v5
    }

    #[test]
    fn test_serialize_v5_checked() {
        let v5 = new_test_vote_state_v5();
        let mut data = vec![0; VOTE_STATE_V5_SIZE];
        serialize_v5_checked(&mut data, &v5).unwrap();
        assert_eq!(deserialize_v5(&data).unwrap(), v5);

        // Rejects accounts that are not exactly the V5 size, without resizing them.
        for len in [
            VOTE_STATE_V5_SIZE - 1,
            VOTE_STATE_V5_SIZE + 1,
            VoteStateV4::size_of(),
        ] {
            let mut data = vec![0; len];
            assert_eq!(
                serialize_v5_checked(&mut data, &v5).unwrap_err(),
                InstructionError::InvalidAccountData,
            );
        }
    }
}
