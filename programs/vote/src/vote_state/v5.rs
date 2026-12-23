use {
    solana_instruction_error::InstructionError,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::state::vote_state_v5::{AccumulatedLamports, VoteStateV5},
};

pub(crate) fn deserialize_v5(
    vote_account: &BorrowedInstructionAccount,
) -> Result<VoteStateV5, InstructionError> {
    VoteStateV5::from_account_data_unaligned(vote_account.get_data())
}

/// Writes `state` in place. Unlike v4, the account is never resized: it must already be exactly
/// the v5 size, otherwise `Err(InstructionError::InvalidAccountData)` is returned.
pub(crate) fn serialize_v5_checked(
    vote_account: &mut BorrowedInstructionAccount,
    state: &VoteStateV5,
) -> Result<(), InstructionError> {
    state
        .write_account_data(vote_account.get_data_mut()?)
        .map_err(|_| InstructionError::InvalidAccountData)
}

pub(crate) fn is_alpenglow_migration_marker(entry: &AccumulatedLamports) -> bool {
    entry.epoch == u64::MAX && entry.lamports == u64::MAX && entry.prev_lamports == u64::MAX
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        solana_account::AccountSharedData,
        solana_clock::Clock,
        solana_program_runtime::__private::TransactionContext,
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_sdk_ids::native_loader,
        solana_transaction_context::instruction_accounts::InstructionAccount,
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

    fn mock_transaction_context(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        rent: Rent,
    ) -> TransactionContext<'static> {
        let program_account = AccountSharedData::empty(0, &native_loader::id());
        let mut transaction_context = TransactionContext::new(
            vec![
                (native_loader::id(), program_account),
                (vote_pubkey, vote_account),
            ],
            rent,
            0,
            0,
            1,
        );
        transaction_context
            .configure_top_level_instruction_for_tests(
                0,
                vec![InstructionAccount::new(1, false, true)],
                vec![],
            )
            .unwrap();
        transaction_context
    }

    #[test]
    fn test_serialize_v5_checked() {
        let vote_pubkey = Pubkey::new_unique();
        let rent = Rent::default();
        let mut v5 = new_test_vote_state_v5();

        // Writes in place to a correctly sized account, overwriting the previous state.
        let lamports = rent.minimum_balance(VOTE_STATE_V5_SIZE);
        let mut data = vec![0; VOTE_STATE_V5_SIZE];
        v5.write_account_data(&mut data).unwrap();
        let account = AccountSharedData::new_with_data(lamports, data, &native_loader::id());
        let transaction_context = mock_transaction_context(vote_pubkey, account, rent.clone());
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();
        v5.node_pubkey = Pubkey::new_unique();
        v5.pending_delegator_rewards = 99;
        serialize_v5_checked(&mut vote_account, &v5).unwrap();
        assert_eq!(vote_account.get_data().len(), VOTE_STATE_V5_SIZE);
        assert_eq!(deserialize_v5(&vote_account).unwrap(), v5);
        drop(vote_account);

        // Rejects accounts that are not exactly the V5 size, without resizing them.
        for len in [
            VOTE_STATE_V5_SIZE - 1,
            VOTE_STATE_V5_SIZE + 1,
            VoteStateV4::size_of(),
        ] {
            let account = AccountSharedData::new_with_data(
                rent.minimum_balance(len),
                vec![0; len],
                &native_loader::id(),
            );
            let transaction_context = mock_transaction_context(vote_pubkey, account, rent.clone());
            let instruction_context = transaction_context.get_next_instruction_context().unwrap();
            let mut vote_account = instruction_context
                .try_borrow_instruction_account(0)
                .unwrap();
            assert_eq!(
                serialize_v5_checked(&mut vote_account, &v5),
                Err(InstructionError::InvalidAccountData),
            );
            assert_eq!(vote_account.get_data().len(), len);
        }
    }
}
