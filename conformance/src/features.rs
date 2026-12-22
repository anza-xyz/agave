//! Solfuzz always enables features that have been cleaned up or activated
//! on all clusters.

use {
    agave_feature_set::{FEATURES, FeatureStatus},
    solana_svm::conformance::feature_set::feature_u64,
    std::sync::LazyLock,
};

#[derive(Default)]
struct FeatureLists {
    hardcoded: Vec<u64>,
    supported: Vec<u64>,
}

impl FeatureLists {
    fn add(&mut self, id: u64, status: FeatureStatus) {
        match status {
            FeatureStatus::Reserved | FeatureStatus::Reverted => {}
            FeatureStatus::Implemented => self.supported.push(id),
            FeatureStatus::Activated | FeatureStatus::CleanedUp => self.hardcoded.push(id),
        }
    }
}

static FEATURE_LISTS: LazyLock<FeatureLists> = LazyLock::new(|| {
    let mut lists = FeatureLists::default();
    for (id, _, status) in FEATURES {
        lists.add(feature_u64(id), *status);
    }
    lists.hardcoded.sort_unstable();
    lists.supported.sort_unstable();
    lists
});

#[repr(C)]
pub struct SolCompatFeatures {
    struct_size: u64,
    hardcoded_features: *const u64,
    hardcoded_features_len: u64,
    supported_features: *const u64,
    supported_features_len: u64,
}

// SAFETY: Both pointers refer to immutable arrays with static lifetimes.
unsafe impl Send for SolCompatFeatures {}
unsafe impl Sync for SolCompatFeatures {}

static FFI_FEATURES: LazyLock<SolCompatFeatures> = LazyLock::new(|| SolCompatFeatures {
    struct_size: size_of::<SolCompatFeatures>() as u64,
    hardcoded_features: FEATURE_LISTS.hardcoded.as_ptr(),
    hardcoded_features_len: FEATURE_LISTS.hardcoded.len() as u64,
    supported_features: FEATURE_LISTS.supported.as_ptr(),
    supported_features_len: FEATURE_LISTS.supported.len() as u64,
});

/// Returns a read-only view of the feature IDs, valid until the library is unloaded.
#[unsafe(no_mangle)]
pub extern "C" fn sol_compat_get_features_v1() -> *const SolCompatFeatures {
    &*FFI_FEATURES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_feature_status_lists() {
        let mut lists = FeatureLists::default();
        lists.add(1, FeatureStatus::Reserved);
        lists.add(2, FeatureStatus::Implemented);
        lists.add(3, FeatureStatus::Activated);
        lists.add(4, FeatureStatus::CleanedUp);
        lists.add(5, FeatureStatus::Reverted);

        assert_eq!(lists.hardcoded, [3, 4]);
        assert_eq!(lists.supported, [2]);
    }

    #[test]
    fn test_vm_failure_depletion_is_hardcoded() {
        let id = feature_u64(&agave_feature_set::deplete_cu_meter_on_vm_failure::ID);
        assert!(FEATURE_LISTS.hardcoded.contains(&id));
        assert!(!FEATURE_LISTS.supported.contains(&id));
    }

    #[test]
    fn test_retired_zk_token_program_is_excluded() {
        let id = feature_u64(&agave_feature_set::zk_token_sdk_enabled::ID);
        assert!(!FEATURE_LISTS.hardcoded.contains(&id));
        assert!(!FEATURE_LISTS.supported.contains(&id));
    }

    #[test]
    fn test_exported_feature_lists() {
        let exported = sol_compat_get_features_v1();
        assert_eq!(exported, sol_compat_get_features_v1());

        let features = LazyLock::force(&FFI_FEATURES);
        assert!(std::ptr::eq(exported, features));
        assert_eq!(features.struct_size, size_of::<SolCompatFeatures>() as u64);

        let FeatureLists {
            hardcoded,
            supported,
        } = &*FEATURE_LISTS;
        assert_eq!(features.hardcoded_features, hardcoded.as_ptr());
        assert_eq!(features.hardcoded_features_len, hardcoded.len() as u64);
        assert_eq!(features.supported_features, supported.as_ptr());
        assert_eq!(features.supported_features_len, supported.len() as u64);
    }
}
