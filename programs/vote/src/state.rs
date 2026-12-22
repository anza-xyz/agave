//! Common interface over the versions of vote account state.

pub(crate) mod v4;

use {
    solana_clock::Epoch,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_vote_interface::{
        error::VoteError,
        state::{
            BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteStateV4,
            vote_state_v5::{Commission, VoteStateV5},
        },
    },
    v4::get_and_update_authorized_voter,
};

pub trait VoteState {
    fn authorized_withdrawer(&self) -> &Pubkey;
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_collector(&self) -> &Pubkey;
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_collector(&self) -> &Pubkey;
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_commission_bps(&self) -> u16;
    fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16);
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn node_pubkey(&self) -> &Pubkey;
    fn set_node_pubkey(&mut self, node_pubkey: Pubkey);
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_commission_bps(&self) -> u16;
    fn set_block_revenue_commission_bps(&mut self, commission_bps: u16);
    fn set_inflation_rewards_collector(&mut self, collector: Pubkey);
    fn set_block_revenue_collector(&mut self, collector: Pubkey);
    fn has_bls_pubkey(&self) -> bool;
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn bls_pubkey_compressed(&self) -> Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>;
    fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey);
    fn set_new_authorized_voter<F>(
        &mut self,
        authorized_pubkey: &Pubkey,
        current_epoch: Epoch,
        target_epoch: Epoch,
        bls_pubkey: Option<&[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
        verify: F,
    ) -> Result<(), InstructionError>
    where
        Self: Sized,
        F: Fn(Pubkey) -> Result<(), InstructionError>;
    fn pending_delegator_rewards(&self) -> u64;
    fn last_epoch_with_credits(&self) -> Result<Option<Epoch>, InstructionError>;
}

impl VoteState for VoteStateV4 {
    fn authorized_withdrawer(&self) -> &Pubkey {
        &self.authorized_withdrawer
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_collector(&self) -> &Pubkey {
        &self.inflation_rewards_collector
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_collector(&self) -> &Pubkey {
        &self.block_revenue_collector
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_commission_bps(&self) -> u16 {
        self.inflation_rewards_commission_bps
    }

    fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        self.inflation_rewards_commission_bps = commission_bps;
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn node_pubkey(&self) -> &Pubkey {
        &self.node_pubkey
    }

    fn set_node_pubkey(&mut self, node_pubkey: Pubkey) {
        self.node_pubkey = node_pubkey;
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_commission_bps(&self) -> u16 {
        self.block_revenue_commission_bps
    }

    fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        self.block_revenue_commission_bps = commission_bps;
    }

    fn set_inflation_rewards_collector(&mut self, collector: Pubkey) {
        self.inflation_rewards_collector = collector;
    }

    fn set_block_revenue_collector(&mut self, collector: Pubkey) {
        self.block_revenue_collector = collector;
    }

    fn has_bls_pubkey(&self) -> bool {
        self.bls_pubkey_compressed.is_some()
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn bls_pubkey_compressed(&self) -> Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]> {
        self.bls_pubkey_compressed
    }

    fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        self.authorized_withdrawer = authorized_withdrawer;
    }

    fn set_new_authorized_voter<F>(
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
        let epoch_authorized_voter = get_and_update_authorized_voter(self, current_epoch)?;
        verify(epoch_authorized_voter)?;

        // The offset in slots `n` on which the target_epoch
        // (default value `DEFAULT_LEADER_SCHEDULE_SLOT_OFFSET`) is
        // calculated is the number of slots available from the
        // first slot `S` of an epoch in which to set a new voter for
        // the epoch at `S` + `n`
        if self.authorized_voters.contains(target_epoch) {
            return Err(VoteError::TooSoonToReauthorize.into());
        }

        self.authorized_voters
            .insert(target_epoch, *authorized_pubkey);

        if bls_pubkey.is_some() {
            self.bls_pubkey_compressed = bls_pubkey.copied();
        }

        Ok(())
    }

    fn pending_delegator_rewards(&self) -> u64 {
        self.pending_delegator_rewards
    }

    fn last_epoch_with_credits(&self) -> Result<Option<Epoch>, InstructionError> {
        Ok(self.epoch_credits.last().map(|(epoch, _, _)| *epoch))
    }
}

impl VoteState for VoteStateV5 {
    fn authorized_withdrawer(&self) -> &Pubkey {
        &self.authorized_withdrawer
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_collector(&self) -> &Pubkey {
        &self.inflation_rewards_collector
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_collector(&self) -> &Pubkey {
        &self.block_revenue_collector
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn inflation_rewards_commission_bps(&self) -> u16 {
        self.inflation_rewards_commission_bps.get_unclamped()
    }

    fn set_inflation_rewards_commission_bps(&mut self, commission_bps: u16) {
        self.inflation_rewards_commission_bps = Commission::new(commission_bps);
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn node_pubkey(&self) -> &Pubkey {
        &self.node_pubkey
    }

    fn set_node_pubkey(&mut self, node_pubkey: Pubkey) {
        self.node_pubkey = node_pubkey;
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn block_revenue_commission_bps(&self) -> u16 {
        self.block_revenue_commission_bps.get_unclamped()
    }

    fn set_block_revenue_commission_bps(&mut self, commission_bps: u16) {
        self.block_revenue_commission_bps = Commission::new(commission_bps);
    }

    fn set_inflation_rewards_collector(&mut self, collector: Pubkey) {
        self.inflation_rewards_collector = collector;
    }

    fn set_block_revenue_collector(&mut self, collector: Pubkey) {
        self.block_revenue_collector = collector;
    }

    fn has_bls_pubkey(&self) -> bool {
        true
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    fn bls_pubkey_compressed(&self) -> Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]> {
        Some(self.bls_pubkey_compressed)
    }

    fn set_authorized_withdrawer(&mut self, authorized_withdrawer: Pubkey) {
        self.authorized_withdrawer = authorized_withdrawer;
    }

    fn set_new_authorized_voter<F>(
        &mut self,
        authorized_pubkey: &Pubkey,
        _current_epoch: Epoch,
        target_epoch: Epoch,
        bls_pubkey: Option<&[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
        verify: F,
    ) -> Result<(), InstructionError>
    where
        F: Fn(Pubkey) -> Result<(), InstructionError>,
    {
        verify(self.authorized_voter().pubkey)?;
        self.set_authorized_voter(target_epoch, *authorized_pubkey)?;
        if let Some(bls_pubkey) = bls_pubkey {
            self.bls_pubkey_compressed = *bls_pubkey;
        }
        Ok(())
    }

    fn pending_delegator_rewards(&self) -> u64 {
        self.pending_delegator_rewards
    }

    fn last_epoch_with_credits(&self) -> Result<Option<Epoch>, InstructionError> {
        Ok(self
            .accumulated_lamports_ref()?
            .entries()
            .last()
            .map(|entry| entry.epoch))
    }
}
