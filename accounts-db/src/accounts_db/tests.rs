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
fn test_clean_accounts_without_background_threads() {
    let config = AccountsDbConfig {
        num_background_threads: Some(0),
        read_cache_limit_bytes: Some((0, 0)),
        ..ACCOUNTS_DB_CONFIG_FOR_TESTING
    };
    let db = AccountsDb::new_for_tests_with_config(Vec::new(), config);
    assert!(!db.read_only_accounts_cache.has_evictor());
    assert_eq!(db.accounts_index.num_background_threads(), 0);
    assert!(db.thread_pool_background.is_none());

    // Leave two rooted versions so cleaning must scan and reclaim the older one.
    let key = Pubkey::new_unique();
    for slot in [1, 2] {
        let account = AccountSharedData::empty(slot, &Pubkey::default());
        db.store_for_tests((slot, &[(&key, &account)][..]));
        db.add_root_for_tests(slot);
    }
    db.flush_rooted_accounts_cache_without_clean();
    assert_eq!(db.accounts_index.slot_list_len(&key), 2);

    db.clean_accounts_for_tests();
    assert!(db.get_storage_for_slot(1).is_none());
    assert_eq!(db.accounts_index.slot_list_len(&key), 1);
    db.assert_load_account(2, key, 2);
    assert_eq!(db.read_only_accounts_cache.cache_len(), 0);
}

#[test]
fn test_background_pool_size() {
    for num_background_threads in [None, Some(1)] {
        let config = AccountsDbConfig {
            num_background_threads,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let db = AccountsDb::new_for_tests_with_config(Vec::new(), config);
        let pool = db.thread_pool_background.as_ref().unwrap();
        assert_eq!(
            pool.current_num_threads(),
            num_background_threads.unwrap_or_else(quarter_thread_count)
        );
    }
}

#[test]
fn test_disabled_read_cache_on_flush_and_load() {
    let db = AccountsDb::new_for_tests_with_config(
        Vec::new(),
        AccountsDbConfig {
            read_cache_limit_bytes: Some((0, 0)),
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        },
    );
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
