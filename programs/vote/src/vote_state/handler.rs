//! Vote state handler API.
//!
//! Wraps the vote state behind a "handler" API to support converting from an
//! existing vote state version to whichever version is the target (or
//! "current") vote state version.
//!
//! The program must be generic over whichever vote state version is the
//! target, since at compile time the target version is not known (can be
//! changed with a feature gate). For this reason, the handler offers a
//! getter and setter API around vote state, for all operations required by the
//! vote program.

#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
#[cfg(feature = "stable-abi")]
use solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi};
#[cfg(test)]
use solana_vote_interface::authorized_voters::AuthorizedVoters;
use {
    solana_clock::{Clock, Epoch, Slot},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::{
        error::VoteError,
        state::{
            BLS_PUBLIC_KEY_COMPRESSED_SIZE, BlockTimestamp, LandedVote, Lockout,
            MAX_EPOCH_CREDITS_HISTORY, VoteInit, VoteInitV2, VoteState1_14_11, VoteStateV3,
            VoteStateV4,
            vote_state_v5::{NullableSlot, VOTE_STATE_V5_SIZE, VoteStateV5},
        },
    },
    std::{
        collections::VecDeque,
        mem::{MaybeUninit, size_of},
        num::NonZero,
    },
    wincode::{
        ReadResult, SchemaRead, SchemaWrite, WriteResult,
        config::ConfigCore,
        error::{invalid_tag_encoding, invalid_value},
        io::{Reader, Writer},
    },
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
#[derive(Debug, PartialEq, Eq)]
pub enum VoteStateVersionsInline {
    Uninitialized,
    V1_14_11(VoteState1_14_11),
    V3(VoteStateV3),
    V4(VoteStateV4),
    V5(VoteStateV5),
}

/// Reads the `u32` tag first. Tags 0 to 3 delegate to the payload decoder, as the former
/// derive did. Tag 4 is part of `VoteStateV5` itself, so the tag bytes are put back in front
/// of the remaining bytes before the SDK decodes the whole account.
unsafe impl<'de, C: ConfigCore> SchemaRead<'de, C> for VoteStateVersionsInline
where
    u32: SchemaRead<'de, C, Dst = u32>,
    VoteState1_14_11: SchemaRead<'de, C, Dst = VoteState1_14_11>,
    VoteStateV3: SchemaRead<'de, C, Dst = VoteStateV3>,
    VoteStateV4: SchemaRead<'de, C, Dst = VoteStateV4>,
{
    type Dst = Self;

    fn read(mut reader: impl Reader<'de>, dst: &mut MaybeUninit<Self>) -> ReadResult<()> {
        let tag = <u32 as SchemaRead<C>>::get(reader.by_ref())?;
        let state = match tag {
            0 => Self::Uninitialized,
            1 => Self::V1_14_11(<VoteState1_14_11 as SchemaRead<C>>::get(reader)?),
            2 => Self::V3(<VoteStateV3 as SchemaRead<C>>::get(reader)?),
            3 => Self::V4(<VoteStateV4 as SchemaRead<C>>::get(reader)?),
            4 => {
                let mut account = [0u8; VOTE_STATE_V5_SIZE];
                account[..4].copy_from_slice(&tag.to_le_bytes());
                reader.copy_into_slice(&mut account[4..])?;
                Self::V5(
                    VoteStateV5::from_account_data_unaligned(&account)
                        .map_err(|_| invalid_value("invalid VoteStateV5"))?,
                )
            }
            tag => return Err(invalid_tag_encoding(tag as usize)),
        };
        dst.write(state);
        Ok(())
    }
}

impl VoteStateVersionsInline {
    pub(crate) fn deserialize(input: &[u8]) -> Result<Self, InstructionError> {
        let versioned =
            wincode::deserialize(input).map_err(|_| InstructionError::InvalidAccountData)?;
        match versioned {
            // Preserve VoteStateVersions::deserialize's rejection of discriminant 0.
            Self::Uninitialized => Err(InstructionError::InvalidAccountData),
            // The v5 layout is fixed, so the reader cannot see trailing bytes.
            Self::V5(_) if input.len() != VOTE_STATE_V5_SIZE => {
                Err(InstructionError::InvalidAccountData)
            }
            _ => Ok(versioned),
        }
    }

    pub fn is_uninitialized(&self) -> bool {
        match self {
            Self::Uninitialized => true,
            Self::V1_14_11(vote_state) => vote_state.is_uninitialized(),
            Self::V3(vote_state) => vote_state.is_uninitialized(),
            // As per SIMD-0185, v4 is always initialized.
            Self::V4(_) | Self::V5(_) => false,
        }
    }
}

/// Copy of `VoteStateVersions` except that references to state are stored.
/// Allows for faster serialization as data doesn't have to be moved around.
enum VoteStateVersionsRef<'a> {
    V4(&'a VoteStateV4),
    V5(&'a VoteStateV5),
}

/// Writes v4 as tag 3 followed by the payload. Writes v5 as the struct, which holds its own
/// tag, followed by the zeroed tail, so that the encoding is always `VOTE_STATE_V5_SIZE` bytes.
unsafe impl<C: ConfigCore> SchemaWrite<C> for VoteStateVersionsRef<'_>
where
    u32: SchemaWrite<C, Src = u32>,
    VoteStateV4: SchemaWrite<C, Src = VoteStateV4>,
    VoteStateV5: SchemaWrite<C, Src = VoteStateV5>,
{
    type Src = Self;

    fn size_of(src: &Self) -> WriteResult<usize> {
        match src {
            Self::V4(v4) => Ok(<u32 as SchemaWrite<C>>::size_of(&V4_TAG)?
                .saturating_add(<VoteStateV4 as SchemaWrite<C>>::size_of(v4)?)),
            Self::V5(_) => Ok(VOTE_STATE_V5_SIZE),
        }
    }

    fn write(mut writer: impl Writer, src: &Self) -> WriteResult<()> {
        match src {
            Self::V4(v4) => {
                <u32 as SchemaWrite<C>>::write(writer.by_ref(), &V4_TAG)?;
                <VoteStateV4 as SchemaWrite<C>>::write(writer, v4)
            }
            Self::V5(v5) => {
                <VoteStateV5 as SchemaWrite<C>>::write(writer.by_ref(), v5)?;
                Ok(writer.write(&[0; VOTE_STATE_V5_SIZE - size_of::<VoteStateV5>()])?)
            }
        }
    }
}

const V4_TAG: u32 = 3;

/// The target version to convert all deserialized vote state into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VoteStateTargetVersion {
    V4,
    // New vote state versions will be added here...
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
enum TargetVoteState {
    V4(VoteStateV4),
    // New vote state versions will be added here...
}

/// Vote state handler for
/// * Deserializing vote state
/// * Converting vote state in-memory to target version
/// * Operating on the vote state data agnostically
/// * Serializing the resulting state to the vote account
#[derive(Clone, Debug, PartialEq)]
pub struct VoteStateHandler {
    target_state: TargetVoteState,
    // Preserve V5's bounded histories and reserved fields when operating through
    // the common-field API. Serialization never writes the V4 projection.
    v5: Option<solana_vote_interface::state::vote_state_v5::VoteStateV5>,
    commission_effective_epoch: Option<(Epoch, bool)>,
}

impl VoteStateHandler {
    pub fn from_account_data(data: &[u8]) -> Result<Self, InstructionError> {
        Self::try_new_from_vote_state_versions(VoteStateVersionsInline::deserialize(data)?)
    }

    pub(super) fn from_v5(state: VoteStateV5) -> Result<Self, InstructionError> {
        let mut handler = Self::new_v4(solana_vote::vote_state_v5::common_fields(&state)?);
        handler.v5 = Some(state);
        Ok(handler)
    }

    pub(crate) fn set_commission_effective_epoch(&mut self, epoch: Epoch, inflation: bool) {
        self.commission_effective_epoch = Some((epoch, inflation));
    }

    pub(super) fn updated_v5(
        &self,
    ) -> Result<Option<solana_vote_interface::state::vote_state_v5::VoteStateV5>, InstructionError>
    {
        use solana_vote_interface::state::vote_state_v5::Commission;
        let Some(mut state) = self.v5.clone() else {
            return Ok(None);
        };
        let TargetVoteState::V4(common) = &self.target_state;
        state.node_pubkey = common.node_pubkey;
        state.authorized_withdrawer = common.authorized_withdrawer;
        state.inflation_rewards_collector = common.inflation_rewards_collector;
        state.block_revenue_collector = common.block_revenue_collector;
        state.pending_delegator_rewards = common.pending_delegator_rewards;
        state.bls_pubkey_compressed = common
            .bls_pubkey_compressed
            .ok_or(InstructionError::InvalidAccountData)?;
        if common.last_timestamp != BlockTimestamp::default() || state.last_timestamp().is_some() {
            state.set_last_timestamp(Some(common.last_timestamp.clone()));
        }
        state.latest_vote = common
            .votes
            .back()
            .map(|vote| NullableSlot(vote.slot()).into())
            .unwrap_or_default();
        state.root_slot = common
            .root_slot
            .map(|slot| NullableSlot(slot).into())
            .unwrap_or_default();
        state.authorized_voters_mut()?.purge_before(Epoch::MAX);
        for (&epoch, &voter) in common.authorized_voters.iter() {
            state.authorized_voters_mut()?.update(epoch, voter)?;
        }
        for &(epoch, cumulative, previous) in &common.epoch_credits {
            if (epoch, cumulative, previous) == (u64::MAX, u64::MAX, u64::MAX) {
                continue;
            }
            let entries = state.accumulated_lamports_ref()?;
            let last = entries.entries().iter().rev().find(|entry| {
                !(entry.epoch == u64::MAX
                    && entry.lamports == u64::MAX
                    && entry.prev_lamports == u64::MAX)
            });
            if last.is_some_and(|entry| entry.epoch > epoch) {
                continue;
            }
            let previous = last.map_or(0, |entry| entry.lamports);
            if cumulative >= previous
                && (cumulative > previous || last.is_none_or(|entry| entry.epoch != epoch))
            {
                state
                    .accumulated_lamports_mut()?
                    .update(epoch, cumulative.saturating_sub(previous))?;
            }
        }
        if let Some((epoch, inflation)) = self.commission_effective_epoch {
            if inflation {
                state.inflation_rewards_commission_mut()?.update(
                    epoch,
                    Commission::new(common.inflation_rewards_commission_bps),
                )?;
            } else {
                state
                    .block_revenue_commission_mut()?
                    .update(epoch, Commission::new(common.block_revenue_commission_bps))?;
            }
        }
        Ok(Some(state))
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn authorized_withdrawer(&self) -> &Pubkey {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.authorized_withdrawer,
        }
    }

    pub(crate) fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.authorized_withdrawer = authorized_withdrawer,
        }
    }

    #[cfg(test)]
    pub(crate) fn authorized_voters(&self) -> &AuthorizedVoters {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.authorized_voters,
        }
    }

    pub(crate) fn set_new_authorized_voter<F>(
        &mut self,
        authorized_pubkey: &Pubkey,
        current_epoch: Epoch,
        target_epoch: Epoch,
        bls_pubkey: Option<&[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
        verify: F,
    ) -> Result<(), InstructionError>
    where
        F: Fn(Pubkey) -> Result<(), InstructionError>,
    {
        let epoch_authorized_voter = self.get_and_update_authorized_voter(current_epoch)?;
        verify(epoch_authorized_voter)?;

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

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn commission(&self) -> u8 {
        match &self.target_state {
            TargetVoteState::V4(v4) => {
                (v4.inflation_rewards_commission_bps / 100).min(u8::MAX as u16) as u8
            }
        }
    }

    #[allow(clippy::arithmetic_side_effects)]
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_commission(&mut self, commission: u8) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                // Safety: u16::MAX > u8::MAX * 100
                v4.inflation_rewards_commission_bps = (commission as u16) * 100;
            }
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.inflation_rewards_commission_bps = commission_bps,
        }
    }

    pub(crate) fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.block_revenue_commission_bps = commission_bps,
        }
    }

    pub fn node_pubkey(&self) -> &Pubkey {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.node_pubkey,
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

    pub fn set_latest_vote_slot(&mut self, slot: Slot) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => {
                v4.votes = VecDeque::from([LandedVote {
                    lockout: Lockout::new(slot),
                    latency: 0,
                }])
            }
        }
    }

    pub fn latest_vote_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.votes.back().map(|vote| vote.lockout.slot()),
        }
    }

    pub fn root_slot(&self) -> Option<Slot> {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot,
        }
    }

    pub fn set_root_slot(&mut self, root_slot: Option<Slot>) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.root_slot = root_slot,
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn epoch_credits(&self) -> &Vec<(Epoch, u64, u64)> {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.epoch_credits,
        }
    }

    pub(crate) fn epoch_credits_mut(&mut self) -> &mut Vec<(Epoch, u64, u64)> {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => &mut v4.epoch_credits,
        }
    }

    pub fn last_timestamp(&self) -> &BlockTimestamp {
        match &self.target_state {
            TargetVoteState::V4(v4) => &v4.last_timestamp,
        }
    }

    pub fn set_last_timestamp(&mut self, timestamp: BlockTimestamp) {
        match &mut self.target_state {
            TargetVoteState::V4(v4) => v4.last_timestamp = timestamp,
        }
    }

    pub(crate) fn set_vote_account_state(
        &self,
        vote_account: &mut BorrowedInstructionAccount,
    ) -> Result<(), InstructionError> {
        if let Some(state) = self.updated_v5()? {
            return Self::set_vote_account_state_v5(vote_account, &state);
        }
        match &self.target_state {
            TargetVoteState::V4(v4) => {
                // If the account is not large enough to store the vote state, then attempt a realloc to make it large enough.
                // The realloc can only proceed if the vote account has balance sufficient for rent exemption at the new size.
                if (vote_account.get_data().len() < VoteStateV4::size_of())
                    && (!vote_account.is_rent_exempt_at_data_length(VoteStateV4::size_of())
                        || vote_account
                            .set_data_length(VoteStateV4::size_of())
                            .is_err())
                {
                    // Unlike with conversions to v3, we will not gracefully default to
                    // storing a v1_14_11. Instead, throw an error, as per SIMD-0185.
                    return Err(InstructionError::AccountNotRentExempt);
                }
                // Vote account is large enough to store the newest version of vote state
                vote_account.set_state(&VoteStateVersionsRef::V4(v4))
            }
        }
    }

    /// Stores a v5 state in an account of exactly `VOTE_STATE_V5_SIZE` bytes, resizing it first.
    ///
    /// Growing needs rent exemption at the new size. Shrinking drops the tail of an older
    /// version, since the SDK accepts only v5 accounts of that exact size.
    pub(crate) fn set_vote_account_state_v5(
        vote_account: &mut BorrowedInstructionAccount,
        state: &VoteStateV5,
    ) -> Result<(), InstructionError> {
        let len = vote_account.get_data().len();
        if len < VOTE_STATE_V5_SIZE
            && (!vote_account.is_rent_exempt_at_data_length(VOTE_STATE_V5_SIZE)
                || vote_account.set_data_length(VOTE_STATE_V5_SIZE).is_err())
        {
            return Err(InstructionError::AccountNotRentExempt);
        }
        if len > VOTE_STATE_V5_SIZE {
            vote_account.set_data_length(VOTE_STATE_V5_SIZE)?;
        }
        vote_account.set_state(&VoteStateVersionsRef::V5(state))
    }

    pub(crate) fn has_bls_pubkey(&self) -> bool {
        match &self.target_state {
            TargetVoteState::V4(v4) => v4.bls_pubkey_compressed.is_some(),
        }
    }

    pub fn init_vote_account_state(
        vote_account: &mut BorrowedInstructionAccount,
        vote_init: &VoteInit,
        clock: &Clock,
        target_version: VoteStateTargetVersion,
    ) -> Result<(), InstructionError> {
        let handler = match target_version {
            VoteStateTargetVersion::V4 => {
                let vote_state =
                    VoteStateV4::new_with_defaults(vote_account.get_key(), vote_init, clock);
                Self::new_v4(vote_state)
            }
        };
        handler.set_vote_account_state(vote_account)
    }

    pub fn init_vote_account_state_v2(
        vote_account: &mut BorrowedInstructionAccount,
        vote_init: &VoteInitV2,
        inflation_rewards_collector: &Pubkey,
        block_revenue_collector: &Pubkey,
        clock: &Clock,
        target_version: VoteStateTargetVersion,
    ) -> Result<(), InstructionError> {
        let handler = match target_version {
            VoteStateTargetVersion::V4 => {
                let vote_state = VoteStateV4::new(
                    vote_init,
                    inflation_rewards_collector,
                    block_revenue_collector,
                    clock,
                );
                Self::new_v4(vote_state)
            }
        };
        handler.set_vote_account_state(vote_account)
    }

    pub fn deinitialize_vote_account_state(
        vote_account: &mut BorrowedInstructionAccount,
        target_version: VoteStateTargetVersion,
    ) -> Result<(), InstructionError> {
        match target_version {
            VoteStateTargetVersion::V4 => {
                // As per SIMD-0185, clear the entire account.
                vote_account.get_data_mut()?.fill(0);
                Ok(())
            }
        }
    }

    pub fn check_vote_account_length(
        vote_account: &mut BorrowedInstructionAccount,
        target_version: VoteStateTargetVersion,
    ) -> Result<(), InstructionError> {
        let length = vote_account.get_data().len();
        let expected = match target_version {
            VoteStateTargetVersion::V4 => VoteStateV4::size_of(),
        };
        if length != expected {
            Err(InstructionError::InvalidAccountData)
        } else {
            Ok(())
        }
    }

    pub fn increment_credits(&mut self, epoch: Epoch, new_credits: NonZero<u64>) {
        /// A marker for vote accounts' epoch credit to indicate migration from tower to alpenwlow
        static AG_MIGRATION_EPOCH_CREDIT: (Epoch, u64, u64) = (Epoch::MAX, u64::MAX, u64::MAX);

        let Some(entry) = self.epoch_credits_mut().last_mut() else {
            // no entries, insert a new entry and we are done.
            self.epoch_credits_mut().push((epoch, new_credits.get(), 0));
            return;
        };

        // Latest element is the marker, start a new entry.
        if *entry == AG_MIGRATION_EPOCH_CREDIT {
            // If there was a tower entry before, its final credits forms this entry's initial credits.
            let len = self.epoch_credits().len();
            let final_tower_credits = if len >= 2 {
                assert_ne!(
                    self.epoch_credits()[len.saturating_sub(2)],
                    AG_MIGRATION_EPOCH_CREDIT
                );
                self.epoch_credits()[len.saturating_sub(2)].1
            } else {
                0
            };
            self.epoch_credits_mut().push((
                epoch,
                new_credits.get().saturating_add(final_tower_credits),
                final_tower_credits,
            ));
            while self.epoch_credits().len() > MAX_EPOCH_CREDITS_HISTORY {
                self.epoch_credits_mut().remove(0);
            }
            return;
        }

        let (entry_epoch, final_credits, initial_credits) = entry;

        // Latest element is the same epoch, simply increment final credits.
        if *entry_epoch == epoch {
            *final_credits = final_credits.saturating_add(new_credits.get());
            return;
        }

        // Different epochs but the latest epoch didn't earn any credits, reuse the entry.
        if final_credits == initial_credits {
            *entry_epoch = epoch;
            *final_credits = final_credits.saturating_add(new_credits.get());
            return;
        }

        // Different epochs and the latest epoch earned credits, insert a new entry.
        let entry = (
            epoch,
            new_credits.get().saturating_add(*final_credits),
            *final_credits,
        );
        self.epoch_credits_mut().push(entry);

        while self.epoch_credits().len() > MAX_EPOCH_CREDITS_HISTORY {
            self.epoch_credits_mut().remove(0);
        }
    }

    #[cfg(test)]
    pub(crate) fn credits(&self) -> u64 {
        if self.epoch_credits().is_empty() {
            0
        } else {
            self.epoch_credits().last().unwrap().1
        }
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn new_v4(vote_state: VoteStateV4) -> Self {
        Self {
            target_state: TargetVoteState::V4(vote_state),
            v5: None,
            commission_effective_epoch: None,
        }
    }

    /// Constructs a `VoteStateHandler` of the same version as the input `VoteStateVersions`.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the version of the input
    /// `VoteStateVersions` is not supported by `VoteStateHandler`.
    pub fn try_new_from_vote_state_versions(
        versions: VoteStateVersionsInline,
    ) -> Result<Self, InstructionError> {
        match versions {
            VoteStateVersionsInline::V4(state) => Ok(Self::new_v4(state)),
            VoteStateVersionsInline::V5(state) => Self::from_v5(state),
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

    /// Serializes `self` into the provided `data` buffer.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if serialization fails.
    pub fn serialize_into(&self, data: &mut [u8]) -> Result<(), InstructionError> {
        if let Some(state) = self.updated_v5()? {
            return state.write_account_data(data);
        }
        match &self.target_state {
            TargetVoteState::V4(v4) => {
                let versioned = VoteStateVersionsRef::V4(v4);
                wincode::serialize_into(data, &versioned)
                    .map_err(|_e| InstructionError::InvalidAccountData)
            }
        }
    }

    /// Serializes `self` into a new buffer of `len` bytes, zero-filling the bytes past the
    /// encoding.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the encoding exceeds `len` bytes.
    pub fn serialize_padded(&self, len: usize) -> Result<Vec<u8>, InstructionError> {
        if self.v5.is_some() {
            let mut data = vec![0; len];
            self.serialize_into(&mut data)?;
            return Ok(data);
        }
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

pub(crate) fn try_convert_to_vote_state_v4(
    versioned: VoteStateVersionsInline,
    vote_pubkey: &Pubkey,
) -> Result<VoteStateV4, InstructionError> {
    match versioned {
        VoteStateVersionsInline::Uninitialized => Err(InstructionError::UninitializedAccount),
        VoteStateVersionsInline::V1_14_11(state) => Ok(VoteStateV4 {
            node_pubkey: state.node_pubkey,
            authorized_withdrawer: state.authorized_withdrawer,
            inflation_rewards_collector: *vote_pubkey,
            block_revenue_collector: state.node_pubkey,
            inflation_rewards_commission_bps: u16::from(state.commission).saturating_mul(100),
            block_revenue_commission_bps: 10_000u16,
            pending_delegator_rewards: 0,
            bls_pubkey_compressed: None,
            votes: landed_votes_from_lockouts(state.votes),
            root_slot: state.root_slot,
            authorized_voters: state.authorized_voters.clone(),
            epoch_credits: state.epoch_credits,
            last_timestamp: state.last_timestamp,
        }),
        VoteStateVersionsInline::V3(state) => Ok(VoteStateV4 {
            node_pubkey: state.node_pubkey,
            authorized_withdrawer: state.authorized_withdrawer,
            inflation_rewards_collector: *vote_pubkey,
            block_revenue_collector: state.node_pubkey,
            inflation_rewards_commission_bps: u16::from(state.commission).saturating_mul(100),
            block_revenue_commission_bps: 10_000u16,
            pending_delegator_rewards: 0,
            bls_pubkey_compressed: None,
            votes: state.votes,
            root_slot: state.root_slot,
            authorized_voters: state.authorized_voters,
            epoch_credits: state.epoch_credits,
            last_timestamp: state.last_timestamp,
        }),
        VoteStateVersionsInline::V4(state) => Ok(state),
        // The program has no v5 target yet and never downgrades.
        VoteStateVersionsInline::V5(_) => Err(InstructionError::InvalidAccountData),
    }
}

fn landed_votes_from_lockouts(lockouts: VecDeque<Lockout>) -> VecDeque<LandedVote> {
    lockouts.into_iter().map(|lockout| lockout.into()).collect()
}

#[allow(clippy::arithmetic_side_effects)]
#[allow(clippy::type_complexity)]
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::id,
        solana_account::AccountSharedData,
        solana_clock::Clock,
        solana_epoch_schedule::MAX_LEADER_SCHEDULE_EPOCH_OFFSET,
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_sdk_ids::native_loader,
        solana_transaction_context::{
            instruction_accounts::InstructionAccount, transaction::TransactionContext,
        },
        solana_vote_interface::{
            authorized_voters::AuthorizedVoters,
            state::{
                BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BlockTimestamp, MAX_EPOCH_CREDITS_HISTORY,
                MAX_LOCKOUT_HISTORY, VoteInit, VoteState1_14_11, VoteStateV3, VoteStateVersions,
            },
        },
        std::collections::VecDeque,
        test_case::test_case,
    };

    /// Default block revenue commission rate in basis points (100%) per SIMD-0185.
    const DEFAULT_BLOCK_REVENUE_COMMISSION_BPS: u16 = 10_000;

    #[test]
    fn test_set_vote_account_state_v5_resizes_to_the_v5_size() {
        use solana_vote_interface::state::{
            VoteInitV2,
            vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
        };

        let state = VoteStateV5::new(
            &VoteInitV2::default(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &Clock::default(),
        );
        let rent = Rent::default();
        let funded = rent.minimum_balance(VOTE_STATE_V5_SIZE);

        for (len, lamports, expected) in [
            (100, funded, Ok(())),
            (VOTE_STATE_V5_SIZE, funded, Ok(())),
            (VoteStateV4::size_of(), funded, Ok(())),
            (100, funded - 1, Err(InstructionError::AccountNotRentExempt)),
        ] {
            let vote_pubkey = Pubkey::new_unique();
            let vote_account = AccountSharedData::new_with_data(lamports, vec![0xaa; len], &id());
            let transaction_context =
                mock_transaction_context(vote_pubkey, vote_account, rent.clone());
            let instruction_context = transaction_context.get_next_instruction_context().unwrap();
            let mut vote_account = instruction_context
                .try_borrow_instruction_account(0)
                .unwrap();

            assert_eq!(
                VoteStateHandler::set_vote_account_state_v5(&mut vote_account, &state),
                expected,
                "length {len}",
            );
            if expected.is_ok() {
                assert_eq!(vote_account.get_data().len(), VOTE_STATE_V5_SIZE);
                assert_eq!(
                    VoteStateVersionsInline::deserialize(vote_account.get_data()),
                    Ok(VoteStateVersionsInline::V5(state.clone())),
                    "length {len}",
                );
            }
        }
    }

    #[test]
    fn test_vote_state_versions_ref_v5_is_a_full_account() {
        use solana_vote_interface::state::{
            VoteInitV2,
            vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
        };

        let state = VoteStateV5::new(
            &VoteInitV2::default(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &Clock::default(),
        );
        let versioned = VoteStateVersionsRef::V5(&state);
        assert_eq!(
            wincode::serialized_size(&versioned).unwrap(),
            VOTE_STATE_V5_SIZE as u64
        );
        let encoded = wincode::serialize(&versioned).unwrap();
        let mut expected = vec![0xff; VOTE_STATE_V5_SIZE];
        state.write_account_data(&mut expected).unwrap();
        assert_eq!(encoded, expected);
        assert_eq!(
            VoteStateVersionsInline::deserialize(&encoded),
            Ok(VoteStateVersionsInline::V5(state)),
        );
    }

    #[test]
    fn test_vote_state_handler_compatibility() {
        let v4 = get_max_sized_vote_state_v4();
        let expected = wincode::serialize(&VoteStateVersions::V4(Box::new(v4.clone()))).unwrap();
        let handler = VoteStateHandler::new_v4(v4);
        let mut data = vec![0; VoteStateV4::size_of()];
        handler.serialize_into(&mut data).unwrap();
        assert_eq!(&data[..expected.len()], expected);
        let decoded = VoteStateVersionsInline::deserialize(&data).unwrap();
        assert_eq!(
            VoteStateHandler::try_new_from_vote_state_versions(decoded).unwrap(),
            handler,
        );

        let mut undersized_data = vec![0; expected.len() - 1];
        assert_eq!(
            handler.serialize_into(&mut undersized_data),
            Err(InstructionError::InvalidAccountData),
        );

        assert_eq!(handler.serialize_padded(data.len()), Ok(data));
        assert_eq!(
            handler.serialize_padded(expected.len()).as_ref(),
            Ok(&expected)
        );
        assert_eq!(
            handler.serialize_padded(expected.len() - 1),
            Err(InstructionError::InvalidAccountData),
        );
    }

    fn mock_transaction_context(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        rent: Rent,
    ) -> TransactionContext<'static> {
        let program_account = AccountSharedData::empty(0, &native_loader::id());
        let mut transaction_context = TransactionContext::new(
            vec![(id(), program_account), (vote_pubkey, vote_account)],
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
        vote_state
            .set_new_authorized_voter(&new_voter, 0, epoch_offset, None, |_| Ok(()))
            .unwrap();

        // Trying to set authorized voter for same epoch again should fail
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, 0, epoch_offset, None, |_| Ok(())),
            Err(VoteError::TooSoonToReauthorize.into())
        );

        // Setting the same authorized voter again should succeed
        vote_state
            .set_new_authorized_voter(&new_voter, 2, 2 + epoch_offset, None, |_| Ok(()))
            .unwrap();

        // Set a third and fourth authorized voter
        let new_voter2 = Pubkey::new_unique();
        vote_state
            .set_new_authorized_voter(&new_voter2, 3, 3 + epoch_offset, None, |_| Ok(()))
            .unwrap();

        let new_voter3 = Pubkey::new_unique();
        vote_state
            .set_new_authorized_voter(&new_voter3, 6, 6 + epoch_offset, None, |_| Ok(()))
            .unwrap();

        // Check can set back to original voter
        vote_state
            .set_new_authorized_voter(&original_voter, 9, 9 + epoch_offset, None, |_| Ok(()))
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
            handler
                .set_new_authorized_voter(&voter_a, 0, 10, None, |_| Ok(()))
                .unwrap();
            handler
                .set_new_authorized_voter(&voter_b, 0, 5, None, |_| Ok(()))
                .unwrap();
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
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, 1, 1, None, |_| Ok(())),
            Err(VoteError::TooSoonToReauthorize.into())
        );
        assert_eq!(
            vote_state.authorized_voters().get_authorized_voter(1),
            Some(*original_voter)
        );
        // Set a new authorized voter for a future epoch
        assert_eq!(
            vote_state.set_new_authorized_voter(&new_voter, 1, 2, None, |_| Ok(())),
            Ok(())
        );
        // Test that it's not possible to set a new authorized
        // voter within the same epoch, even if none has been
        // explicitly set before
        assert_eq!(
            vote_state.set_new_authorized_voter(original_voter, 3, 3, None, |_| Ok(())),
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
        vote_state
            .set_new_authorized_voter(&new_authorized_voter, 7, 9, None, |_| Ok(()))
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
        let (start_leader_schedule_epoch, _) = vote_state.authorized_voters().last().unwrap();
        let start_current_epoch =
            start_leader_schedule_epoch - MAX_LEADER_SCHEDULE_EPOCH_OFFSET + 1;

        for i in start_current_epoch..start_current_epoch + 2 * MAX_LEADER_SCHEDULE_EPOCH_OFFSET {
            vote_state
                .set_new_authorized_voter(
                    &Pubkey::new_unique(),
                    i,
                    i + MAX_LEADER_SCHEDULE_EPOCH_OFFSET,
                    None,
                    |_| Ok(()),
                )
                .unwrap();

            verify_serialize(vote_state.clone(), &mut max_sized_data);
        }
    }

    #[test_case(VoteStateHandler::new_v4(VoteStateV4::default()) ; "VoteStateV4")]
    fn test_vote_state_epoch_credits(mut vote_state: VoteStateHandler) {
        assert_eq!(vote_state.credits(), 0);
        assert_eq!(vote_state.epoch_credits().clone(), vec![]);

        let mut expected = vec![];
        let mut credits = 0;
        let epochs = (MAX_EPOCH_CREDITS_HISTORY + 2) as u64;
        for epoch in 0..epochs {
            for _j in 0..epoch {
                vote_state.increment_credits(epoch, NonZero::new(1).unwrap());
                credits += 1;
            }
            expected.push((epoch, credits, credits - epoch));
        }

        while expected.len() > MAX_EPOCH_CREDITS_HISTORY {
            expected.remove(0);
        }

        assert_eq!(vote_state.credits(), credits);
        assert_eq!(vote_state.epoch_credits().clone(), expected);
    }

    #[test_case(VoteStateHandler::new_v4(VoteStateV4::default()) ; "VoteStateV4")]
    fn test_vote_state_epoch0_no_credits(mut vote_state: VoteStateHandler) {
        assert_eq!(vote_state.epoch_credits().len(), 0);
        vote_state.increment_credits(1, NonZero::new(1).unwrap());
        assert_eq!(vote_state.epoch_credits().len(), 1);

        vote_state.increment_credits(2, NonZero::new(1).unwrap());
        assert_eq!(vote_state.epoch_credits().len(), 2);
    }

    #[test_case(VoteStateHandler::new_v4(VoteStateV4::default()) ; "VoteStateV4")]
    fn test_vote_state_increment_credits(mut vote_state: VoteStateHandler) {
        let credits = (MAX_EPOCH_CREDITS_HISTORY + 2) as u64;
        for i in 0..credits {
            vote_state.increment_credits(i, NonZero::new(1).unwrap());
        }
        assert_eq!(vote_state.credits(), credits);
        assert!(vote_state.epoch_credits().len() <= MAX_EPOCH_CREDITS_HISTORY);
    }

    fn init_vote_account_state_v4_and_assert(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        vote_init: &VoteInit,
        clock: &Clock,
        rent: Rent,
        expected_result: Result<(), InstructionError>,
    ) {
        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        // Initialize.
        let result = VoteStateHandler::init_vote_account_state(
            &mut vote_account,
            vote_init,
            clock,
            VoteStateTargetVersion::V4,
        );
        assert_eq!(result, expected_result);

        if result.is_ok() {
            let vote_state_versions = vote_account.get_state::<VoteStateVersions>().unwrap();
            assert!(matches!(vote_state_versions, VoteStateVersions::V4(_)));
            assert!(!vote_state_versions.is_uninitialized());

            // Verify fields.
            if let VoteStateVersions::V4(v4) = vote_state_versions {
                assert_eq!(v4.node_pubkey, vote_init.node_pubkey);
                assert_eq!(
                    v4.authorized_voters.get_authorized_voter(clock.epoch),
                    Some(vote_init.authorized_voter)
                );
                assert_eq!(v4.authorized_withdrawer, vote_init.authorized_withdrawer);
                assert_eq!(
                    v4.inflation_rewards_commission_bps,
                    (vote_init.commission as u16) * 100
                );

                // SIMD-0185 fields
                assert_eq!(v4.inflation_rewards_collector, vote_pubkey);
                assert_eq!(v4.block_revenue_collector, vote_init.node_pubkey);
                assert_eq!(
                    v4.block_revenue_commission_bps,
                    DEFAULT_BLOCK_REVENUE_COMMISSION_BPS
                );

                // Fields that should be default
                assert_eq!(v4.pending_delegator_rewards, 0);
                assert_eq!(v4.bls_pubkey_compressed, None);
                assert!(v4.votes.is_empty());
                assert_eq!(v4.root_slot, None);
                assert!(v4.epoch_credits.is_empty());
                assert_eq!(v4.last_timestamp, BlockTimestamp::default());
            } else {
                panic!("should be v4");
            }
        }
    }

    fn deinit_vote_account_state_v4_and_assert(
        vote_pubkey: Pubkey,
        vote_account: AccountSharedData,
        rent: Rent,
    ) {
        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        // Deinitialize.
        VoteStateHandler::deinitialize_vote_account_state(
            &mut vote_account,
            VoteStateTargetVersion::V4,
        )
        .unwrap();

        // Per SIMD-0185, V4 should completely zero out the account data.
        let account_data = vote_account.get_data();
        assert!(account_data.iter().all(|&b| b == 0),);

        // Vote account was completely zeroed, so this should deserialize as
        // uninitialized.
        let vote_state_versions = vote_account.get_state::<VoteStateVersions>().unwrap();
        assert!(matches!(
            vote_state_versions,
            VoteStateVersions::Uninitialized
        ));
        assert!(vote_state_versions.is_uninitialized());
    }

    #[test]
    fn test_init_vote_account_state_v4() {
        let vote_pubkey = Pubkey::new_unique();
        let vote_init = VoteInit {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_withdrawer: Pubkey::new_unique(),
            commission: 5,
        };
        let clock = Clock::default();
        let rent = Rent::default();

        // First create a vote account that's too small for v4.
        let v1_14_11_size = VoteState1_14_11::size_of();
        let lamports = rent.minimum_balance(v1_14_11_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Initialize - should fail.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent.clone(),
            Err(InstructionError::AccountNotRentExempt),
        );

        // Create a vote account that's too small for v4, but has enough
        // lamports for resize.
        let v4_size = VoteStateV4::size_of();
        let lamports = rent.minimum_balance(v4_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Initialize - should resize and create v4.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent.clone(),
            Ok(()),
        );

        // Now create a vote account that's large enough for v4.
        let lamports = rent.minimum_balance(v4_size);
        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; v4_size], &id());

        // Initialize - should create v4.
        init_vote_account_state_v4_and_assert(
            vote_pubkey,
            vote_account,
            &vote_init,
            &clock,
            rent,
            Ok(()),
        );
    }

    #[test]
    fn test_deinitialize_vote_account_state_v4() {
        let vote_pubkey = Pubkey::new_unique();
        let rent = Rent::default();

        // First create a vote account that's too small for v4.
        let v1_14_11_size = VoteState1_14_11::size_of();
        let lamports = rent.minimum_balance(v1_14_11_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Deinitialize - should fail.
        deinit_vote_account_state_v4_and_assert(vote_pubkey, vote_account, rent.clone());

        // Create a vote account that's too small for v4, but has enough
        // lamports for resize.
        let v4_size = VoteStateV4::size_of();
        let lamports = rent.minimum_balance(v4_size);
        let vote_account =
            AccountSharedData::new_with_data(lamports, vec![0; v1_14_11_size], &id());

        // Deinitialize - should resize and create v4.
        deinit_vote_account_state_v4_and_assert(vote_pubkey, vote_account, rent.clone());

        // Now create a vote account that's large enough for v4.
        let lamports = rent.minimum_balance(v4_size);
        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; v4_size], &id());

        // Deinitialize - should create v4.
        deinit_vote_account_state_v4_and_assert(vote_pubkey, vote_account, rent);
    }

    #[test]
    fn test_v4_commission_basis_points() {
        // Test that commission is properly converted to basis points
        // (multiplied by 100), as per SIMD-0185.
        let mut handler = VoteStateHandler::new_v4(VoteStateV4::default());

        for (input, expected) in [
            (0, 0),
            (1, 100),
            (5, 500),
            (10, 1_000),
            (25, 2_500),
            (50, 5_000),
            (75, 7_500),
            (100, 10_000),
            (255, 25_500),
        ] {
            handler.set_commission(input);
            assert_eq!(handler.commission(), input);

            // Verify the internal V4 state has the correct basis points.
            let vote_state_v4 = handler.as_ref_v4();
            assert_eq!(vote_state_v4.inflation_rewards_commission_bps, expected);
        }
    }

    #[test]
    fn test_v4_commission_getter_clamps_extreme_bps() {
        // Verify commission() clamps to u8::MAX for extreme bps values
        // instead of wrapping around. SIMD-0291 allows storing any u16 as
        // inflation_rewards_commission_bps — the legacy getter must not
        // produce misleading values.
        for (bps, expected) in [
            (10_000, 100),   // normal
            (25_500, 255),   // exact boundary, no clamping needed
            (25_501, 255),   // just past boundary, clamped
            (25_600, 255),   // would wrap to 0 without clamping
            (u16::MAX, 255), // would wrap to 143 without clamping
        ] {
            let vote_state = VoteStateV4 {
                inflation_rewards_commission_bps: bps,
                ..Default::default()
            };
            let handler = VoteStateHandler::new_v4(vote_state);
            assert_eq!(handler.commission(), expected);
        }
    }

    #[test]
    fn test_commission_v3_v4_preserved() {
        // Verify commission() returns the same value through V3→V4 migration.
        let vote_pubkey = Pubkey::new_unique();
        for n in [0u8, 1, 50, 100, 101, 255] {
            let v3 = VoteStateV3 {
                commission: n,
                ..Default::default()
            };

            let versioned = VoteStateVersionsInline::V3(v3);
            let migrated = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();
            let migrated_handler = VoteStateHandler::new_v4(migrated);
            assert_eq!(migrated_handler.commission(), n);
            assert_eq!(
                migrated_handler
                    .as_ref_v4()
                    .inflation_rewards_commission_bps,
                n as u16 * 100
            );
        }
    }

    #[test]
    fn test_v4_conversion_from_all_versions() {
        // Test conversion from all vote state versions to v4 per SIMD-0185.
        let vote_pubkey = Pubkey::new_unique();
        let node_pubkey = Pubkey::new_unique();
        let authorized_voter = Pubkey::new_unique();
        let authorized_withdrawer = Pubkey::new_unique();
        let commission = 42u8;
        let votes = vec![Lockout::new(100)];
        let votes_deque: VecDeque<Lockout> = votes.iter().cloned().collect();
        let epoch_credits = vec![(5, 200, 100)];
        let root_slot = Some(50);

        // Helper to verify v4 defaults per SIMD-0185.
        let verify_v4_defaults = |v4_state: &VoteStateV4, expected_commission_bps: u16| {
            assert_eq!(
                v4_state.inflation_rewards_commission_bps,
                expected_commission_bps
            );
            assert_eq!(v4_state.inflation_rewards_collector, vote_pubkey);
            assert_eq!(v4_state.block_revenue_collector, node_pubkey);
            assert_eq!(
                v4_state.block_revenue_commission_bps,
                DEFAULT_BLOCK_REVENUE_COMMISSION_BPS
            );
            assert_eq!(v4_state.pending_delegator_rewards, 0);
            assert_eq!(v4_state.bls_pubkey_compressed, None);
        };

        // V0_23_5
        // NOTE: On target_os = "solana", VoteState0_23_5::deserialize should
        // fail, but we can't replicate that in these unit tests. This should
        // be tested in the program's processor tests.

        // V1_14_11
        {
            let vote_state_v2 = VoteState1_14_11 {
                node_pubkey,
                authorized_withdrawer,
                commission,
                authorized_voters: AuthorizedVoters::new(0, authorized_voter),
                votes: votes_deque,
                epoch_credits: epoch_credits.clone(),
                root_slot,
                ..VoteState1_14_11::default()
            };

            let versioned = VoteStateVersionsInline::V1_14_11(vote_state_v2.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Compare fields that were already present in V1_14_11.
            assert_eq!(vote_state_v4.node_pubkey, node_pubkey);
            assert_eq!(vote_state_v4.authorized_withdrawer, authorized_withdrawer);
            assert_eq!(
                vote_state_v4.authorized_voters,
                vote_state_v2.authorized_voters
            );
            assert_eq!(vote_state_v4.epoch_credits, epoch_credits);
            assert_eq!(vote_state_v4.root_slot, root_slot);
            assert_eq!(vote_state_v4.votes.len(), vote_state_v2.votes.len());
            for (v4_vote, v2_vote) in vote_state_v4.votes.iter().zip(vote_state_v2.votes.iter()) {
                assert_eq!(v4_vote.lockout, *v2_vote);
            }

            // Verify SIMD-0185 defaults.
            verify_v4_defaults(&vote_state_v4, (commission as u16) * 100);
        }

        // V3
        {
            let vote_init = VoteInit {
                node_pubkey,
                authorized_voter,
                authorized_withdrawer,
                commission,
            };
            let mut vote_state_v3 = VoteStateV3::new(&vote_init, &Clock::default());
            for lockout in &votes {
                vote_state_v3.votes.push_back(LandedVote {
                    latency: 1,
                    lockout: *lockout,
                });
            }
            vote_state_v3.epoch_credits = epoch_credits.clone();
            vote_state_v3.root_slot = root_slot;

            let versioned = VoteStateVersionsInline::V3(vote_state_v3.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Compare fields that were already present in V3.
            assert_eq!(vote_state_v4.node_pubkey, node_pubkey);
            assert_eq!(vote_state_v4.authorized_withdrawer, authorized_withdrawer);
            assert_eq!(
                vote_state_v4.authorized_voters,
                vote_state_v3.authorized_voters
            );
            assert_eq!(vote_state_v4.epoch_credits, epoch_credits);
            assert_eq!(vote_state_v4.root_slot, root_slot);
            assert_eq!(vote_state_v4.last_timestamp, vote_state_v3.last_timestamp);
            assert_eq!(vote_state_v4.votes, vote_state_v3.votes);

            // Verify SIMD-0185 defaults.
            verify_v4_defaults(&vote_state_v4, (commission as u16) * 100);
        }

        // V4
        {
            let mut initial_vote_state_v4 = VoteStateV4 {
                node_pubkey,
                authorized_withdrawer,
                inflation_rewards_commission_bps: 1234,
                block_revenue_commission_bps: 5678,
                inflation_rewards_collector: Pubkey::new_unique(),
                block_revenue_collector: Pubkey::new_unique(),
                pending_delegator_rewards: 999,
                bls_pubkey_compressed: Some([42; BLS_PUBLIC_KEY_COMPRESSED_SIZE]),
                authorized_voters: AuthorizedVoters::new(0, authorized_voter),
                epoch_credits,
                root_slot,
                ..VoteStateV4::default()
            };
            for lockout in &votes {
                initial_vote_state_v4.votes.push_back(LandedVote {
                    latency: 1,
                    lockout: *lockout,
                });
            }

            let versioned = VoteStateVersionsInline::V4(initial_vote_state_v4.clone());
            let vote_state_v4 = try_convert_to_vote_state_v4(versioned, &vote_pubkey).unwrap();

            // Should be an exact copy.
            assert_eq!(vote_state_v4, initial_vote_state_v4);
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

    #[test_case(
        VoteState1_14_11::size_of(),
        false,
        Err(InstructionError::AccountNotRentExempt);
        "v1_14_11 size insufficient lamports - no fallback"
    )]
    #[test_case(
        VoteState1_14_11::size_of(),
        true,
        Ok(());
        "v1_14_11 size sufficient lamports - resize and succeed"
    )]
    #[test_case(
        VoteStateV4::size_of(),
        true,
        Ok(());
        "v4 properly sized with rent-exempt lamports - succeed"
    )]
    fn test_v4_resize_behavior(
        account_size: usize,
        sufficient_lamports: bool,
        expected_result: Result<(), InstructionError>,
    ) {
        let vote_pubkey = Pubkey::new_unique();
        let node_pubkey = Pubkey::new_unique();
        let authorized_voter = Pubkey::new_unique();
        let authorized_withdrawer = Pubkey::new_unique();
        let rent = Rent::default();

        let vote_init = VoteInit {
            node_pubkey,
            authorized_voter,
            authorized_withdrawer,
            commission: 42,
        };

        let lamports = if sufficient_lamports {
            rent.minimum_balance(VoteStateV4::size_of())
        } else {
            rent.minimum_balance(account_size)
        };

        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; account_size], &id());

        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account_borrowed = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        let result = VoteStateHandler::init_vote_account_state(
            &mut vote_account_borrowed,
            &vote_init,
            &Clock::default(),
            VoteStateTargetVersion::V4,
        );

        assert_eq!(result, expected_result);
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
        vote_state
            .set_new_authorized_voter(&new_voter, 0, 1, Some(&bls_pubkey_compressed), |_| Ok(()))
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
        vote_state
            .set_new_authorized_voter(
                &newer_voter,
                1,
                2,
                Some(&newer_bls_pubkey_compressed),
                |_| Ok(()),
            )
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
            // commission() should return bps / 100
            assert_eq!(handler.commission(), (bps / 100) as u8);
        }

        // Now test values > 10,000 are allowed at program level.
        // Capping happens during reward calculation, not storage.
        for bps in [10_001, 15_000, u16::MAX] {
            handler.set_inflation_rewards_commission_bps(bps);
            let v4 = handler.as_ref_v4();
            assert_eq!(v4.inflation_rewards_commission_bps, bps);
        }
    }

    #[test]
    fn test_init_vote_account_state_v2() {
        let vote_pubkey = Pubkey::new_unique();
        let inflation_rewards_collector = Pubkey::new_unique();
        let block_revenue_collector = Pubkey::new_unique();
        let vote_init = VoteInitV2 {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_voter_bls_pubkey: [7u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            authorized_voter_bls_proof_of_possession: [8u8;
                BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
            authorized_withdrawer: Pubkey::new_unique(),
            inflation_rewards_commission_bps: 1_234,
            block_revenue_commission_bps: 5_678,
        };
        let clock = Clock::default();
        let rent = Rent::default();

        let v4_size = VoteStateV4::size_of();
        let lamports = rent.minimum_balance(v4_size);
        let vote_account = AccountSharedData::new_with_data(lamports, vec![0; v4_size], &id());

        let transaction_context = mock_transaction_context(vote_pubkey, vote_account, rent);
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();
        let mut vote_account = instruction_context
            .try_borrow_instruction_account(0)
            .unwrap();

        VoteStateHandler::init_vote_account_state_v2(
            &mut vote_account,
            &vote_init,
            &inflation_rewards_collector,
            &block_revenue_collector,
            &clock,
            VoteStateTargetVersion::V4,
        )
        .unwrap();

        let VoteStateVersions::V4(v4) = vote_account.get_state::<VoteStateVersions>().unwrap()
        else {
            panic!("should be v4");
        };

        assert_eq!(v4.node_pubkey, vote_init.node_pubkey);
        assert_eq!(
            v4.authorized_voters.get_authorized_voter(clock.epoch),
            Some(vote_init.authorized_voter),
        );
        assert_eq!(v4.authorized_withdrawer, vote_init.authorized_withdrawer);
        assert_eq!(
            v4.bls_pubkey_compressed,
            Some(vote_init.authorized_voter_bls_pubkey),
        );
        assert_eq!(
            v4.inflation_rewards_commission_bps,
            vote_init.inflation_rewards_commission_bps,
        );
        assert_eq!(
            v4.block_revenue_commission_bps,
            vote_init.block_revenue_commission_bps,
        );
        assert_eq!(v4.inflation_rewards_collector, inflation_rewards_collector);
        assert_eq!(v4.block_revenue_collector, block_revenue_collector);
        assert_eq!(v4.pending_delegator_rewards, 0);
        assert!(v4.votes.is_empty());
        assert_eq!(v4.root_slot, None);
        assert!(v4.epoch_credits.is_empty());
        assert_eq!(v4.last_timestamp, BlockTimestamp::default());
    }
}
