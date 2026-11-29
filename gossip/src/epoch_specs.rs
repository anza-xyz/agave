use {
    solana_pubkey::Pubkey,
    std::{collections::HashMap, sync::Arc},
};

pub trait EpochSpecs: Send + Sync {
    fn current_epoch_staked_nodes(&mut self) -> Arc<HashMap<Pubkey, /*stake:*/ u64>>;
    /// Returns true if gossip packet signatures are verified under the
    /// SIMD-0376 rules, i.e. SIMD-0376 is active in the root bank.
    fn use_simd0376_signature_verification(&self) -> bool;
    fn clone_box(&self) -> Box<dyn EpochSpecs>;
}
