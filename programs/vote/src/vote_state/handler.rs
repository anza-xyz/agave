//! Vote state handler API.
//!
//! The handler offers a getter and setter API around vote state, for all
//! operations required by the vote program, so that callers do not depend on
//! the layout of a specific vote state version.

#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
#[cfg(test)]
use {
    crate::vote_state::v4::VoteStateVersionsInline,
    solana_vote_interface::{
        authorized_voters::AuthorizedVoters,
        state::{BlockTimestamp, LandedVote, Lockout},
    },
    std::collections::VecDeque,
};
#[cfg(any(test, feature = "dev-context-only-utils"))]
use {crate::vote_state::v4::VoteStateVersionsRef, solana_clock::Slot};
use {
    crate::vote_state::v4::serialize_v4_checked,
    solana_clock::Epoch,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::{
        error::VoteError,
        state::{BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteStateV4},
    },
};

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
enum TargetVoteState {
    V4(VoteStateV4),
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
    pub(crate) fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.authorized_withdrawer = authorized_withdrawer,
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
        }
    }

    pub(crate) fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.block_revenue_commission_bps = commission_bps,
        }
    }

    pub(crate) fn set_node_pubkey(&mut self, node_pubkey: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.node_pubkey = node_pubkey,
        }
    }

    pub(crate) fn set_inflation_rewards_collector(&mut self, collector: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.inflation_rewards_collector = collector,
        }
    }

    pub(crate) fn set_block_revenue_collector(&mut self, collector: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.block_revenue_collector = collector,
        }
    }

    pub(crate) fn pending_delegator_rewards(&self) -> u64 {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.pending_delegator_rewards,
        }
    }

    pub(crate) fn add_pending_delegator_rewards(
        &mut self,
        amount: u64,
    ) -> Result<(), InstructionError> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                v4.pending_delegator_rewards = v4
                    .pending_delegator_rewards
                    .checked_add(amount)
                    .ok_or(InstructionError::ArithmeticOverflow)?;
                Ok(())
            }
        }
    }

    pub(crate) fn last_epoch_entry(&self) -> Option<&(Epoch, u64, u64)> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.epoch_credits.iter().last(),
        }
    }

    pub(crate) fn set_vote_account_state(
        &self,
        vote_account: &mut BorrowedInstructionAccount,
    ) -> Result<(), InstructionError> {
        match &self.target_state {
            TargetVoteState::V4(v4) => serialize_v4_checked(vote_account, v4),
        }
    }

    pub(crate) fn has_bls_pubkey(&self) -> bool {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.bls_pubkey_compressed.is_some(),
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn authorized_withdrawer(&self) -> &Pubkey {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.authorized_withdrawer,
        }
    }

    #[cfg(test)]
    pub(crate) fn authorized_voters(&self) -> &AuthorizedVoters {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.authorized_voters,
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.inflation_rewards_commission_bps = commission_bps,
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
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn latest_vote_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.votes.back().map(|vote| vote.lockout.slot()),
        }
    }

    #[cfg(test)]
    pub(crate) fn root_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_root_slot(&mut self, root_slot: Option<Slot>) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot = root_slot,
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn epoch_credits(&self) -> &Vec<(Epoch, u64, u64)> {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.epoch_credits,
        }
    }

    #[cfg(test)]
    pub(crate) fn epoch_credits_mut(&mut self) -> &mut Vec<(Epoch, u64, u64)> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => &mut v4.epoch_credits,
        }
    }

    #[cfg(test)]
    pub(crate) fn last_timestamp(&self) -> &BlockTimestamp {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.last_timestamp,
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn new_v4(vote_state: VoteStateV4) -> Self {
        Self {
            target_state: TargetVoteState::V4(vote_state),
        }
    }

    /// Constructs a `VoteStateHandler` of the same version as the input `VoteStateVersions`.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the version of the input
    /// `VoteStateVersions` is not supported by `VoteStateHandler`.
    #[cfg(test)]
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

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn default_v4() -> Self {
        Self::new_v4(VoteStateV4::default())
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn as_ref_v4(&self) -> &VoteStateV4 {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4,
        }
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn unwrap_v4(self) -> VoteStateV4 {
        match self.target_state {
            TargetVoteState::V4(v4) => v4,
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
        }
        if data.len() > len {
            return Err(InstructionError::InvalidAccountData);
        }
        data.resize(len, 0);
        Ok(data)
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn serialize(self) -> Vec<u8> {
        self.serialize_padded(VoteStateV4::size_of()).unwrap()
    }
}

#[allow(clippy::arithmetic_side_effects)]
#[allow(clippy::type_complexity)]
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::vote_state::v4::try_convert_to_vote_state_v4,
        solana_epoch_schedule::MAX_LEADER_SCHEDULE_EPOCH_OFFSET,
        solana_pubkey::Pubkey,
        solana_vote_interface::{
            authorized_voters::AuthorizedVoters,
            state::{
                MAX_EPOCH_CREDITS_HISTORY, MAX_LOCKOUT_HISTORY, VoteState1_14_11, VoteStateV3,
                VoteStateVersions,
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
        let (start_leader_schedule_epoch, _) = vote_state.authorized_voters().last().unwrap();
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
