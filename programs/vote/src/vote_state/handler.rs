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
#[cfg(test)]
use solana_vote_interface::authorized_voters::AuthorizedVoters;
use {
    super::{VoteStateVersionsInline, v4},
    solana_clock::{Epoch, Slot},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_transaction_context::instruction_accounts::BorrowedInstructionAccount,
    solana_vote_interface::state::{BLS_PUBLIC_KEY_COMPRESSED_SIZE, BlockTimestamp, VoteStateV4},
    std::num::NonZero,
};

/// Vote state handler for
/// * Deserializing vote state
/// * Converting vote state in-memory to `VoteStateV4`
/// * Operating on the vote state data
/// * Serializing the resulting state to the vote account
#[derive(Clone, Debug, PartialEq)]
pub struct VoteStateHandler {
    vote_state: VoteStateV4,
}

impl VoteStateHandler {
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn authorized_withdrawer(&self) -> &Pubkey {
        &self.vote_state.authorized_withdrawer
    }

    pub(crate) fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        self.vote_state.authorized_withdrawer = authorized_withdrawer;
    }

    #[cfg(test)]
    pub(crate) fn authorized_voters(&self) -> &AuthorizedVoters {
        &self.vote_state.authorized_voters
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
        v4::set_new_authorized_voter(
            &mut self.vote_state,
            authorized_pubkey,
            current_epoch,
            target_epoch,
            bls_pubkey,
            verify,
        )
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn commission(&self) -> u8 {
        (self.vote_state.inflation_rewards_commission_bps / 100).min(u8::MAX as u16) as u8
    }

    #[allow(clippy::arithmetic_side_effects)]
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_commission(&mut self, commission: u8) {
        // Safety: u16::MAX > u8::MAX * 100
        self.vote_state.inflation_rewards_commission_bps = (commission as u16) * 100;
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        self.vote_state.inflation_rewards_commission_bps = commission_bps;
    }

    pub(crate) fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        self.vote_state.block_revenue_commission_bps = commission_bps;
    }

    pub fn node_pubkey(&self) -> &Pubkey {
        &self.vote_state.node_pubkey
    }

    pub(crate) fn set_node_pubkey(&mut self, node_pubkey: Pubkey) {
        self.vote_state.node_pubkey = node_pubkey;
    }

    pub(crate) fn set_inflation_rewards_collector(&mut self, collector: Pubkey) {
        self.vote_state.inflation_rewards_collector = collector;
    }

    pub(crate) fn set_block_revenue_collector(&mut self, collector: Pubkey) {
        self.vote_state.block_revenue_collector = collector;
    }

    pub(crate) fn pending_delegator_rewards(&self) -> u64 {
        self.vote_state.pending_delegator_rewards
    }

    pub(crate) fn add_pending_delegator_rewards(
        &mut self,
        amount: u64,
    ) -> Result<(), InstructionError> {
        self.vote_state.pending_delegator_rewards = self
            .vote_state
            .pending_delegator_rewards
            .checked_add(amount)
            .ok_or(InstructionError::ArithmeticOverflow)?;
        Ok(())
    }

    pub fn set_latest_vote_slot(&mut self, slot: Slot) {
        v4::set_latest_vote_slot(&mut self.vote_state, slot);
    }

    pub fn latest_vote_slot(&self) -> Option<Slot> {
        v4::latest_vote_slot(&self.vote_state)
    }

    pub fn root_slot(&self) -> Option<Slot> {
        self.vote_state.root_slot
    }

    pub fn set_root_slot(&mut self, root_slot: Option<Slot>) {
        self.vote_state.root_slot = root_slot;
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn epoch_credits(&self) -> &Vec<(Epoch, u64, u64)> {
        &self.vote_state.epoch_credits
    }

    pub fn last_timestamp(&self) -> &BlockTimestamp {
        &self.vote_state.last_timestamp
    }

    pub fn set_last_timestamp(&mut self, timestamp: BlockTimestamp) {
        self.vote_state.last_timestamp = timestamp;
    }

    pub(crate) fn set_vote_account_state(
        &self,
        vote_account: &mut BorrowedInstructionAccount,
    ) -> Result<(), InstructionError> {
        v4::set_vote_state(vote_account, &self.vote_state)
    }

    pub(crate) fn has_bls_pubkey(&self) -> bool {
        self.vote_state.bls_pubkey_compressed.is_some()
    }

    pub fn increment_credits(&mut self, epoch: Epoch, new_credits: NonZero<u64>) {
        v4::increment_credits(&mut self.vote_state, epoch, new_credits);
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn new_v4(vote_state: VoteStateV4) -> Self {
        Self { vote_state }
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
        &self.vote_state
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn unwrap_v4(self) -> VoteStateV4 {
        self.vote_state
    }

    /// Serializes `self` into the provided `data` buffer.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if serialization fails.
    pub fn serialize_into(&self, data: &mut [u8]) -> Result<(), InstructionError> {
        v4::serialize_into(&self.vote_state, data)
    }

    /// Serializes `self` into a new buffer of `len` bytes, zero-filling the bytes past the
    /// encoding.
    ///
    /// Returns `Err(InstructionError::InvalidAccountData)` if the encoding exceeds `len` bytes.
    pub fn serialize_padded(&self, len: usize) -> Result<Vec<u8>, InstructionError> {
        v4::serialize_padded(&self.vote_state, len)
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn serialize(self) -> Vec<u8> {
        self.serialize_padded(VoteStateV4::size_of()).unwrap()
    }
}

#[allow(clippy::arithmetic_side_effects)]
#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_pubkey::Pubkey,
        solana_vote_interface::state::{VoteStateV3, VoteStateV4},
    };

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
            let migrated = v4::try_convert(versioned, &vote_pubkey).unwrap();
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
}
