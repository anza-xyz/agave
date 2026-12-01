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
            return Some(cached.account.clone());
        }

        // Add the slot to ancestors so unrooted slots will be selected
        let mut ancestors = Ancestors::default();
        ancestors.insert(slot);

        self.accounts_index
            .get_with_and_then(pubkey, &ancestors, false, |slot_list_item| {
                // If a slot was found, ensure it was the requested slot
                assert_eq!(slot_list_item.slot(), slot);
                let mut accessor = self.storage.get_account_accessor(slot_list_item);
                accessor.get_account_shared_data_if(NO_LOAD_FILTER).unwrap()
            })
    }
}

#[test]
fn test_lt_hash_input_len_matches_written_input() {
    let pubkey = Pubkey::new_unique();
    for data_len in [0, 1, 1000] {
        let account = AccountSharedData::new_with_data(1, vec![0; data_len], &pubkey);
        let sink = blake3::Hasher::new();
        let hasher = AccountsDb::write_account_hash_input(&account, &pubkey, sink);
        let input_len = AccountsDb::lt_hash_input_len(&account);
        assert_eq!(input_len, hasher.count() as usize);
    }
}
