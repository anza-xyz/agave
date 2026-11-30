//! Invoke-context callbacks shared by the conformance harnesses.

use solana_svm_callback::InvokeContextCallback;
#[cfg(feature = "conformance")]
use {
    agave_feature_set::FeatureSet,
    agave_precompiles::{get_precompile, is_precompile},
    solana_precompile_error::PrecompileError,
    solana_pubkey::Pubkey,
};

/// Default callback. No precompile support.
pub struct DefaultCallback;

impl InvokeContextCallback for DefaultCallback {}

/// Conformance callback. Full precompile support, verified under
/// `feature_set`.
#[cfg(feature = "conformance")]
pub struct ConformanceCallback {
    pub epoch_total_stake: u64,
    /// Features the precompiles verify under. Harnesses set this to the
    /// fixture's feature set, since precompile behavior can depend on features
    /// that `SVMFeatureSet` does not carry.
    pub feature_set: FeatureSet,
}

#[cfg(feature = "conformance")]
impl Default for ConformanceCallback {
    fn default() -> Self {
        Self {
            epoch_total_stake: 0,
            feature_set: FeatureSet::all_enabled(),
        }
    }
}

#[cfg(feature = "conformance")]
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
            precompile.verify(data, &instruction_datas, &self.feature_set)
        } else {
            Err(PrecompileError::InvalidPublicKey)
        }
    }
}
