//! Protocol limits checked while constructing a runtime transaction.
//! Format validity is established separately by SDK / transaction-view sanitization.

use {
    agave_feature_set::FeatureSet,
    agave_transaction_view::transaction_config_view::TransactionConfigView,
    ahash::AHashSet,
    solana_compute_budget::compute_budget_limits::{MAX_HEAP_FRAME_BYTES, MIN_HEAP_FRAME_BYTES},
    solana_message::{AccountKeys, v1},
    solana_pubkey::Pubkey,
    solana_svm_transaction::{svm_message::SVMMessage, svm_transaction::SVMStaticTransaction},
    solana_transaction::versioned::TransactionVersion,
    solana_transaction_context::{MAX_ACCOUNTS_PER_INSTRUCTION, MAX_INSTRUCTION_TRACE_LENGTH},
    solana_transaction_error::{TransactionError, TransactionResult},
    std::cell::RefCell,
};

/// Default maximum number of accounts a transaction may reference.
/// The runtime configuration may override this limit.
pub const DEFAULT_TX_ACCOUNT_LOCKS: usize = 64;

/// Maximum serialized transaction size for legacy and v0 transactions, in bytes.
const MAX_LEGACY_AND_V0_TRANSACTION_SIZE: usize = 1232;
/// Maximum serialized transaction size for v1 transactions, in bytes.
pub const MAX_V1_TRANSACTION_SIZE: usize = 4096;
const MAX_V1_SIGNATURES: usize = 12;
const MAX_V1_ACCOUNTS: usize = 128;

/// Account count limits selected by transaction format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionAccountLockLimits {
    pub legacy: usize,
    pub v0: usize,
    pub v1: usize,
}

pub enum AccountLockLimitSource<'a> {
    Features(&'a FeatureSet),
    Override(usize),
}

impl TransactionAccountLockLimits {
    pub fn new(source: AccountLockLimitSource) -> Self {
        match source {
            AccountLockLimitSource::Features(feature_set) => {
                let features = feature_set.snapshot();
                let v1 = match (
                    features.increase_tx_v1_account_lock_limit_96,
                    features.increase_tx_v1_account_lock_limit_128,
                ) {
                    (true, true) => 128,
                    (true, false) => 96,
                    (false, _) => DEFAULT_TX_ACCOUNT_LOCKS,
                };
                Self {
                    legacy: DEFAULT_TX_ACCOUNT_LOCKS,
                    v0: DEFAULT_TX_ACCOUNT_LOCKS,
                    v1,
                }
            }
            AccountLockLimitSource::Override(limit) => Self {
                legacy: limit,
                v0: limit,
                v1: limit,
            },
        }
    }

    pub fn for_version(self, version: TransactionVersion) -> TransactionResult<usize> {
        match version {
            TransactionVersion::Legacy(_) => Ok(self.legacy),
            TransactionVersion::Number(0) => Ok(self.v0),
            TransactionVersion::Number(1) => Ok(self.v1),
            _ => Err(TransactionError::UnsupportedVersion),
        }
    }
}

/// Rejects transactions that reference more than `limit` accounts.
pub fn validate_account_count(account_keys: AccountKeys, limit: usize) -> TransactionResult<()> {
    if account_keys.len() > limit {
        Err(TransactionError::TooManyAccountLocks)
    } else {
        Ok(())
    }
}

pub fn validate_unique_account_keys(account_keys: AccountKeys) -> TransactionResult<()> {
    if has_duplicates(&account_keys) {
        Err(TransactionError::AccountLoadedTwice)
    } else {
        Ok(())
    }
}

pub(crate) fn validate_account_keys(
    transaction: &impl SVMMessage,
    limits: TransactionAccountLockLimits,
) -> TransactionResult<()> {
    let limit = limits.for_version(transaction.version())?;
    validate_account_count(transaction.account_keys(), limit)?;
    validate_unique_account_keys(transaction.account_keys())
}

fn has_duplicates(account_keys: &AccountKeys) -> bool {
    // comparing every pair is faster than hashing for small sets
    const QUADRATIC_MAX_LEN: usize = 32;
    let len = account_keys.len();
    if len < QUADRATIC_MAX_LEN {
        account_keys
            .iter()
            .enumerate()
            .any(|(idx, key)| (idx + 1..len).any(|jdx| key == &account_keys[jdx]))
    } else {
        SEEN_KEYS.with_borrow_mut(|seen| {
            seen.clear();
            seen.reserve(len);
            account_keys.iter().any(|key| !seen.insert(*key))
        })
    }
}

thread_local! {
    // reused across calls to skip allocating a set per transaction
    static SEEN_KEYS: RefCell<AHashSet<Pubkey>> = RefCell::default();
}

pub(crate) fn validate_transaction_limits(
    transaction: &impl SVMStaticTransaction,
    serialized_size: u64,
) -> TransactionResult<()> {
    validate_transaction_size(transaction.version(), serialized_size)?;
    validate_transaction_count_limits(transaction)
}

fn validate_transaction_size(
    version: TransactionVersion,
    serialized_size: u64,
) -> TransactionResult<()> {
    let max_transaction_size = match version {
        TransactionVersion::Legacy(_) | TransactionVersion::Number(0) => {
            MAX_LEGACY_AND_V0_TRANSACTION_SIZE
        }
        TransactionVersion::Number(1) => MAX_V1_TRANSACTION_SIZE,
        TransactionVersion::Number(_) => return Err(TransactionError::SanitizeFailure),
    };
    if serialized_size > max_transaction_size as u64 {
        return Err(TransactionError::SanitizeFailure);
    }
    Ok(())
}

fn validate_transaction_count_limits(
    transaction: &impl SVMStaticTransaction,
) -> TransactionResult<()> {
    let (max_signatures, max_accounts) = match transaction.version() {
        TransactionVersion::Legacy(_) | TransactionVersion::Number(0) => (None, None),
        TransactionVersion::Number(1) => (Some(MAX_V1_SIGNATURES), Some(MAX_V1_ACCOUNTS)),
        TransactionVersion::Number(_) => return Err(TransactionError::SanitizeFailure),
    };
    if max_signatures.is_some_and(|max| transaction.signatures().len() > max)
        || max_accounts.is_some_and(|max| transaction.static_account_keys().len() > max)
        || transaction.num_instructions() > MAX_INSTRUCTION_TRACE_LENGTH
    {
        return Err(TransactionError::SanitizeFailure);
    }

    for instruction in transaction.instructions_iter() {
        if instruction.accounts.len() > MAX_ACCOUNTS_PER_INSTRUCTION {
            return Err(TransactionError::SanitizeFailure);
        }
    }
    Ok(())
}

// SVMStaticTransaction does not expose V1 configuration, so constructors check
// configuration separately using their representation's config accessor.
pub(crate) fn validate_transaction_config(config: &v1::TransactionConfig) -> TransactionResult<()> {
    validate_heap_size(config.heap_size)
}

pub(crate) fn validate_transaction_config_view(
    config: &TransactionConfigView<'_>,
) -> TransactionResult<()> {
    validate_heap_size(config.requested_heap_size())
}

fn validate_heap_size(requested_heap_size: Option<u32>) -> TransactionResult<()> {
    if let Some(heap_size) = requested_heap_size
        && (!(MIN_HEAP_FRAME_BYTES..=MAX_HEAP_FRAME_BYTES).contains(&heap_size)
            || !heap_size.is_multiple_of(1024))
    {
        return Err(TransactionError::SanitizeFailure);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::runtime_transaction::RuntimeTransaction,
        agave_transaction_view::{
            resolved_transaction_view::ResolvedTransactionView,
            transaction_version::TransactionVersion, transaction_view::SanitizedTransactionView,
        },
        solana_hash::Hash,
        solana_message::{
            Message, MessageHeader, SimpleAddressLoader, VersionedMessage,
            compiled_instruction::CompiledInstruction,
            v0::{self, LoadedAddresses, MessageAddressTableLookup},
        },
        solana_pubkey::Pubkey,
        solana_signature::Signature,
        solana_transaction::{
            sanitized::{MessageHash, SanitizedTransaction},
            versioned::{
                TransactionVersion as SdkTransactionVersion, VersionedTransaction,
                sanitized::SanitizedVersionedTransaction,
            },
        },
        std::collections::HashSet,
        test_case::test_case,
    };

    fn transaction(
        version: TransactionVersion,
        instructions: Vec<CompiledInstruction>,
    ) -> VersionedTransaction {
        let header = MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 1,
        };
        let account_keys = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let message = match version {
            TransactionVersion::Legacy => VersionedMessage::Legacy(Message {
                header,
                account_keys,
                recent_blockhash: Hash::default(),
                instructions,
            }),
            TransactionVersion::V0 => VersionedMessage::V0(v0::Message {
                header,
                account_keys,
                recent_blockhash: Hash::default(),
                instructions,
                address_table_lookups: vec![],
            }),
            TransactionVersion::V1 => VersionedMessage::V1(v1::Message {
                header,
                account_keys,
                lifetime_specifier: Hash::default(),
                instructions,
                config: v1::TransactionConfig::default(),
            }),
        };
        VersionedTransaction {
            signatures: vec![Signature::default()],
            message,
        }
    }

    fn instruction(num_accounts: usize, data_len: usize) -> CompiledInstruction {
        CompiledInstruction {
            program_id_index: 1,
            accounts: vec![0; num_accounts],
            data: vec![0; data_len],
        }
    }

    fn assert_sdk_constructor(transaction: VersionedTransaction, valid: bool) {
        let result = RuntimeTransaction::<SanitizedVersionedTransaction>::try_from(
            transaction,
            MessageHash::Compute,
        );
        assert_eq!(
            result.err(),
            (!valid).then_some(TransactionError::SanitizeFailure)
        );
    }

    #[test]
    fn test_duplicate_static_accounts_rejected_by_resolved_constructors() {
        for version in [
            TransactionVersion::Legacy,
            TransactionVersion::V0,
            TransactionVersion::V1,
        ] {
            let mut tx = transaction(version, vec![]);
            match &mut tx.message {
                VersionedMessage::Legacy(message) => {
                    message.account_keys[1] = message.account_keys[0]
                }
                VersionedMessage::V0(message) => message.account_keys[1] = message.account_keys[0],
                VersionedMessage::V1(message) => message.account_keys[1] = message.account_keys[0],
            }

            let bytes = wincode::serialize(&tx).unwrap();
            if !matches!(version, TransactionVersion::V1) {
                // The currently pinned SDK still rejects duplicate V1 keys during sanitization.
                let static_tx = RuntimeTransaction::<SanitizedVersionedTransaction>::try_from(
                    tx,
                    MessageHash::Compute,
                )
                .unwrap();
                let address_loader = if matches!(version, TransactionVersion::V0) {
                    SimpleAddressLoader::Enabled(LoadedAddresses::default())
                } else {
                    SimpleAddressLoader::Disabled
                };
                assert_eq!(
                    RuntimeTransaction::<SanitizedTransaction>::try_from(
                        static_tx,
                        address_loader,
                        &HashSet::new(),
                        TransactionAccountLockLimits::new(AccountLockLimitSource::Features(
                            &FeatureSet::all_enabled()
                        )),
                    )
                    .err(),
                    Some(TransactionError::AccountLoadedTwice),
                );
            }

            let view = SanitizedTransactionView::try_new_sanitized(&bytes[..]).unwrap();
            let static_tx = RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(
                view,
                MessageHash::Compute,
            )
            .unwrap();
            let loaded_addresses =
                matches!(version, TransactionVersion::V0).then(LoadedAddresses::default);
            assert_eq!(
                RuntimeTransaction::<ResolvedTransactionView<_>>::try_new(
                    static_tx,
                    loaded_addresses,
                    &HashSet::new(),
                    TransactionAccountLockLimits::new(AccountLockLimitSource::Features(
                        &FeatureSet::all_enabled()
                    )),
                )
                .err(),
                Some(TransactionError::AccountLoadedTwice),
            );
        }
    }

    #[test]
    fn test_duplicate_loaded_account_rejected_by_resolved_constructors() {
        let mut tx = transaction(TransactionVersion::V0, vec![]);
        let VersionedMessage::V0(message) = &mut tx.message else {
            unreachable!();
        };
        let duplicate_key = message.account_keys[0];
        message.address_table_lookups = vec![MessageAddressTableLookup {
            account_key: Pubkey::new_unique(),
            writable_indexes: vec![],
            readonly_indexes: vec![0],
        }];
        let loaded_addresses = LoadedAddresses {
            writable: vec![],
            readonly: vec![duplicate_key],
        };
        let bytes = wincode::serialize(&tx).unwrap();
        let sdk_tx =
            RuntimeTransaction::<SanitizedVersionedTransaction>::try_from(tx, MessageHash::Compute)
                .unwrap();
        assert_eq!(
            RuntimeTransaction::<SanitizedTransaction>::try_from(
                sdk_tx,
                SimpleAddressLoader::Enabled(loaded_addresses.clone()),
                &HashSet::new(),
                TransactionAccountLockLimits::new(AccountLockLimitSource::Features(
                    &FeatureSet::all_enabled()
                )),
            )
            .err(),
            Some(TransactionError::AccountLoadedTwice),
        );

        let view = SanitizedTransactionView::try_new_sanitized(&bytes[..]).unwrap();
        let static_tx =
            RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(view, MessageHash::Compute)
                .unwrap();
        assert_eq!(
            RuntimeTransaction::<ResolvedTransactionView<_>>::try_new(
                static_tx,
                Some(loaded_addresses),
                &HashSet::new(),
                TransactionAccountLockLimits::new(AccountLockLimitSource::Features(
                    &FeatureSet::all_enabled()
                )),
            )
            .err(),
            Some(TransactionError::AccountLoadedTwice),
        );
    }

    #[test]
    fn test_instruction_limit_boundaries() {
        for version in [
            TransactionVersion::Legacy,
            TransactionVersion::V0,
            TransactionVersion::V1,
        ] {
            for (instructions, accounts, valid) in [
                (64, 0, true),
                (65, 0, false),
                (1, 255, true),
                (1, 256, false),
            ] {
                let tx = transaction(version, vec![instruction(accounts, 0); instructions]);
                // V1 cannot encode more than 255 accounts per instruction.
                match version {
                    TransactionVersion::V1 if accounts > 255 => {}
                    TransactionVersion::Legacy
                    | TransactionVersion::V0
                    | TransactionVersion::V1 => {
                        assert_view_constructors(&wincode::serialize(&tx).unwrap(), valid);
                    }
                }
                assert_sdk_constructor(tx, valid);
            }
        }
    }

    fn v1_transaction(signatures: u8, accounts: usize) -> VersionedTransaction {
        let mut tx = transaction(TransactionVersion::V1, vec![]);
        let VersionedMessage::V1(message) = &mut tx.message else {
            unreachable!();
        };
        message.header.num_required_signatures = signatures;
        message.account_keys = (0..accounts).map(|_| Pubkey::new_unique()).collect();
        tx.signatures = vec![Signature::default(); usize::from(signatures)];
        tx
    }

    #[test_case(12, 64, true; "max_signatures")]
    #[test_case(13, 64, false; "too_many_signatures")]
    #[test_case(12, 65, true; "above_legacy_account_limit")]
    #[test_case(12, 97, true; "above_simd_0596_account_limit")]
    #[test_case(1, 128, true; "max_accounts")]
    #[test_case(1, 129, false; "too_many_accounts")]
    fn test_validate_transaction_count_limits(signatures: u8, accounts: usize, valid: bool) {
        let tx =
            SanitizedVersionedTransaction::try_from(v1_transaction(signatures, accounts)).unwrap();
        assert_eq!(validate_transaction_count_limits(&tx).is_ok(), valid);
    }

    #[test_case(1, 10, MAX_V1_TRANSACTION_SIZE as u64, true; "within_limits")]
    #[test_case(1, 10, MAX_V1_TRANSACTION_SIZE as u64 + 1, false; "too_large")]
    #[test_case(13, 64, 0, false; "too_many_signatures")]
    #[test_case(1, 129, 0, false; "too_many_accounts")]
    fn test_validate_transaction_limits(
        signatures: u8,
        accounts: usize,
        serialized_size: u64,
        valid: bool,
    ) {
        let tx =
            SanitizedVersionedTransaction::try_from(v1_transaction(signatures, accounts)).unwrap();
        assert_eq!(
            validate_transaction_limits(&tx, serialized_size).is_ok(),
            valid
        );
    }

    #[test_case(12, 97, true; "within_limits")]
    #[test_case(13, 64, false; "too_many_signatures")]
    fn test_constructors_enforce_count_limits(signatures: u8, accounts: usize, valid: bool) {
        let tx = v1_transaction(signatures, accounts);
        assert_view_constructors(&wincode::serialize(&tx).unwrap(), valid);
        assert_sdk_constructor(tx, valid);
    }

    #[test]
    fn test_transaction_config_heap_boundaries() {
        for (heap_size, valid) in [
            (None, true),
            (Some(MIN_HEAP_FRAME_BYTES), true),
            (Some(MAX_HEAP_FRAME_BYTES), true),
            (Some(0), false),
            (Some(MIN_HEAP_FRAME_BYTES - 1024), false),
            (Some(MAX_HEAP_FRAME_BYTES + 1024), false),
            (Some(MIN_HEAP_FRAME_BYTES + 1), false),
        ] {
            let config = v1::TransactionConfig {
                heap_size,
                priority_fee: Some(u64::MAX),
                compute_unit_limit: Some(u32::MAX),
                loaded_accounts_data_size_limit: Some(u32::MAX),
            };
            assert_eq!(
                validate_transaction_config(&config).err(),
                (!valid).then_some(TransactionError::SanitizeFailure),
            );
        }
    }

    #[test]
    fn test_sdk_transaction_size_limits() {
        for version in [
            TransactionVersion::Legacy,
            TransactionVersion::V0,
            TransactionVersion::V1,
        ] {
            let max_size = if matches!(version, TransactionVersion::V1) {
                MAX_V1_TRANSACTION_SIZE
            } else {
                MAX_LEGACY_AND_V0_TRANSACTION_SIZE
            };
            // Start with a two-byte short-u16 data length so padding does not
            // change the legacy/v0 length-prefix size.
            let tx = transaction(version, vec![instruction(0, 128)]);
            let padding = max_size - wincode::serialize(&tx).unwrap().len();
            for excess in [0, 1] {
                let tx = transaction(version, vec![instruction(0, 128 + padding + excess)]);
                let bytes = wincode::serialize(&tx).unwrap();
                assert_eq!(bytes.len(), max_size + excess);
                assert_sdk_constructor(tx, excess == 0);
                if excess == 0 {
                    assert_view_constructors(&bytes, true);
                }
            }
        }
    }

    fn assert_view_constructors(bytes: &[u8], valid: bool) {
        let view = SanitizedTransactionView::try_new_sanitized(bytes).unwrap();
        let borrowed = RuntimeTransaction::<&SanitizedTransactionView<_>>::try_new(
            &view,
            MessageHash::Compute,
        );
        assert_eq!(
            borrowed.err(),
            (!valid).then_some(TransactionError::SanitizeFailure)
        );
        let owned =
            RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(view, MessageHash::Compute);
        assert_eq!(
            owned.err(),
            (!valid).then_some(TransactionError::SanitizeFailure)
        );
    }

    #[test]
    fn test_view_constructors_reject_invalid_heap() {
        for heap in [MIN_HEAP_FRAME_BYTES - 1024, MAX_HEAP_FRAME_BYTES + 1024] {
            let mut tx = transaction(TransactionVersion::V1, vec![]);
            let VersionedMessage::V1(message) = &mut tx.message else {
                unreachable!()
            };
            message.config.heap_size = Some(heap);
            assert_view_constructors(&wincode::serialize(&tx).unwrap(), false);
        }
    }

    fn split_has_duplicates(keys: &[Pubkey]) -> bool {
        let (static_keys, loaded) = keys.split_at(keys.len() / 2);
        let (writable, readonly) = loaded.split_at(loaded.len() / 2);
        let loaded = LoadedAddresses {
            writable: writable.to_vec(),
            readonly: readonly.to_vec(),
        };
        has_duplicates(&AccountKeys::new(static_keys, Some(&loaded)))
    }

    #[test]
    fn test_has_duplicates() {
        for len in [2, 31, 32, 64, 256] {
            let keys: Vec<_> = (0..len).map(|_| Pubkey::new_unique()).collect();
            assert!(!split_has_duplicates(&keys), "len {len}");

            for (src, dst) in [(0, len - 1), (len - 1, 0), (len / 2, len / 2 - 1)] {
                let mut keys = keys.clone();
                keys[dst] = keys[src];
                assert!(split_has_duplicates(&keys), "len {len} {src}->{dst}");
            }
            // entries left by an early return on a duplicate must not affect the next call
            assert!(!split_has_duplicates(&keys), "len {len} after duplicates");
        }
    }

    #[test_case(false, false, 64; "defaults")]
    #[test_case(true, false, 96; "v1_96")]
    #[test_case(true, true, 128; "v1_128")]
    #[test_case(false, true, 64; "v1_128_requires_96")]
    fn test_transaction_account_lock_limits_from_features(
        feature_96_active: bool,
        feature_128_active: bool,
        expected_v1_limit: usize,
    ) {
        let mut feature_set = FeatureSet::all_enabled();
        for (feature_id, active) in [
            (
                agave_feature_set::increase_tx_v1_account_lock_limit_96::id(),
                feature_96_active,
            ),
            (
                agave_feature_set::increase_tx_v1_account_lock_limit_128::id(),
                feature_128_active,
            ),
        ] {
            if !active {
                feature_set.deactivate(&feature_id);
            }
        }
        assert_eq!(
            TransactionAccountLockLimits::new(AccountLockLimitSource::Features(&feature_set)),
            TransactionAccountLockLimits {
                legacy: DEFAULT_TX_ACCOUNT_LOCKS,
                v0: DEFAULT_TX_ACCOUNT_LOCKS,
                v1: expected_v1_limit,
            }
        );
    }

    #[test]
    fn test_transaction_account_lock_limits_override() {
        let limit = 32;
        assert_eq!(
            TransactionAccountLockLimits::new(AccountLockLimitSource::Override(limit)),
            TransactionAccountLockLimits {
                legacy: limit,
                v0: limit,
                v1: limit,
            }
        );
    }

    #[test]
    fn test_transaction_account_lock_limits_for_version() {
        let limits = TransactionAccountLockLimits {
            legacy: 64,
            v0: 32,
            v1: 96,
        };
        assert_eq!(limits.for_version(SdkTransactionVersion::LEGACY), Ok(64));
        assert_eq!(limits.for_version(SdkTransactionVersion::Number(0)), Ok(32));
        assert_eq!(limits.for_version(SdkTransactionVersion::Number(1)), Ok(96));
        assert_eq!(
            limits.for_version(SdkTransactionVersion::Number(2)),
            Err(TransactionError::UnsupportedVersion)
        );
    }

    #[test_case(2, Ok(()); "at_limit")]
    #[test_case(1, Err(TransactionError::TooManyAccountLocks); "above_limit")]
    fn test_validate_account_count(limit: usize, expected: TransactionResult<()>) {
        let static_keys = [Pubkey::new_unique(), Pubkey::new_unique()];
        assert_eq!(
            validate_account_count(AccountKeys::new(&static_keys, None), limit),
            expected
        );
    }

    #[test_case(TransactionVersion::Legacy; "legacy")]
    #[test_case(TransactionVersion::V0; "v0")]
    #[test_case(TransactionVersion::V1; "v1")]
    fn test_resolved_constructors_enforce_account_lock_limits(version: TransactionVersion) {
        // The test transaction references two accounts.
        let limit = 1;
        let limits = TransactionAccountLockLimits {
            legacy: limit,
            v0: limit,
            v1: limit,
        };
        let tx = transaction(version, vec![]);
        let bytes = wincode::serialize(&tx).unwrap();

        let static_tx =
            RuntimeTransaction::<SanitizedVersionedTransaction>::try_from(tx, MessageHash::Compute)
                .unwrap();
        let address_loader = if matches!(version, TransactionVersion::V0) {
            SimpleAddressLoader::Enabled(LoadedAddresses::default())
        } else {
            SimpleAddressLoader::Disabled
        };
        assert_eq!(
            RuntimeTransaction::<SanitizedTransaction>::try_from(
                static_tx,
                address_loader,
                &HashSet::new(),
                limits,
            )
            .err(),
            Some(TransactionError::TooManyAccountLocks),
        );

        let view = SanitizedTransactionView::try_new_sanitized(&bytes[..]).unwrap();
        let static_tx =
            RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(view, MessageHash::Compute)
                .unwrap();
        let loaded_addresses =
            matches!(version, TransactionVersion::V0).then(LoadedAddresses::default);
        assert_eq!(
            RuntimeTransaction::<ResolvedTransactionView<_>>::try_new(
                static_tx,
                loaded_addresses,
                &HashSet::new(),
                limits,
            )
            .err(),
            Some(TransactionError::TooManyAccountLocks),
        );
    }
}
