use {
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    std::{collections::HashMap, sync::Arc},
};

pub trait EpochSpecs: Send + Sync {
    fn current_epoch_staked_nodes(&mut self) -> Arc<HashMap<Pubkey, /*stake:*/ u64>>;
    fn epoch_slots(&mut self) -> u64;
    /// Returns true if shreds of `slot` must carry the Merkle proof size
    /// implied by a 32:32 FEC set.
    fn should_enforce_correct_proof_size(&self, slot: Slot) -> bool;
    /// Returns true if gossip packet signatures are verified under the
    /// SIMD-0376 rules, i.e. SIMD-0376 is active in the root bank.
    fn use_simd0376_signature_verification(&self) -> bool;
    /// Returns true if the signatures of shreds of `slot` are verified under
    /// the SIMD-0376 rules. Like other shred features, this takes effect one
    /// epoch after activation.
    fn use_simd0376_for_shred(&self, slot: Slot) -> bool;
    fn clone_box(&self) -> Box<dyn EpochSpecs>;
    fn root_slot(&self) -> Slot;
}

#[cfg(feature = "dev-context-only-utils")]
#[derive(Clone)]
pub struct TestEpochSpecs {
    pub staked_nodes: Arc<HashMap<Pubkey, u64>>,
    pub slots_in_epoch: u64,
    pub enforce_correct_proof_size: bool,
    pub root_slot: Slot,
}

#[cfg(feature = "dev-context-only-utils")]
impl EpochSpecs for TestEpochSpecs {
    fn current_epoch_staked_nodes(&mut self) -> Arc<HashMap<Pubkey, u64>> {
        Arc::clone(&self.staked_nodes)
    }
    fn epoch_slots(&mut self) -> u64 {
        self.slots_in_epoch
    }
    fn should_enforce_correct_proof_size(&self, _slot: Slot) -> bool {
        self.enforce_correct_proof_size
    }
    fn use_simd0376_signature_verification(&self) -> bool {
        false
    }
    fn use_simd0376_for_shred(&self, _slot: Slot) -> bool {
        false
    }
    fn clone_box(&self) -> Box<dyn EpochSpecs> {
        Box::new(self.clone())
    }
    fn root_slot(&self) -> Slot {
        self.root_slot
    }
}
