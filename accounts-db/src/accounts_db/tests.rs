//! Accounts-db test suite.
#![cfg(test)]
#![allow(clippy::duplicate_mod)]

use super::*;

mod append_vec;
mod split_file;

pub use {
    append_vec::DEFAULT_ACCOUNTS_DB_CONFIG as ACCOUNTS_DB_CONFIG_APPEND_VEC,
    split_file::DEFAULT_ACCOUNTS_DB_CONFIG as ACCOUNTS_DB_CONFIG_SPLIT_FILE,
};

const NO_LOAD_FILTER: Option<fn(u64, &Pubkey, usize) -> bool> = None;

#[test]
fn test_disabled_read_cache_on_flush_and_load() {
    let db = AccountsDb::new_for_tests_with_config(
        Vec::new(),
        AccountsDbConfig {
            read_cache_limit_bytes: Some((0, 0)),
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        },
    );
    assert!(!db.read_only_accounts_cache.has_evictor());
    let key = Pubkey::new_unique();
    let account = AccountSharedData::new_with_data(
        1,
        vec![0; MIN_DATA_LEN_TO_READ_CACHE_ON_FLUSH],
        &Pubkey::default(),
    );
    db.store_for_tests((1, &[(&key, &account)][..]));
    db.add_root_and_flush_write_cache(1);
    assert_eq!(db.read_only_accounts_cache.cache_len(), 0);
    assert_eq!(
        db.do_load_for_tests(&Ancestors::default(), &key),
        Some((account, 1))
    );
    assert_eq!(db.read_only_accounts_cache.cache_len(), 0);
}

impl AccountsDb {
    fn get_storage_for_slot(&self, slot: Slot) -> Option<Arc<AccountStorageEntry>> {
        self.storage.get_slot_storage_entry(slot)
    }

    fn get_and_assert_single_storage(&self, slot: Slot) -> Arc<AccountStorageEntry> {
        self.storage.get_slot_storage_entry(slot).unwrap()
    }

    fn get_account_at_slot(&self, pubkey: &Pubkey, slot: Slot) -> Option<AccountSharedData> {
        // Check the cache for the pubkey first; store_for_tests stores `slot` under `BankId::new(slot)`
        if let Some((cached, _slot)) = self.accounts_cache.load(BankId::new(slot), pubkey) {
            return Some(AccountSharedData::clone(&cached));
        }

        // Add the slot to ancestors so unrooted slots will be selected
        let mut ancestors = Ancestors::default();
        ancestors.insert(slot);

        self.accounts_index
            .get_with_and_then(pubkey, &ancestors, false, |slot_list_item| {
                // If a slot was found, ensure it was the requested slot
                assert_eq!(slot_list_item.slot(), slot);
                let mut accessor = self.storage.get_account_accessor(slot_list_item);
                accessor.get_account_shared_data_if(|_, _, _| true).unwrap()
            })
    }
}
