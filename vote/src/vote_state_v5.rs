//! Compatibility projection for consumers of the common vote-state fields.
//!
//! Account bytes always remain V5. This projection is used by the existing
//! vote program's common-field API and parsed RPC responses.
use {
    solana_instruction_error::InstructionError,
    solana_vote_interface::{
        authorized_voters::AuthorizedVoters,
        state::{LandedVote, Lockout, VoteStateV4, vote_state_v5::VoteStateV5},
    },
    std::collections::VecDeque,
};

pub fn common_fields(state: &VoteStateV5) -> Result<VoteStateV4, InstructionError> {
    let mut authorized_voters = AuthorizedVoters::default();
    for voter in state.authorized_voters_ref()?.entries() {
        authorized_voters.insert(voter.epoch, voter.pubkey);
    }
    let latest_commission =
        |schedule: solana_vote_interface::state::vote_state_v5::CommissionScheduleRef<'_>| {
            schedule
                .bps()
                .last()
                .map(|commission| commission.get_clamped())
                .ok_or(InstructionError::InvalidAccountData)
        };
    Ok(VoteStateV4 {
        node_pubkey: state.node_pubkey,
        authorized_withdrawer: state.authorized_withdrawer,
        inflation_rewards_collector: state.inflation_rewards_collector,
        block_revenue_collector: state.block_revenue_collector,
        inflation_rewards_commission_bps: latest_commission(
            state.inflation_rewards_commission_ref()?,
        )?,
        block_revenue_commission_bps: latest_commission(state.block_revenue_commission_ref()?)?,
        pending_delegator_rewards: state.pending_delegator_rewards,
        bls_pubkey_compressed: Some(state.bls_pubkey_compressed),
        votes: state
            .latest_vote
            .copied()
            .map(|slot| slot.0)
            .map(|slot| LandedVote {
                lockout: Lockout::new(slot),
                latency: 0,
            })
            .into_iter()
            .collect::<VecDeque<_>>(),
        root_slot: state.root_slot.copied().map(|slot| slot.0),
        authorized_voters,
        epoch_credits: state
            .accumulated_lamports_ref()?
            .entries()
            .iter()
            .map(|entry| (entry.epoch, entry.lamports, entry.prev_lamports))
            .collect(),
        last_timestamp: state.last_timestamp().cloned().unwrap_or_default(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        solana_clock::Clock,
        solana_pubkey::Pubkey,
        solana_vote_interface::state::{VoteInitV2, vote_state_v5::VOTE_STATE_V5_SIZE},
    };

    pub(crate) fn state() -> VoteStateV5 {
        let mut state = VoteStateV5::new(
            &VoteInitV2 {
                node_pubkey: Pubkey::new_unique(),
                authorized_voter: Pubkey::new_unique(),
                authorized_voter_bls_pubkey: [1; 48],
                ..VoteInitV2::default()
            },
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &Clock::default(),
        );
        state.pending_delegator_rewards = 123;
        state
            .accumulated_lamports_mut()
            .unwrap()
            .update(0, 20)
            .unwrap();
        state
    }

    pub(crate) fn data(state: &VoteStateV5) -> Vec<u8> {
        let mut data = vec![0; VOTE_STATE_V5_SIZE];
        state.write_account_data(&mut data).unwrap();
        data
    }

    #[test]
    fn views_rewards_and_snapshots_preserve_state() {
        use {
            crate::{
                vote_account::{VoteAccount, VoteAccounts},
                vote_state_view::VoteStateView,
                vote_state_view_mut::VoteStateViewMut,
            },
            solana_account::{AccountSharedData, ReadableAccount},
            std::{collections::HashMap, sync::Arc},
        };
        let state = state();
        let mut bytes = data(&state);
        let snapshot = VoteStateView::try_new(Arc::new(bytes.clone())).unwrap();
        assert_eq!(snapshot.node_pubkey(), &state.node_pubkey);
        assert_eq!(snapshot.pending_delegator_rewards(), 123);
        assert_eq!(
            snapshot.bls_pubkey_compressed(),
            Some(state.bls_pubkey_compressed)
        );
        assert_eq!(
            snapshot.get_authorized_voter(0),
            Some(&state.authorized_voters_ref().unwrap().entries()[0].pubkey)
        );
        assert_eq!(
            snapshot
                .accumulated_lamports_iter()
                .map(<(u64, u64, u64)>::from)
                .collect::<Vec<_>>(),
            vec![(0, 20, 0)]
        );
        let mut mutable = VoteStateViewMut::new(&mut bytes).unwrap();
        mutable
            .increment_pending_delegator_rewards_checked(50)
            .unwrap();
        assert_eq!(mutable.reset_pending_delegator_rewards(), 173);
        mutable
            .increment_pending_delegator_rewards_checked(123)
            .unwrap();
        assert_eq!(
            VoteStateV5::from_account_data_unaligned(&bytes).unwrap(),
            state
        );
        let account = VoteAccount::try_from(AccountSharedData::new_with_data(
            100,
            bytes.clone(),
            &solana_sdk_ids::vote::id(),
        ))
        .unwrap();
        let accounts = VoteAccounts::from(Arc::new(HashMap::from([(
            Pubkey::new_unique(),
            (10, account),
        )])));
        let encoded = wincode::serialize(&accounts).unwrap();
        let restored: VoteAccounts = wincode::deserialize(&encoded).unwrap();
        let restored = restored.iter().next().unwrap().1;
        assert_eq!(restored.account().data(), bytes);
        assert!(restored.vote_state_view().is_v5());
    }
}
