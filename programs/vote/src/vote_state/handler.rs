//! Vote state handler API.
//!
//! The handler offers a getter and setter API around vote state, for all
//! operations required by the vote program, so that callers do not depend on
//! the layout of a specific vote state version.

#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
#[cfg(any(test, feature = "dev-context-only-utils"))]
use {
    crate::vote_state::v4::VoteStateVersionsRef, solana_clock::Slot,
    solana_vote_interface::state::vote_state_v5::VOTE_STATE_V5_SIZE,
};
use {
    crate::vote_state::{
        v4::{VoteStateVersionsInline, deserialize_and_maybe_upgrade_to_v4, serialize_v4_checked},
        v5::{deserialize_v5, is_alpenglow_migration_marker, serialize_v5_checked},
    },
    solana_clock::Epoch,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::{
        error::VoteError,
        state::{
            BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteStateV4,
            vote_state_v5::{Commission, VOTE_STATE_V5_DISCRIMINANT, VoteStateV5},
        },
    },
};
#[cfg(test)]
use {
    solana_nullable::MaybeNull,
    solana_vote_interface::{
        authorized_voters::AuthorizedVoters,
        state::{BlockTimestamp, LandedVote, Lockout, vote_state_v5::NullableSlot},
    },
    std::collections::VecDeque,
};

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
enum TargetVoteState {
    V4(VoteStateV4),
    V5(VoteStateV5),
    // New vote state versions will be added here...
}

/// Vote state handler for
/// * Deserializing vote state
/// * Converting vote state
/// * Operating on the vote state data agnostically
/// * Serializing the resulting state to the vote account
#[derive(Clone, Debug, PartialEq)]
pub struct VoteStateHandler {
    target_state: TargetVoteState,
}

impl VoteStateHandler {
    /// Constructs a new `VoteStateHandler`.
    ///
    /// Versions older than 4 are upgraded to 4, rest are used as is.
    pub(crate) fn try_new_maybe_upgrade_v4(
        vote_account: &BorrowedInstructionAccount,
    ) -> Result<Self, InstructionError> {
        let data = vote_account.get_data();
        let version_bytes = data
            .first_chunk::<4>()
            .ok_or(InstructionError::InvalidAccountData)?;
        let version = u32::from_le_bytes(*version_bytes);
        match version {
            1..=3 => {
                let vote_state = deserialize_and_maybe_upgrade_to_v4(vote_account)?;
                Ok(Self::new_v4(vote_state))
            }
            VOTE_STATE_V5_DISCRIMINANT => {
                let vote_state = deserialize_v5(vote_account.get_data())?;
                Ok(Self::new_v5(vote_state))
            }
            _ => Err(InstructionError::InvalidAccountData),
        }
    }

    /// Constructs a new `VoteStateHandler`.
    ///
    /// Versions older than 4 fail and no versions are automatically upgraded.
    pub(crate) fn try_new_without_upgrades(
        vote_account: &BorrowedInstructionAccount,
    ) -> Result<Self, InstructionError> {
        let data = vote_account.get_data();
        Self::try_new_from_data_without_upgrades(data)
    }

    /// Split out from above to aid in testing
    fn try_new_from_data_without_upgrades(data: &[u8]) -> Result<Self, InstructionError> {
        let version_bytes = data
            .first_chunk::<4>()
            .ok_or(InstructionError::InvalidAccountData)?;
        let version = u32::from_le_bytes(*version_bytes);
        match version {
            VOTE_STATE_V5_DISCRIMINANT => {
                let vote_state = deserialize_v5(data)?;
                Ok(Self::new_v5(vote_state))
            }
            _ => {
                let version = VoteStateVersionsInline::deserialize(data)?;
                Self::try_new_from_vote_state_versions(version)
            }
        }
    }

    pub(crate) fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.authorized_withdrawer = authorized_withdrawer,
            TargetVoteState::V5(v5) => v5.authorized_withdrawer = authorized_withdrawer,
        }
    }

    pub(crate) fn set_new_authorized_voter(
        &mut self,
        authorized_pubkey: &Pubkey,
        target_epoch: Epoch,
        bls_pubkey: Option<&[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
    ) -> Result<(), InstructionError> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                // The offset in slots `n` on which the target_epoch
                // (default value `DEFAULT_LEADER_SCHEDULE_SLOT_OFFSET`) is
                // calculated is the number of slots available from the
                // first slot `S` of an epoch in which to set a new voter for
                // the epoch at `S` + `n`
                if v4.authorized_voters.contains(target_epoch) {
                    return Err(VoteError::TooSoonToReauthorize.into());
                }

                v4.authorized_voters
                    .insert(target_epoch, *authorized_pubkey);

                if bls_pubkey.is_some() {
                    v4.bls_pubkey_compressed = bls_pubkey.copied();
                }

                Ok(())
            }
            TargetVoteState::V5(v5) => {
                v5.set_authorized_voter(target_epoch, *authorized_pubkey)?;
                if let Some(bls_pubkey) = bls_pubkey {
                    v5.bls_pubkey_compressed = *bls_pubkey;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn get_and_update_authorized_voter(
        &mut self,
        current_epoch: Epoch,
    ) -> Result<Pubkey, InstructionError> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                let pubkey = v4
                    .authorized_voters
                    .get_and_cache_authorized_voter_for_epoch(current_epoch)
                    .ok_or(InstructionError::InvalidAccountData)?;
                // Per SIMD-0185, v4 retains voters for `current_epoch - 1` through
                // `current_epoch + 2`. Only purge entries for epochs less than
                // `current_epoch - 1`.
                v4.authorized_voters
                    .purge_authorized_voters(current_epoch.saturating_sub(1));
                Ok(pubkey)
            }
            TargetVoteState::V5(v5) => Ok(v5.authorized_voter().pubkey),
        }
    }

    pub(crate) fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.block_revenue_commission_bps = commission_bps,
            TargetVoteState::V5(v5) => {
                v5.block_revenue_commission_bps = Commission::new(commission_bps)
            }
        }
    }

    pub(crate) fn set_node_pubkey(&mut self, node_pubkey: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.node_pubkey = node_pubkey,
            TargetVoteState::V5(v5) => v5.node_pubkey = node_pubkey,
        }
    }

    pub(crate) fn set_inflation_rewards_collector(&mut self, collector: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.inflation_rewards_collector = collector,
            TargetVoteState::V5(v5) => v5.inflation_rewards_collector = collector,
        }
    }

    pub(crate) fn set_block_revenue_collector(&mut self, collector: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.block_revenue_collector = collector,
            TargetVoteState::V5(v5) => v5.block_revenue_collector = collector,
        }
    }

    pub(crate) fn pending_delegator_rewards(&self) -> u64 {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.pending_delegator_rewards,
            TargetVoteState::V5(v5) => v5.pending_delegator_rewards,
        }
    }

    pub(crate) fn add_pending_delegator_rewards(
        &mut self,
        amount: u64,
    ) -> Result<(), InstructionError> {
        let pending_delegator_rewards = match &mut self.target_state {
            TargetVoteState::V4(v4) => &mut v4.pending_delegator_rewards,
            TargetVoteState::V5(v5) => &mut v5.pending_delegator_rewards,
        };
        *pending_delegator_rewards = pending_delegator_rewards
            .checked_add(amount)
            .ok_or(InstructionError::ArithmeticOverflow)?;
        Ok(())
    }

    pub(crate) fn last_epoch_entry(&self) -> Result<Option<(Epoch, u64, u64)>, InstructionError> {
        match &self.target_state {
            TargetVoteState::V4(v4) => Ok(v4.epoch_credits.iter().last().copied()),
            TargetVoteState::V5(v5) => {
                let accumulated_lamports = v5.accumulated_lamports_ref()?;
                Ok(accumulated_lamports
                    .entries()
                    .iter()
                    .rev()
                    .find(|entry| !is_alpenglow_migration_marker(entry))
                    .map(|entry| (entry.epoch, entry.lamports, entry.prev_lamports)))
            }
        }
    }

    pub(crate) fn set_vote_account_state(
        &self,
        vote_account: &mut BorrowedInstructionAccount,
    ) -> Result<(), InstructionError> {
        match &self.target_state {
            TargetVoteState::V4(v4) => serialize_v4_checked(vote_account, v4),
            TargetVoteState::V5(v5) => serialize_v5_checked(vote_account.get_data_mut()?, v5),
        }
    }

    pub(crate) fn has_bls_pubkey(&self) -> bool {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.bls_pubkey_compressed.is_some(),
            TargetVoteState::V5(_) => true,
        }
    }

    /// Constructs a `VoteStateHandler` of the same version as the input `VoteStateVersions`.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the version of the input
    /// `VoteStateVersions` is not supported by `VoteStateHandler`.
    fn try_new_from_vote_state_versions(
        versions: VoteStateVersionsInline,
    ) -> Result<Self, InstructionError> {
        match versions {
            VoteStateVersionsInline::V4(state) => Ok(Self::new_v4(state)),
            VoteStateVersionsInline::V3(_)
            | VoteStateVersionsInline::V1_14_11(_)
            | VoteStateVersionsInline::Uninitialized => Err(InstructionError::InvalidAccountData),
        }
    }

    #[cfg_attr(any(test, feature = "dev-context-only-utils"), qualifiers(pub))]
    fn new_v4(vote_state: VoteStateV4) -> Self {
        Self {
            target_state: TargetVoteState::V4(vote_state),
        }
    }

    pub(crate) fn new_v5(vote_state: VoteStateV5) -> Self {
        Self {
            target_state: TargetVoteState::V5(vote_state),
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn authorized_withdrawer(&self) -> &Pubkey {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.authorized_withdrawer,
            TargetVoteState::V5(v5) => &v5.authorized_withdrawer,
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.inflation_rewards_commission_bps = commission_bps,
            TargetVoteState::V5(v5) => {
                v5.inflation_rewards_commission_bps = Commission::new(commission_bps)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn authorized_voters(&self) -> AuthorizedVoters {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.authorized_voters.clone(),
            TargetVoteState::V5(v5) => {
                let authorized_voter = v5.authorized_voter();
                AuthorizedVoters::new(authorized_voter.epoch, authorized_voter.pubkey)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_latest_vote_slot(&mut self, slot: Slot) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                v4.votes = VecDeque::from([LandedVote {
                    lockout: Lockout::new(slot),
                    latency: 0,
                }])
            }
            TargetVoteState::V5(v5) => v5.latest_vote = MaybeNull::from(NullableSlot(slot)),
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn latest_vote_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.votes.back().map(|vote| vote.lockout.slot()),
            TargetVoteState::V5(v5) => v5.latest_vote.cloned().map(|s| s.0),
        }
    }

    #[cfg(test)]
    pub(crate) fn root_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot,
            TargetVoteState::V5(v5) => v5.root_slot.cloned().map(|s| s.0),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_root_slot(&mut self, root_slot: Option<Slot>) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot = root_slot,
            TargetVoteState::V5(v5) => match root_slot {
                None => v5.root_slot = MaybeNull::default(),
                Some(root_slot) => v5.root_slot = MaybeNull::from(NullableSlot(root_slot)),
            },
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn epoch_credits(&self) -> Vec<(Epoch, u64, u64)> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.epoch_credits.clone(),
            TargetVoteState::V5(v5) => {
                let accumulated_lamports = v5.accumulated_lamports_ref().unwrap();
                accumulated_lamports
                    .entries()
                    .iter()
                    .map(|acc_lamports| {
                        (
                            acc_lamports.epoch,
                            acc_lamports.lamports,
                            acc_lamports.prev_lamports,
                        )
                    })
                    .collect()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn epoch_credits_mut(&mut self) -> &mut Vec<(Epoch, u64, u64)> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => &mut v4.epoch_credits,
            TargetVoteState::V5(_) => panic!("not supported for v5"),
        }
    }

    #[cfg(test)]
    pub(crate) fn last_timestamp(&self) -> &BlockTimestamp {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.last_timestamp,
            TargetVoteState::V5(v5) => &v5.last_timestamp,
        }
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn as_ref_v4(&self) -> &VoteStateV4 {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4,
            TargetVoteState::V5(_) => panic!("state is v5"),
        }
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn unwrap_v4(self) -> VoteStateV4 {
        match self.target_state {
            TargetVoteState::V4(v4) => v4,
            TargetVoteState::V5(_) => panic!("state is v5"),
        }
    }

    /// Serializes `self` into a new buffer of `len` bytes, zero-filling the bytes past the
    /// encoding.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the encoding exceeds `len` bytes.
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn serialize_padded(&self, len: usize) -> Result<Vec<u8>, InstructionError> {
        let mut data = Vec::with_capacity(len);
        match &self.target_state {
            TargetVoteState::V4(v4) => {
                let versioned = VoteStateVersionsRef::V4(v4);
                wincode::serialize_into(&mut data, &versioned)
                    .map_err(|_e| InstructionError::InvalidAccountData)?;
            }
            TargetVoteState::V5(v5) => {
                wincode::serialize_into(&mut data, v5)
                    .map_err(|_e| InstructionError::InvalidAccountData)?;
            }
        }
        if data.len() > len {
            return Err(InstructionError::InvalidAccountData);
        }
        data.resize(len, 0);
        Ok(data)
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn serialize(self) -> Vec<u8> {
        let len = match &self.target_state {
            TargetVoteState::V4(_) => VoteStateV4::size_of(),
            TargetVoteState::V5(_) => VOTE_STATE_V5_SIZE,
        };
        self.serialize_padded(len).unwrap()
    }
}

#[allow(clippy::arithmetic_side_effects)]
#[allow(clippy::type_complexity)]
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::vote_state::v4::try_convert_to_vote_state_v4,
        solana_clock::Clock,
        solana_epoch_schedule::MAX_LEADER_SCHEDULE_EPOCH_OFFSET,
        solana_pubkey::Pubkey,
        solana_vote_interface::{
            authorized_voters::AuthorizedVoters,
            state::{
                MAX_EPOCH_CREDITS_HISTORY, MAX_LOCKOUT_HISTORY, VoteInit, VoteInitV2,
                VoteState1_14_11, VoteStateV3, VoteStateVersions,
            },
        },
        std::collections::VecDeque,
        test_case::test_case,
    };

    #[test]
    fn test_vote_state_handler_compatibility() {
        let v4 = get_max_sized_vote_state_v4();
        let expected = wincode::serialize(&VoteStateVersions::V4(Box::new(v4.clone()))).unwrap();
        let handler = VoteStateHandler::new_v4(v4);
        let data = handler.serialize_padded(VoteStateV4::size_of()).unwrap();
        assert_eq!(&data[..expected.len()], expected);
        let decoded = VoteStateVersionsInline::deserialize(&data).unwrap();
        assert_eq!(
            VoteStateHandler::try_new_from_vote_state_versions(decoded).unwrap(),
            handler,
        );

        assert_eq!(
            handler.serialize_padded(expected.len()).as_ref(),
            Ok(&expected)
        );
        assert_eq!(
            handler.serialize_padded(expected.len() - 1),
            Err(InstructionError::InvalidAccountData),
        );
    }

    #[test]
    fn test_v5_authorized_voter() {
        let original_voter = Pubkey::new_unique();
        let vote_init = VoteInitV2 {
            authorized_voter: original_voter,
            authorized_voter_bls_pubkey: [7; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            ..VoteInitV2::default()
        };
        let clock = Clock {
            epoch: 10,
            ..Clock::default()
        };
        let mut handler = VoteStateHandler::new_v5(VoteStateV5::new(
            &vote_init,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &clock,
        ));
        assert_eq!(
            handler.get_and_update_authorized_voter(10),
            Ok(original_voter)
        );

        // Per SIMD-0701, a newly authorized voter replaces the stored one and takes effect
        // immediately, even before its target epoch.
        let new_voter = Pubkey::new_unique();
        handler
            .set_new_authorized_voter(&new_voter, 12, None)
            .unwrap();
        for epoch in [10, 11, 12, 13] {
            assert_eq!(
                handler.get_and_update_authorized_voter(epoch),
                Ok(new_voter)
            );
        }

        // Authorizing again for the stored target epoch is too soon, and an earlier target
        // epoch is invalid. Neither changes the stored voter.
        assert_eq!(
            handler.set_new_authorized_voter(&Pubkey::new_unique(), 12, None),
            Err(VoteError::TooSoonToReauthorize.into())
        );
        assert_eq!(
            handler.set_new_authorized_voter(&Pubkey::new_unique(), 11, None),
            Err(InstructionError::InvalidArgument)
        );
        assert_eq!(handler.get_and_update_authorized_voter(12), Ok(new_voter));

        // A later target epoch replaces the voter again.
        let next_voter = Pubkey::new_unique();
        handler
            .set_new_authorized_voter(&next_voter, 13, None)
            .unwrap();
        assert_eq!(handler.get_and_update_authorized_voter(12), Ok(next_voter));
    }

    #[test]
    fn test_try_new_from_data_not_upgrading_to_v4() {
        // V5 is accepted as-is.
        let v5 = crate::vote_state::v5::tests::new_test_vote_state_v5();
        let mut data = vec![0; VOTE_STATE_V5_SIZE];
        v5.write_account_data(&mut data).unwrap();
        assert_eq!(
            VoteStateHandler::try_new_from_data_without_upgrades(&data),
            Ok(VoteStateHandler::new_v5(v5))
        );

        // V4 is accepted as-is.
        let v4 = VoteStateV4::default();
        let data = VoteStateHandler::new_v4(v4.clone()).serialize();
        assert_eq!(
            VoteStateHandler::try_new_from_data_without_upgrades(&data),
            Ok(VoteStateHandler::new_v4(v4))
        );

        // Older versions are rejected rather than upgraded.
        let v3 = VoteStateV3::new(&VoteInit::default(), &Clock::default());
        let data = wincode::serialize(&VoteStateVersions::V3(Box::new(v3))).unwrap();
        assert_eq!(
            VoteStateHandler::try_new_from_data_without_upgrades(&data),
            Err(InstructionError::InvalidAccountData)
        );

        // A V5 discriminant with the wrong size is rejected.
        let mut data = vec![0; VOTE_STATE_V5_SIZE - 1];
        data[..4].copy_from_slice(&VOTE_STATE_V5_DISCRIMINANT.to_le_bytes());
        assert_eq!(
            VoteStateHandler::try_new_from_data_without_upgrades(&data),
            Err(InstructionError::InvalidAccountData)
        );

        // Too short to hold a discriminant.
        assert_eq!(
            VoteStateHandler::try_new_from_data_without_upgrades(&[0; 3]),
            Err(InstructionError::InvalidAccountData)
        );
    }

    fn get_max_sized_vote_state_v4() -> VoteStateV4 {
        let mut authorized_voters = AuthorizedVoters::default();
        for i in 0..=MAX_LEADER_SCHEDULE_EPOCH_OFFSET {
            authorized_voters.insert(i, Pubkey::new_unique());
        }

        VoteStateV4 {
            votes: VecDeque::from(vec![LandedVote::default(); MAX_LOCKOUT_HISTORY]),
            root_slot: Some(u64::MAX),
            epoch_credits: vec![(0, 0, 0); MAX_EPOCH_CREDITS_HISTORY],
            authorized_voters,
            bls_pubkey_compressed: Some([255; BLS_PUBLIC_KEY_COMPRESSED_SIZE]),
            ..Default::default()
        }
    }

    fn set_new_authorized_voter_and_assert(
        vote_state: &mut VoteStateHandler,
        original_voter: Pubkey,
        epoch_offset: Epoch,
    ) {
        let new_voter = Pubkey::new_unique();
        // Set a new authorized voter
        vote_state.get_and_update_authorized_voter(0).unwrap();
        vote_state
            .set_new_authorized_voter(&new_voter, epoch_offset, None)
            .unwrap();

        // Trying to set authorized voter for same epoch again should fail
        vote_state.get_and_update_authorized_voter(0).unwrap();
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, epoch_offset, None),
            Err(VoteError::TooSoonToReauthorize.into())
        );

        // Setting the same authorized voter again should succeed
        vote_state.get_and_update_authorized_voter(2).unwrap();
        vote_state
            .set_new_authorized_voter(&new_voter, 2 + epoch_offset, None)
            .unwrap();

        // Set a third and fourth authorized voter
        let new_voter2 = Pubkey::new_unique();
        vote_state.get_and_update_authorized_voter(3).unwrap();
        vote_state
            .set_new_authorized_voter(&new_voter2, 3 + epoch_offset, None)
            .unwrap();

        let new_voter3 = Pubkey::new_unique();
        vote_state.get_and_update_authorized_voter(6).unwrap();
        vote_state
            .set_new_authorized_voter(&new_voter3, 6 + epoch_offset, None)
            .unwrap();

        // Check can set back to original voter
        vote_state.get_and_update_authorized_voter(9).unwrap();
        vote_state
            .set_new_authorized_voter(&original_voter, 9 + epoch_offset, None)
            .unwrap();

        // Run with these voters for a while, check the ranges of authorized
        // voters is correct
        for i in 9..epoch_offset {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                original_voter
            );
        }
        for i in epoch_offset..3 + epoch_offset {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                new_voter
            );
        }
        for i in 3 + epoch_offset..6 + epoch_offset {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                new_voter2
            );
        }
        for i in 6 + epoch_offset..9 + epoch_offset {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                new_voter3
            );
        }
        for i in 9 + epoch_offset..=10 + epoch_offset {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                original_voter
            );
        }
    }

    #[test]
    fn test_set_new_authorized_voter() {
        let vote_pubkey = Pubkey::new_unique();
        let original_voter = Pubkey::new_unique();
        let epoch_offset = 15;

        let vote_init = VoteInit {
            node_pubkey: original_voter,
            authorized_voter: original_voter,
            authorized_withdrawer: original_voter,
            commission: 0,
        };
        let clock = Clock::default();

        let mut vote_state = VoteStateHandler::new_v4(VoteStateV4::new_with_defaults(
            &vote_pubkey,
            &vote_init,
            &clock,
        ));

        set_new_authorized_voter_and_assert(&mut vote_state, original_voter, epoch_offset);

        {
            let voter_a = Pubkey::new_unique();
            let voter_b = Pubkey::new_unique();

            let v4 = VoteStateV4 {
                authorized_voters: AuthorizedVoters::new(0, Pubkey::new_unique()),
                ..Default::default()
            };
            let mut handler = VoteStateHandler::new_v4(v4);
            handler.get_and_update_authorized_voter(0).unwrap();
            handler
                .set_new_authorized_voter(&voter_a, 10, None)
                .unwrap();
            handler.get_and_update_authorized_voter(0).unwrap();
            handler.set_new_authorized_voter(&voter_b, 5, None).unwrap();
        }
    }

    fn assert_authorized_voter_is_locked_within_epoch(
        vote_state: &mut VoteStateHandler,
        original_voter: &Pubkey,
    ) {
        // Test that it's not possible to set a new authorized
        // voter within the same epoch, even if none has been
        // explicitly set before
        let new_voter = Pubkey::new_unique();
        vote_state.get_and_update_authorized_voter(1).unwrap();
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, 1, None),
            Err(VoteError::TooSoonToReauthorize.into())
        );
        assert_eq!(
            vote_state.authorized_voters().get_authorized_voter(1),
            Some(*original_voter)
        );
        // Set a new authorized voter for a future epoch
        vote_state.get_and_update_authorized_voter(1).unwrap();
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, 2, None),
            Ok(())
        );
        // Test that it's not possible to set a new authorized
        // voter within the same epoch, even if none has been
        // explicitly set before
        vote_state.get_and_update_authorized_voter(3).unwrap();
        assert_eq!(
            vote_state.set_new_authorized_voter(original_voter, 3, None),
            Err(VoteError::TooSoonToReauthorize.into())
        );
        assert_eq!(
            vote_state.authorized_voters().get_authorized_voter(3),
            Some(new_voter)
        );
    }

    #[test]
    fn test_authorized_voter_is_locked_within_epoch() {
        let vote_pubkey = Pubkey::new_unique();
        let original_voter = Pubkey::new_unique();

        let vote_init = VoteInit {
            node_pubkey: original_voter,
            authorized_voter: original_voter,
            authorized_withdrawer: original_voter,
            commission: 0,
        };
        let clock = Clock::default();

        let mut vote_state = VoteStateHandler::new_v4(VoteStateV4::new_with_defaults(
            &vote_pubkey,
            &vote_init,
            &clock,
        ));
        assert_authorized_voter_is_locked_within_epoch(&mut vote_state, &original_voter);
    }

    #[test]
    fn test_get_and_update_authorized_voter() {
        let vote_pubkey = Pubkey::new_unique();
        let original_voter = Pubkey::new_unique();
        let mut vote_state = VoteStateHandler::new_v4(VoteStateV4::new_with_defaults(
            &vote_pubkey,
            &VoteInit {
                node_pubkey: original_voter,
                authorized_voter: original_voter,
                authorized_withdrawer: original_voter,
                commission: 0,
            },
            &Clock::default(),
        ));

        // Run the same exercise as the v3 test to start.

        assert_eq!(vote_state.authorized_voters().len(), 1);
        assert_eq!(
            *vote_state.authorized_voters().first().unwrap().1,
            original_voter
        );

        // If no new authorized voter was set, the same authorized voter
        // is locked into the next epoch
        assert_eq!(
            vote_state.get_and_update_authorized_voter(1).unwrap(),
            original_voter
        );

        // Try to get the authorized voter for epoch 5, implies
        // the authorized voter for epochs 1-4 were unchanged
        assert_eq!(
            vote_state.get_and_update_authorized_voter(5).unwrap(),
            original_voter
        );

        // Just like with the v3 tests, authorized voters for epochs 0..5 should
        // be purged, but only because we didn't cache an entry for current - 1.
        assert_eq!(vote_state.authorized_voters().len(), 1);
        for i in 0..5 {
            assert!(
                vote_state
                    .authorized_voters()
                    .get_authorized_voter(i)
                    .is_none()
            );
        }

        // Say we're in epoch 7. Cache entries for both epochs 6 and 7.
        assert_eq!(
            vote_state.get_and_update_authorized_voter(6).unwrap(),
            original_voter
        );
        assert_eq!(
            vote_state.get_and_update_authorized_voter(7).unwrap(),
            original_voter
        );

        // Now we should have length 2.
        assert_eq!(vote_state.authorized_voters().len(), 2);

        // 0..=5 should still be purged.
        for i in 0..=5 {
            assert!(
                vote_state
                    .authorized_voters()
                    .get_authorized_voter(i)
                    .is_none()
            );
        }

        // Set an authorized voter change at epoch 9.
        let new_authorized_voter = Pubkey::new_unique();
        vote_state.get_and_update_authorized_voter(7).unwrap();
        vote_state
            .set_new_authorized_voter(&new_authorized_voter, 9, None)
            .unwrap();

        // Try to get the authorized voter for epoch 8, unchanged
        assert_eq!(
            vote_state.get_and_update_authorized_voter(8).unwrap(),
            original_voter
        );

        // Try to get the authorized voter for epoch 9 and onwards, should
        // be the new authorized voter
        for i in 9..12 {
            assert_eq!(
                vote_state.get_and_update_authorized_voter(i).unwrap(),
                new_authorized_voter
            );
        }
        assert_eq!(vote_state.authorized_voters().len(), 2);

        // If we skip a few epochs ahead, only the current epoch is retained.
        assert_eq!(
            vote_state.get_and_update_authorized_voter(15).unwrap(),
            new_authorized_voter
        );
        assert_eq!(vote_state.authorized_voters().len(), 1);

        // V4 purge boundary: at epoch 11 with voter set at epoch 10,
        // V4 retains epoch 10 (purge range 0..10) while V3 would not.
        {
            let voter_10 = Pubkey::new_unique();
            let voter_15 = Pubkey::new_unique();
            let mut v4 = VoteStateV4 {
                authorized_voters: AuthorizedVoters::new(0, Pubkey::new_unique()),
                ..Default::default()
            };
            v4.authorized_voters.insert(10, voter_10);
            v4.authorized_voters.insert(15, voter_15);
            let mut handler = VoteStateHandler::new_v4(v4);
            let v4_voter = handler.get_and_update_authorized_voter(11).unwrap();
            assert_eq!(v4_voter, voter_10);
            // V4 purge range 0..10: epoch 10 retained.
            assert!(
                handler
                    .authorized_voters()
                    .get_authorized_voter(10)
                    .is_some()
            );
        }

        // Epoch 0: saturating_sub(1) = 0, purge range 0..0 is empty.
        {
            let voter = Pubkey::new_unique();
            let v4 = VoteStateV4 {
                authorized_voters: AuthorizedVoters::new(0, voter),
                ..Default::default()
            };
            let mut handler = VoteStateHandler::new_v4(v4);
            let result = handler.get_and_update_authorized_voter(0).unwrap();
            assert_eq!(result, voter);
            assert!(!handler.authorized_voters().is_empty());
        }
    }

    #[test_case(
        VoteStateV4::size_of(),
        VoteStateHandler::new_v4(get_max_sized_vote_state_v4()),
        |vote_state, data| {
            let versioned = VoteStateVersions::new_v4(vote_state.unwrap_v4());
            VoteStateV4::serialize(&versioned, data).unwrap();
        };
        "VoteStateV4"
    )]
    fn test_vote_state_max_size(
        max_size: usize,
        mut vote_state: VoteStateHandler,
        verify_serialize: fn(VoteStateHandler, &mut [u8]),
    ) {
        let mut max_sized_data = vec![0; max_size];
        let authorized_voters = vote_state.authorized_voters();
        let (start_leader_schedule_epoch, _) = authorized_voters.last().unwrap();
        let start_current_epoch =
            start_leader_schedule_epoch - MAX_LEADER_SCHEDULE_EPOCH_OFFSET + 1;

        for i in start_current_epoch..start_current_epoch + 2 * MAX_LEADER_SCHEDULE_EPOCH_OFFSET {
            vote_state.get_and_update_authorized_voter(i).unwrap();
            vote_state
                .set_new_authorized_voter(
                    &Pubkey::new_unique(),
                    i + MAX_LEADER_SCHEDULE_EPOCH_OFFSET,
                    None,
                )
                .unwrap();

            verify_serialize(vote_state.clone(), &mut max_sized_data);
        }
    }

    #[test]
    fn test_v4_migration_with_pre_existing_voters() {
        // Verify V4 purge rules apply to the migrated voter map from
        // both V1_14_11 and V3.
        let vote_pubkey = Pubkey::new_unique();
        let voter_5 = Pubkey::new_unique();
        let voter_7 = Pubkey::new_unique();
        let voter_9 = Pubkey::new_unique();

        let build_voters = || {
            let mut voters = AuthorizedVoters::new(0, Pubkey::new_unique());
            voters.insert(5, voter_5);
            voters.insert(7, voter_7);
            voters.insert(9, voter_9);
            voters
        };

        let assert_purge = |handler: &mut VoteStateHandler| {
            // Advance to epoch 10. V4 purge range 0..9.
            let voter = handler.get_and_update_authorized_voter(10).unwrap();
            assert_eq!(voter, voter_9);
            assert!(
                handler
                    .authorized_voters()
                    .get_authorized_voter(9)
                    .is_some()
            );
            assert!(
                handler
                    .authorized_voters()
                    .get_authorized_voter(7)
                    .is_none()
            );
            assert!(
                handler
                    .authorized_voters()
                    .get_authorized_voter(5)
                    .is_none()
            );
        };

        // V1_14_11 → V4
        {
            let v1 = VoteState1_14_11 {
                authorized_voters: build_voters(),
                ..Default::default()
            };
            let versioned = VoteStateVersionsInline::V1_14_11(v1);
            let v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();
            let mut handler = VoteStateHandler::new_v4(v4);
            assert_purge(&mut handler);
        }

        // V3 → V4
        {
            let v3 = VoteStateV3 {
                authorized_voters: build_voters(),
                ..Default::default()
            };
            let versioned = VoteStateVersionsInline::V3(v3);
            let v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();
            let mut handler = VoteStateHandler::new_v4(v4);
            assert_purge(&mut handler);
        }
    }

    #[test]
    fn test_v3_v4_size_equality() {
        let v3_size = VoteStateV3::size_of();
        let v4_size = VoteStateV4::size_of();
        assert_eq!(v3_size, v4_size, "V3 and V4 should have the same size");
    }

    #[test]
    fn test_get_and_update_authorized_voter_v4_with_bls() {
        let vote_pubkey = Pubkey::new_unique();
        let original_voter = Pubkey::new_unique();
        let mut vote_state = VoteStateHandler::new_v4(VoteStateV4::new_with_defaults(
            &vote_pubkey,
            &VoteInit {
                node_pubkey: original_voter,
                authorized_voter: original_voter,
                authorized_withdrawer: original_voter,
                commission: 0,
            },
            &Clock::default(),
        ));

        // It has some initial authorized voter but no BLS pubkey.
        assert_eq!(vote_state.authorized_voters().len(), 1);
        assert_eq!(
            *vote_state.authorized_voters().first().unwrap().1,
            original_voter
        );
        assert!(!vote_state.has_bls_pubkey());

        // Update authorized voter with BLS pubkey.
        let new_voter = Pubkey::new_unique();
        let bls_pubkey_compressed = [3u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE];
        vote_state.get_and_update_authorized_voter(0).unwrap();
        vote_state
            .set_new_authorized_voter(&new_voter, 1, Some(&bls_pubkey_compressed))
            .unwrap();
        assert_eq!(vote_state.authorized_voters().len(), 2);
        assert_eq!(*vote_state.authorized_voters().last().unwrap().1, new_voter);
        assert_eq!(
            vote_state.as_ref_v4().bls_pubkey_compressed,
            Some(bls_pubkey_compressed)
        );
        assert!(vote_state.has_bls_pubkey());

        // Now update authorized voter again with another BLS pubkey.
        let newer_voter = Pubkey::new_unique();
        let newer_bls_pubkey_compressed = [7u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE];
        vote_state.get_and_update_authorized_voter(1).unwrap();
        vote_state
            .set_new_authorized_voter(&newer_voter, 2, Some(&newer_bls_pubkey_compressed))
            .unwrap();
        assert_eq!(vote_state.authorized_voters().len(), 3);
        assert_eq!(
            *vote_state.authorized_voters().last().unwrap().1,
            newer_voter
        );
        assert_eq!(
            vote_state.as_ref_v4().bls_pubkey_compressed,
            Some(newer_bls_pubkey_compressed)
        );
        assert!(vote_state.has_bls_pubkey());
    }

    #[test]
    fn test_set_inflation_rewards_commission_bps() {
        let mut handler = VoteStateHandler::new_v4(VoteStateV4::default());

        // First test some "normal" values.
        for bps in [0, 100, 500, 1_000, 5_000, 10_000] {
            handler.set_inflation_rewards_commission_bps(bps);
            let v4 = handler.as_ref_v4();
            assert_eq!(v4.inflation_rewards_commission_bps, bps);
        }

        // Now test values > 10,000 are allowed at program level.
        // Capping happens during reward calculation, not storage.
        for bps in [10_001, 15_000, u16::MAX] {
            handler.set_inflation_rewards_commission_bps(bps);
            let v4 = handler.as_ref_v4();
            assert_eq!(v4.inflation_rewards_commission_bps, bps);
        }
    }
}
