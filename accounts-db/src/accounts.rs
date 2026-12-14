use {
    crate::{
        account_storage::stored_account_info::StoredAccountInfo,
        accounts_cache::SlotCache,
        accounts_db::{
            AccountLoadResult, AccountsDb, LoadedAccount, PopulateReadCache,
            ScanAccountStorageData, ScanStorageResult,
        },
        accounts_scan::ScanResult,
        ancestors::Ancestors,
        bank_id::BankId,
        is_loadable::IsLoadable as _,
        storable_accounts::StorableAccounts,
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_address_lookup_table_interface::{
        self as address_lookup_table, error::AddressLookupError, state::AddressLookupTable,
    },
    solana_clock::Slot,
    solana_message::v0::LoadedAddresses,
    solana_pubkey::Pubkey,
    solana_slot_hashes::SlotHashes,
    solana_svm_transaction::message_address_table_lookup::SVMMessageAddressTableLookup,
    solana_transaction::sanitized::SanitizedTransaction,
    solana_transaction_context::transaction_accounts::KeyedAccountSharedData,
    std::{
        collections::HashMap,
        sync::{Arc, atomic::Ordering},
    },
};

/// A slot's account delta, retained independently of cache flushing and cleaning.
pub struct SlotAccounts(SlotAccountsStorage);

enum SlotAccountsStorage {
    Cached(Arc<SlotCache>),
    Copied(Vec<KeyedAccountSharedData>),
}

impl SlotAccounts {
    pub fn load_by_program(&self, program: &Pubkey) -> Vec<KeyedAccountSharedData> {
        match &self.0 {
            SlotAccountsStorage::Cached(cache) => cache
                .iter()
                .filter_map(|entry| {
                    (entry.account.owner() == program)
                        .then(|| (*entry.key(), entry.account.clone()))
                })
                .collect(),
            SlotAccountsStorage::Copied(accounts) => accounts
                .iter()
                .filter(|(_, account)| account.owner() == program)
                .cloned()
                .collect(),
        }
    }

    /// Estimate retained bytes, including per-account bookkeeping.
    pub fn size(&self) -> usize {
        match &self.0 {
            SlotAccountsStorage::Cached(cache) => cache.footprint() as usize,
            SlotAccountsStorage::Copied(accounts) => accounts
                .iter()
                .map(|(_, account)| {
                    account.data().len() + std::mem::size_of::<KeyedAccountSharedData>()
                })
                .sum(),
        }
    }
}

/// Accounts loading and storing on top of [`AccountsDb`].
#[derive(Debug)]
pub struct Accounts {
    /// Single global AccountsDb
    pub accounts_db: Arc<AccountsDb>,
}

pub enum AccountAddressFilter {
    Exclude, // exclude all addresses matching the filter
    Include, // only include addresses matching the filter
}

impl Accounts {
    /// Capture before rooting can make this slot's older account versions
    /// eligible for cleaning. Frozen cache entries are shared without a scan.
    pub fn snapshot_slot(&self, slot: Slot, bank_id: BankId) -> SlotAccounts {
        SlotAccounts(
            if let Some(cache) = self.accounts_db.accounts_cache.bank_cache(bank_id)
                && cache.is_frozen()
            {
                SlotAccountsStorage::Cached(cache)
            } else {
                SlotAccountsStorage::Copied(self.load_by_program_slot(slot, bank_id, None))
            },
        )
    }

    pub fn new(accounts_db: Arc<AccountsDb>) -> Self {
        Self { accounts_db }
    }

    /// Return loaded addresses and the deactivation slot.
    /// If the table hasn't been deactivated, the deactivation slot is `u64::MAX`.
    pub fn load_lookup_table_addresses(
        &self,
        ancestors: &Ancestors,
        address_table_lookup: SVMMessageAddressTableLookup,
        slot_hashes: &SlotHashes,
    ) -> std::result::Result<(LoadedAddresses, Slot), AddressLookupError> {
        let mut loaded_addresses = LoadedAddresses::default();
        self.load_lookup_table_addresses_into(
            ancestors,
            address_table_lookup,
            slot_hashes,
            &mut loaded_addresses,
        )
        .map(|deactivation_slot| (loaded_addresses, deactivation_slot))
    }

    /// Fill `loaded_addresses` and return the deactivation slot.
    /// If no tables are de-activating, the deactivation slot is `u64::MAX`.
    pub fn load_lookup_table_addresses_into(
        &self,
        ancestors: &Ancestors,
        address_table_lookup: SVMMessageAddressTableLookup,
        slot_hashes: &SlotHashes,
        loaded_addresses: &mut LoadedAddresses,
    ) -> std::result::Result<Slot, AddressLookupError> {
        let table_account = self
            .load(ancestors, address_table_lookup.account_key)
            .map(|(account, _rent)| account)
            .ok_or(AddressLookupError::LookupTableAccountNotFound)?;

        if table_account.owner() == &address_lookup_table::program::id() {
            let current_slot = ancestors.max_slot();
            let lookup_table = AddressLookupTable::deserialize(table_account.data())
                .map_err(|_ix_err| AddressLookupError::InvalidAccountData)?;

            // Load iterators for addresses.
            let writable_addresses = lookup_table.lookup_iter(
                current_slot,
                address_table_lookup.writable_indexes,
                slot_hashes,
            )?;
            let readonly_addresses = lookup_table.lookup_iter(
                current_slot,
                address_table_lookup.readonly_indexes,
                slot_hashes,
            )?;

            // Reserve space in vectors to avoid reallocations.
            // If `loaded_addresses` is pre-allocated, this only does a simple
            // bounds check.
            loaded_addresses
                .writable
                .reserve(address_table_lookup.writable_indexes.len());
            loaded_addresses
                .readonly
                .reserve(address_table_lookup.readonly_indexes.len());

            // Append to the loaded addresses.
            // Check if **any** of the addresses are not available.
            for address in writable_addresses {
                loaded_addresses
                    .writable
                    .push(address.ok_or(AddressLookupError::InvalidLookupIndex)?);
            }
            for address in readonly_addresses {
                loaded_addresses
                    .readonly
                    .push(address.ok_or(AddressLookupError::InvalidLookupIndex)?);
            }

            Ok(lookup_table.meta.deactivation_slot)
        } else {
            Err(AddressLookupError::InvalidAccountOwner)
        }
    }

    pub fn load_with_filter(
        &self,
        ancestors: &Ancestors,
        pubkey: &Pubkey,
        load_filter: Option<impl FnOnce(u64, &Pubkey, usize) -> bool>,
    ) -> AccountLoadResult {
        self.accounts_db
            .load(ancestors, pubkey, PopulateReadCache::True, load_filter)
    }

    /// same as `load` except:
    /// if the account is not already in the read cache, it is NOT put in the read cache on successful load
    pub fn load_do_not_populate_read_cache(
        &self,
        ancestors: &Ancestors,
        pubkey: &Pubkey,
    ) -> Option<(AccountSharedData, Slot)> {
        self.accounts_db
            .load(
                ancestors,
                pubkey,
                PopulateReadCache::False,
                None::<fn(_, &_, _) -> _>,
            )
            .into_option()
    }

    pub fn load(
        &self,
        ancestors: &Ancestors,
        pubkey: &Pubkey,
    ) -> Option<(AccountSharedData, Slot)> {
        self.accounts_db
            .load(
                ancestors,
                pubkey,
                PopulateReadCache::True,
                None::<fn(_, &_, _) -> _>,
            )
            .into_option()
    }

    /// scans underlying accounts_db for this delta (slot) with a map function
    ///   from LoadedAccount to B
    /// returns only the latest/current version of B for this slot
    pub fn scan_slot<F, B>(&self, slot: Slot, bank_id: BankId, func: F) -> Vec<B>
    where
        F: Fn(&LoadedAccount) -> Option<B> + Send + Sync,
        B: Sync + Send + Default + std::cmp::Eq,
    {
        let scan_result = self.accounts_db.scan_account_storage(
            slot,
            bank_id,
            |loaded_account: &LoadedAccount| {
                // Cache only has one version per key, don't need to worry about versioning
                func(loaded_account)
            },
            |accum: &mut HashMap<Pubkey, B>, stored_account, data| {
                // SAFETY: We called scan_account_storage() with
                // ScanAccountStorageData::DataRefForStorage, so `data` must be Some.
                let data = data.unwrap();
                let loaded_account =
                    LoadedAccount::Stored(StoredAccountInfo::new_from(stored_account, data));
                let loaded_account_pubkey = *loaded_account.pubkey();
                if let Some(val) = func(&loaded_account) {
                    accum.insert(loaded_account_pubkey, val);
                }
            },
            ScanAccountStorageData::DataRefForStorage,
        );

        match scan_result {
            ScanStorageResult::Cached(cached_result) => cached_result,
            ScanStorageResult::Stored(stored_result) => stored_result.into_values().collect(),
        }
    }

    /// Returns all the accounts from `slot`
    ///
    /// If `program_id` is `Some`, filter the results to those whose owner matches `program_id`
    pub fn load_by_program_slot(
        &self,
        slot: Slot,
        bank_id: BankId,
        program_id: Option<&Pubkey>,
    ) -> Vec<KeyedAccountSharedData> {
        self.scan_slot(slot, bank_id, |stored_account| {
            program_id
                .map(|program_id| program_id == stored_account.owner())
                .unwrap_or(true)
                .then(|| (*stored_account.pubkey(), stored_account.take_account()))
        })
    }

    fn load_while_filtering<F: Fn(&AccountSharedData) -> bool>(
        collector: &mut Vec<KeyedAccountSharedData>,
        some_account_tuple: Option<(&Pubkey, AccountSharedData, Slot)>,
        filter: F,
    ) {
        if let Some(mapped_account_tuple) = some_account_tuple
            .filter(|(_, account, _)| account.is_loadable() && filter(account))
            .map(|(pubkey, account, _slot)| (*pubkey, account))
        {
            collector.push(mapped_account_tuple)
        }
    }

    pub fn load_by_program(
        &self,
        ancestors: &Ancestors,
        _bank_id: BankId,
        program_id: &Pubkey,
    ) -> ScanResult<Vec<KeyedAccountSharedData>> {
        let mut collector = Vec::new();
        self.accounts_db
            .scan_accounts(ancestors, |some_account_tuple| {
                Self::load_while_filtering(&mut collector, some_account_tuple, |account| {
                    account.owner() == program_id
                })
            });
        Ok(collector)
    }

    pub fn scan_all<F>(
        &self,
        ancestors: &Ancestors,
        _bank_id: BankId,
        scan_func: F,
    ) -> ScanResult<()>
    where
        F: FnMut(Option<(&Pubkey, AccountSharedData, Slot)>),
    {
        self.accounts_db.scan_accounts(ancestors, scan_func);
        Ok(())
    }

    /// Store `accounts` into the DB
    pub fn store_accounts<'a>(
        &self,
        accounts: impl StorableAccounts<'a>,
        bank_id: BankId,
        transactions: Option<&'a [&'a SanitizedTransaction]>,
        ancestors: &Ancestors,
    ) {
        let accounts_db = &self.accounts_db;
        if accounts_db.has_accounts_update_notifier() {
            let mut current_write_version = accounts_db
                .write_version
                .fetch_add(accounts.len() as u64, Ordering::AcqRel);
            let slot = accounts.target_slot();
            for index in 0..accounts.len() {
                let transaction = transactions
                    .map(|txs| *txs.get(index).expect("txs must be present if provided"));
                accounts.account_for_geyser(index, |pubkey, account_shared_data| {
                    accounts_db.notify_account_at_accounts_update(
                        slot,
                        bank_id,
                        account_shared_data,
                        &transaction,
                        pubkey,
                        current_write_version,
                    );
                });
                current_write_version = current_write_version.saturating_add(1);
            }
        }

        accounts_db.store_accounts_unfrozen(accounts, bank_id, ancestors);
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_account::{AccountSharedData, WritableAccount},
        solana_address_lookup_table_interface::state::LookupTableMeta,
        solana_message::v0::MessageAddressTableLookup,
        std::borrow::Cow,
    };

    #[test]
    fn test_load_lookup_table_addresses_account_not_found() {
        let ancestors = Ancestors::from(vec![0]);
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));

        let invalid_table_key = Pubkey::new_unique();
        let address_table_lookup = MessageAddressTableLookup {
            account_key: invalid_table_key,
            writable_indexes: vec![],
            readonly_indexes: vec![],
        };

        assert_eq!(
            accounts.load_lookup_table_addresses(
                &ancestors,
                SVMMessageAddressTableLookup::from(&address_table_lookup),
                &SlotHashes::default(),
            ),
            Err(AddressLookupError::LookupTableAccountNotFound),
        );
    }

    #[test]
    fn test_load_lookup_table_addresses_invalid_account_owner() {
        let ancestors = Ancestors::from(vec![0]);
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));

        let invalid_table_key = Pubkey::new_unique();
        let mut invalid_table_account = AccountSharedData::default();
        invalid_table_account.set_lamports(1);
        accounts.store_for_tests(0, &invalid_table_key, &invalid_table_account);
        accounts.add_root_and_flush_write_cache(0);

        let address_table_lookup = MessageAddressTableLookup {
            account_key: invalid_table_key,
            writable_indexes: vec![],
            readonly_indexes: vec![],
        };

        assert_eq!(
            accounts.load_lookup_table_addresses(
                &ancestors,
                SVMMessageAddressTableLookup::from(&address_table_lookup),
                &SlotHashes::default(),
            ),
            Err(AddressLookupError::InvalidAccountOwner),
        );
    }

    #[test]
    fn test_load_lookup_table_addresses_invalid_account_data() {
        let ancestors = Ancestors::from(vec![0]);
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));

        let invalid_table_key = Pubkey::new_unique();
        let invalid_table_account =
            AccountSharedData::empty(1, &address_lookup_table::program::id());
        accounts.store_for_tests(0, &invalid_table_key, &invalid_table_account);
        accounts.add_root_and_flush_write_cache(0);

        let address_table_lookup = MessageAddressTableLookup {
            account_key: invalid_table_key,
            writable_indexes: vec![],
            readonly_indexes: vec![],
        };

        assert_eq!(
            accounts.load_lookup_table_addresses(
                &ancestors,
                SVMMessageAddressTableLookup::from(&address_table_lookup),
                &SlotHashes::default(),
            ),
            Err(AddressLookupError::InvalidAccountData),
        );
    }

    #[test]
    fn test_load_lookup_table_addresses() {
        let ancestors = Ancestors::from(vec![1, 0]);
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));

        let table_key = Pubkey::new_unique();
        let table_addresses = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let table_account = {
            let table_state = AddressLookupTable {
                meta: LookupTableMeta::default(),
                addresses: Cow::Owned(table_addresses.clone()),
            };
            AccountSharedData::new_with_data(
                1,
                table_state.serialize_for_tests().unwrap(),
                &address_lookup_table::program::id(),
            )
        };
        accounts.store_for_tests(0, &table_key, &table_account);
        accounts.add_root_and_flush_write_cache(0);

        let address_table_lookup = MessageAddressTableLookup {
            account_key: table_key,
            writable_indexes: vec![0],
            readonly_indexes: vec![1],
        };

        assert_eq!(
            accounts.load_lookup_table_addresses(
                &ancestors,
                SVMMessageAddressTableLookup::from(&address_table_lookup),
                &SlotHashes::default(),
            ),
            Ok((
                LoadedAddresses {
                    writable: vec![table_addresses[0]],
                    readonly: vec![table_addresses[1]],
                },
                u64::MAX
            )),
        );
    }

    #[test]
    fn test_snapshot_slot_counts_only_retained_accounts() {
        let accounts = Accounts::new(Arc::new(AccountsDb::default_for_tests()));
        let cache = &accounts.accounts_db.accounts_cache;
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let bank_id = BankId::new(0);
        // Only the replacement is retained, including its cache overhead.
        for len in [4096, 32] {
            cache.store(
                0,
                bank_id,
                &key,
                AccountSharedData::new_with_data(1, vec![0; len], &owner),
            );
        }
        cache.bank_cache(bank_id).unwrap().mark_slot_frozen();
        let expected = cache.size() as usize;
        assert!(expected > 32 && expected < 4096);

        // The cache-wide footprint now includes a different slot.
        cache.store(1, BankId::new(1), &key, AccountSharedData::empty(1, &owner));
        assert!(cache.size() as usize > expected);
        assert_eq!(accounts.snapshot_slot(0, bank_id).size(), expected);
    }

    #[test]
    fn test_load_by_program_slot() {
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));

        // Load accounts owned by various programs into AccountsDb
        let pubkey0 = solana_pubkey::new_rand();
        let account0 = AccountSharedData::empty(1, &Pubkey::from([2; 32]));
        accounts.store_for_tests(0, &pubkey0, &account0);
        let pubkey1 = solana_pubkey::new_rand();
        let account1 = AccountSharedData::empty(1, &Pubkey::from([2; 32]));
        accounts.store_for_tests(0, &pubkey1, &account1);
        let pubkey2 = solana_pubkey::new_rand();
        let account2 = AccountSharedData::empty(1, &Pubkey::from([3; 32]));
        accounts.store_for_tests(0, &pubkey2, &account2);
        accounts.add_root_and_flush_write_cache(0);

        let loaded = accounts.load_by_program_slot(0, BankId::new(0), Some(&Pubkey::from([2; 32])));
        assert_eq!(loaded.len(), 2);
        let loaded = accounts.load_by_program_slot(0, BankId::new(0), Some(&Pubkey::from([3; 32])));
        assert_eq!(loaded, vec![(pubkey2, account2)]);
        let loaded = accounts.load_by_program_slot(0, BankId::new(0), Some(&Pubkey::from([4; 32])));
        assert_eq!(loaded, vec![]);
    }

    impl Accounts {
        pub fn store_for_tests(&self, slot: Slot, pubkey: &Pubkey, account: &AccountSharedData) {
            self.accounts_db
                .store_for_tests((slot, [(pubkey, account)].as_slice()))
        }

        /// useful to adapt tests written prior to introduction of the write cache
        /// to use the write cache
        pub fn add_root_and_flush_write_cache(&self, slot: Slot) {
            self.accounts_db.add_root_for_tests(slot);
            self.accounts_db.flush_accounts_cache_slot_for_tests(slot);
        }
    }

    #[test]
    fn huge_clean() {
        let accounts_db = AccountsDb::default_for_tests();
        let accounts = Accounts::new(Arc::new(accounts_db));
        let mut old_pubkey = Pubkey::default();
        let zero_account = AccountSharedData::empty(0, &Pubkey::default());
        for i in 0..2_000 {
            let pubkey = solana_pubkey::new_rand();
            let account = AccountSharedData::empty(i + 1, &Pubkey::default());
            accounts.store_for_tests(i, &pubkey, &account);
            accounts.store_for_tests(i, &old_pubkey, &zero_account);
            old_pubkey = pubkey;
            accounts.add_root_and_flush_write_cache(i);
        }
        accounts.accounts_db.clean_accounts_for_tests();
    }
}
