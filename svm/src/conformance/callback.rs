//! Invoke-context callbacks shared by the conformance harnesses.

use {
    agave_feature_set::FeatureSet,
    agave_precompiles::{get_precompile, is_precompile},
    solana_precompile_error::PrecompileError,
    solana_pubkey::Pubkey,
    solana_svm_callback::InvokeContextCallback,
};

/// Conformance callback. Full precompile support across all features.
#[derive(Default)]
pub struct ConformanceCallback {
    pub epoch_total_stake: u64,
}

impl InvokeContextCallback for ConformanceCallback {
    fn get_epoch_stake(&self) -> u64 {
        self.epoch_total_stake
    }

    fn is_precompile(&self, program_id: &Pubkey) -> bool {
        is_precompile(program_id, |_| true)
    }

    fn process_precompile(
        &self,
        program_id: &Pubkey,
        data: &[u8],
        instruction_datas: Vec<&[u8]>,
    ) -> Result<(), PrecompileError> {
        if let Some(precompile) = get_precompile(program_id, |_| true) {
            precompile.verify(data, &instruction_datas, &FeatureSet::all_enabled())
        } else {
            Err(PrecompileError::InvalidPublicKey)
        }
    }
}
