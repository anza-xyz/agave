//! Common interface over the versions of vote account state.

pub(crate) mod v4;

use {
    solana_pubkey::Pubkey,
    solana_vote_interface::state::{
        VoteStateV4,
        vote_state_v5::{Commission, VoteStateV5},
    },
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
}
