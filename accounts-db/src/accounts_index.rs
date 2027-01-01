pub(crate) mod account_map_entry;
mod accounts_index_storage;
mod bucket_map_holder;
pub(crate) mod in_mem_accounts_index;
mod iter;
mod stats;
pub use bucket_map_holder::{
    DEFAULT_NUM_ENTRIES_OVERHEAD, DEFAULT_NUM_ENTRIES_TO_EVICT, MINIMAL_THRESHOLD_NUM_BYTES,
};
use {
    crate::{
        ancestors::Ancestors,
        contains::Contains,
        is_zero_lamport::IsZeroLamport,
        pubkey_bins::{PubkeyBinCalculator, PubkeyBinCalculatorBuilder},
    },
    account_map_entry::{
        AccountMapEntry, LockedSlotListItem, PreAllocatedAccountMapEntry, SlotListReadGuard,
        SlotListWriteGuard,
    },
    accounts_index_storage::AccountsIndexStorage,
    bucket_map_holder::Age,
    in_mem_accounts_index::{InMemAccountsIndex, InsertNewEntryResults, StartupStats},
    iter::AccountsIndexPubkeyIterator,
    log::*,
    rand::{Rng, rng},
    rayon::iter::{IntoParallelIterator, ParallelIterator},
    smallvec::SmallVec,
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    stats::Stats,
    std::{
        fmt::Debug,
        num::NonZeroUsize,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    },
};

pub const BINS_DEFAULT: usize = 8192;
pub const BINS_FOR_TESTING: usize = 2; // we want > 1, but each bin is a few disk files with a disk based index, so fewer is better
pub const BINS_FOR_BENCHMARKS: usize = 8192;
// The unsafe is safe because we're using a fixed, known non-zero value
pub const FLUSH_THREADS_TESTING: NonZeroUsize = NonZeroUsize::new(1).unwrap();
pub const INDEX_LIMIT_THRESHOLD_FOR_TESTING: IndexLimit =
    IndexLimit::Threshold(IndexLimitThreshold {
        num_bytes: 1_000_000_000,
        num_entries_overhead: 100,
        num_entries_to_evict: 100,
    });
pub const ACCOUNTS_INDEX_CONFIG_FOR_TESTING: AccountsIndexConfig = AccountsIndexConfig {
    bins: Some(BINS_FOR_TESTING),
    num_flush_threads: Some(FLUSH_THREADS_TESTING),
    drives: None,
    index_limit: IndexLimit::InMemOnly,
    ages_to_stay_in_cache: None,
    num_initial_accounts: None,
};
pub const ACCOUNTS_INDEX_CONFIG_FOR_BENCHMARKS: AccountsIndexConfig = AccountsIndexConfig {
    bins: Some(BINS_FOR_BENCHMARKS),
    num_flush_threads: Some(FLUSH_THREADS_TESTING),
    drives: None,
    index_limit: IndexLimit::InMemOnly,
    ages_to_stay_in_cache: None,
    num_initial_accounts: None,
};
pub type SlotList<T> = SmallVec<[SlotListItem<T>; 1]>;
pub type ReclaimsSlotList<T> = Vec<SlotListItem<T>>;
/// Reclaimed slot-list items, each with the slot of the newest surviving entry for that account
pub type ReclaimsWithNewestSlot<T> = Vec<(SlotListItem<T>, Slot)>;
pub type SlotListItem<T> = (Slot, T);

/// values returned from `insert_new_if_missing_into_primary_index()`
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct InsertNewIfMissingIntoPrimaryIndexInfo {
    /// number of accounts inserted in the index
    pub count: usize,
    /// Number of accounts added to the index that didn't already exist in the index
    pub num_did_not_exist: u64,
    /// Number of accounts added to the index that already existed, and were in-mem
    pub num_existed_in_mem: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
/// which accounts `scan` should load from disk
pub enum ScanFilter {
    /// Scan both in-memory and on-disk index
    #[default]
    All,

    /// abnormal = slot list.len() != 1
    /// Scan only in-memory index and skip on-disk index
    OnlyAbnormal,

    /// Similar to `OnlyAbnormal but also check on-disk index to verify the
    /// entry on-disk is indeed normal.
    OnlyAbnormalWithVerify,

    /// Similar to `OnlyAbnormal but mark entries in memory as not found
    /// if they are normal
    /// This removes the possibility of any race conditions with index
    /// flushing and simulates the system running an uncached disk index
    /// where nothing 'normal' is ever held in the in memory index as far as
    /// callers are concerned. This could also be a  correct/ideal future api
    /// to similarly provide consistency and remove race condition behavior.
    OnlyAbnormalTest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// how accounts index 'upsert' should handle reclaims
pub enum UpsertReclaim {
    /// overwrite existing data in the same slot and do not return in 'reclaims'
    IgnoreReclaims,
    /// Reclaim all older versions of the account from the index and return
    /// in the 'reclaims'
    ReclaimOldSlots,
}
pub trait IndexValue: 'static + IsZeroLamport + DiskIndexValue {}

pub trait DiskIndexValue:
    'static + Clone + Debug + PartialEq + Copy + Default + Sync + Send
{
}

/// specification of how much memory the in-mem portion of account index can hold
#[derive(Debug, Clone)]
pub enum IndexLimit {
    /// in-mem-only was specified, no disk index
    InMemOnly,
    /// evict from in-mem when usage exceeds threshold in bytes
    Threshold(IndexLimitThreshold),
}

/// Configuration for threshold-based accounts index limit
#[derive(Debug, Clone)]
pub struct IndexLimitThreshold {
    /// The memory limit, in bytes, for the entire accounts index.
    pub num_bytes: u64,
    /// Number of entries below an in-mem index bin's usable capacity at which to begin evicting.
    pub num_entries_overhead: usize,
    /// Number of entries to evict, once we've hit the high watermark.
    pub num_entries_to_evict: usize,
}

#[derive(Debug, Clone)]
pub struct AccountsIndexConfig {
    pub bins: Option<usize>,
    pub num_flush_threads: Option<NonZeroUsize>,
    pub drives: Option<Vec<PathBuf>>,
    pub index_limit: IndexLimit,
    pub ages_to_stay_in_cache: Option<Age>,
    /// Initial number of accounts, used to pre-allocate HashMap capacity at startup.
    pub num_initial_accounts: Option<usize>,
}

impl Default for AccountsIndexConfig {
    fn default() -> Self {
        Self {
            bins: None,
            num_flush_threads: None,
            drives: None,
            index_limit: IndexLimit::InMemOnly,
            ages_to_stay_in_cache: None,
            num_initial_accounts: None,
        }
    }
}

pub fn default_num_flush_threads() -> NonZeroUsize {
    NonZeroUsize::new(std::cmp::max(2, num_cpus::get() / 4)).expect("non-zero system threads")
}

#[derive(Debug)]
/// T: account info type to interact in in-memory items
/// U: account info type to be persisted to disk
pub struct AccountsIndex<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>> {
    pub account_maps: Box<[Arc<InMemAccountsIndex<T, U>>]>,
    pub bin_calculator: PubkeyBinCalculator,
    storage: AccountsIndexStorage<T, U>,

    pub purge_older_root_entries_one_slot_list: AtomicUsize,
}

impl<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>> AccountsIndex<T, U> {
    pub fn default_for_tests() -> Self {
        Self::new(&ACCOUNTS_INDEX_CONFIG_FOR_TESTING, Arc::default())
    }

    pub fn new(config: &AccountsIndexConfig, exit: Arc<AtomicBool>) -> Self {
        let (account_maps, bin_calculator, storage) = Self::allocate_accounts_index(config, exit);
        info!("AccountsIndex bin calculator: {bin_calculator:?}");
        Self {
            purge_older_root_entries_one_slot_list: AtomicUsize::default(),
            account_maps,
            bin_calculator,
            storage,
        }
    }

    #[allow(clippy::type_complexity)]
    fn allocate_accounts_index(
        config: &AccountsIndexConfig,
        exit: Arc<AtomicBool>,
    ) -> (
        Box<[Arc<InMemAccountsIndex<T, U>>]>,
        PubkeyBinCalculator,
        AccountsIndexStorage<T, U>,
    ) {
        let bins = config.bins.unwrap_or(BINS_DEFAULT);
        // create bin_calculator early to verify # bins is reasonable
        let bin_calculator = PubkeyBinCalculatorBuilder::with_bins(
            NonZeroUsize::new(bins).expect("bins is non-zero"),
        );
        let storage = AccountsIndexStorage::new(bins, config, exit);

        let account_maps: Box<_> = (0..bins)
            .map(|bin| Arc::clone(&storage.in_mem[bin]))
            .collect();
        (account_maps, bin_calculator, storage)
    }

    fn iter<'a>(&'a self) -> AccountsIndexPubkeyIterator<'a, T, U> {
        AccountsIndexPubkeyIterator::new(self)
    }

    /// is the accounts index using disk as a backing store
    pub fn is_disk_index_enabled(&self) -> bool {
        self.storage.storage.is_disk_index_enabled()
    }

    /// If true, dirty entries are flushed to disk once they exit the write cache
    pub(crate) fn should_write_through(&self) -> bool {
        self.storage.storage.should_write_through()
    }

    /// Returns true if `pubkey`'s newest version in the in-mem index is not zero lamport. Never
    /// reads the disk index, so an entry only on disk reads as false.
    pub(crate) fn is_alive_in_mem(&self, pubkey: &Pubkey) -> bool {
        self.get_bin(pubkey).get_only_in_mem(pubkey, false, |entry| {
            entry.is_some_and(|entry| {
                entry
                    .slot_list_read_lock()
                    .iter()
                    .max_by_key(|(slot, _info)| *slot)
                    .is_some_and(|(_slot, info)| !info.is_zero_lamport())
            })
        })
    }

    /// Gets the index's entry for `pubkey` and applies `callback` to it
    ///
    /// If `callback`'s boolean return value is true, add this entry to the in-mem cache.
    pub fn get_and_then<R>(
        &self,
        pubkey: &Pubkey,
        callback: impl FnOnce(Option<&AccountMapEntry<T>>) -> (bool, R),
    ) -> R {
        self.get_bin(pubkey).get_internal_inner(pubkey, callback)
    }

    /// Calls `f` under `pubkey`'s slot list lock if `slot` is its newest version
    pub(crate) fn if_newest_and_then<R>(
        &self,
        pubkey: &Pubkey,
        slot: Slot,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        self.get_and_then(pubkey, |entry| {
            let result = entry.and_then(|entry| {
                let slot_list = entry.slot_list_read_lock();
                self.latest_slot(None, &slot_list, None)
                    .is_some_and(|newest| slot_list[newest].0 == slot)
                    .then(f)
            });
            (false, result)
        })
    }

    /// Gets the index's entry for `pubkey`, with `ancestors`,
    /// and applies `callback` to it
    pub(crate) fn get_with_and_then<R>(
        &self,
        pubkey: &Pubkey,
        ancestors: &Ancestors,
        should_add_to_in_mem_cache: bool,
        callback: impl FnOnce(LockedSlotListItem<'_, T>) -> R,
    ) -> Option<R> {
        let max_root = ancestors.min_slot();
        self.get_and_then(pubkey, |entry| {
            let callback_result = entry.and_then(|entry| {
                self.get_account_info_with_and_then(entry, Some(ancestors), max_root, callback)
            });
            (should_add_to_in_mem_cache, callback_result)
        })
    }

    /// Gets the account info (and slot) in `entry`, with `ancestors` and `max_root`,
    /// and applies `callback` to it
    pub(crate) fn get_account_info_with_and_then<R>(
        &self,
        entry: &AccountMapEntry<T>,
        ancestors: Option<&Ancestors>,
        max_root: Option<Slot>,
        callback: impl FnOnce(LockedSlotListItem<'_, T>) -> R,
    ) -> Option<R> {
        let slot_list = entry.slot_list_read_lock();
        self.latest_slot(ancestors, &slot_list, max_root)
            .map(|found_index| callback(slot_list.locked_item(found_index)))
    }

    /// Is `pubkey` in the index?
    #[cfg(feature = "dev-context-only-utils")]
    pub(crate) fn contains(&self, pubkey: &Pubkey) -> bool {
        self.get_and_then(pubkey, |entry| (false, entry.is_some()))
    }

    /// Is `pubkey`, with `ancestors`, in the index?
    #[cfg(test)]
    fn contains_with(&self, pubkey: &Pubkey, ancestors: &Ancestors) -> bool {
        self.get_with_and_then(pubkey, ancestors, false, |_| ())
            .is_some()
    }

    /// Remove keys from the account index if the key's slot list is empty.
    pub fn handle_dead_keys(&self, dead_keys: &[Pubkey]) {
        for key in dead_keys {
            self.get_bin(key).remove_if_slot_list_empty(*key);
        }
    }

    /// call func with every pubkey and index visible from a given set of ancestors.
    /// `should_abort` is checked after each pubkey; the scan stops once it returns true.
    pub(crate) fn scan_accounts<F>(
        &self,
        ancestors: &Ancestors,
        max_root: Slot,
        mut func: F,
        mut should_abort: impl FnMut() -> bool,
    ) where
        F: FnMut(&Pubkey, LockedSlotListItem<'_, T>),
    {
        for pubkeys in self.iter() {
            for pubkey in pubkeys {
                self.get_and_then(&pubkey, |entry| {
                    if let Some(list) = entry {
                        let list_r = &list.slot_list_read_lock();
                        if let Some(index) =
                            self.latest_slot(Some(ancestors), list_r, Some(max_root))
                        {
                            func(&pubkey, list_r.locked_item(index));
                        }
                    }
                    let add_to_in_mem_cache = false;
                    (add_to_in_mem_cache, ())
                });
                if should_abort() {
                    return;
                }
            }
        }
    }

    /// Removes `slots_to_purge` from the slot list of `pubkey`, pushing removed entries into
    /// `reclaims`.
    ///
    /// returns true if, after this fn call:
    /// accounts index entry for `pubkey` has an empty slot list
    /// or `pubkey` does not exist in accounts index
    pub(crate) fn purge_exact(
        &self,
        pubkey: &Pubkey,
        slots_to_purge: impl for<'a> Contains<'a, Slot>,
        reclaims: &mut ReclaimsSlotList<T>,
    ) -> bool {
        let map = self.get_bin(pubkey);
        map.slot_list_mut(pubkey, |slot_list| {
            let count = slot_list.retain_and_count(|(slot, item)| {
                let should_purge = slots_to_purge.contains(slot);
                if should_purge {
                    reclaims.push((*slot, *item));
                    false
                } else {
                    true
                }
            });
            count == 0
        })
        .unwrap_or(true)
    }

    // Given a SlotList `L`, a list of ancestors and a maximum slot, find the latest element
    // in `L`, where the slot `S` is an ancestor or root, and if `S` is a root, then `S <= max_root`
    pub(crate) fn latest_slot(
        &self,
        ancestors: Option<&Ancestors>,
        slot_list: &[SlotListItem<T>],
        max_root_inclusive: Option<Slot>,
    ) -> Option<usize> {
        let mut current_max = 0;
        let mut rv = None;
        if let Some(ancestors) = ancestors
            && !ancestors.is_empty()
        {
            for (i, (slot, _t)) in slot_list.iter().rev().enumerate() {
                if (rv.is_none() || *slot > current_max) && ancestors.contains_key(slot) {
                    rv = Some(i);
                    current_max = *slot;
                }
            }
        }

        // If we found an ancestor, then we can return early without checking the roots
        // If there is a root that is newer than the newest ancestor but not an ancestor
        // then the root is from a different fork and should not be returned
        if let Some(rv) = rv {
            return Some(slot_list.len() - 1 - rv);
        }

        let max_root_inclusive = max_root_inclusive.unwrap_or(Slot::MAX);

        slot_list
            .iter()
            .enumerate()
            .filter(|(_, (slot, _t))| *slot <= max_root_inclusive)
            .max_by_key(|(_, (slot, _t))| *slot)
            .map(|(index, _)| index)
    }

    pub(crate) fn stats(&self) -> &Stats {
        &self.storage.storage.stats
    }

    /// Report index stats when due.
    pub fn report_stats(&self) {
        self.stats()
            .report_stats(&self.storage.storage, &self.account_maps);
    }

    /// Number of pubkeys tracked by the index, in-mem and on-disk.
    pub fn num_accounts(&self) -> usize {
        self.stats().total_count()
    }

    /// get stats related to startup
    pub(crate) fn get_startup_stats(&self) -> &StartupStats {
        &self.storage.storage.startup_stats
    }

    pub(crate) fn set_startup(&self, value: Startup) {
        self.storage.set_startup(value);
    }

    /// Scan AccountsIndex for a given iterator of Pubkeys.
    ///
    /// This fn takes 3 arguments.
    ///  - an iterator of pubkeys to scan
    ///  - callback fn to run for each pubkey in the accounts index
    ///  - a ScanFilter to determine which accounts to scan
    ///
    /// The `callback` fn takes in 2 arguments:
    ///   - the first an immutable ref of the pubkey,
    ///   - the second an option of the SlotList
    pub(crate) fn scan<'a, F, I>(&self, pubkeys: I, mut callback: F, filter: ScanFilter)
    where
        F: FnMut(&'a Pubkey, Option<&SlotListReadGuard<'_, T>>),
        I: Iterator<Item = &'a Pubkey>,
    {
        let mut lock = None;
        let mut last_bin = self.bins(); // too big, won't match
        pubkeys.into_iter().for_each(|pubkey| {
            let bin = self.bin_calculator.bin_from_pubkey(pubkey);
            if bin != last_bin {
                // cannot reuse lock since next pubkey is in a different bin than previous one
                lock = Some(&self.account_maps[bin]);
                last_bin = bin;
            }

            let mut internal_callback = |entry: Option<&AccountMapEntry<T>>| {
                if let Some(locked_entry) = entry {
                    let slot_list = locked_entry.slot_list_read_lock();
                    callback(pubkey, Some(&slot_list));
                } else {
                    callback(pubkey, None);
                }
                (false, ())
            };

            match filter {
                ScanFilter::All => {
                    lock.as_ref()
                        .unwrap()
                        .get_internal_inner(pubkey, internal_callback);
                }
                ScanFilter::OnlyAbnormal
                | ScanFilter::OnlyAbnormalWithVerify
                | ScanFilter::OnlyAbnormalTest => {
                    let found =
                        lock.as_ref()
                            .unwrap()
                            .get_only_in_mem(pubkey, false, |mut entry| {
                                if matches!(filter, ScanFilter::OnlyAbnormalTest)
                                    && let Some(local_entry) = entry
                                    && local_entry.slot_list_lock_read_len() == 1
                                {
                                    // Account was found in memory, but is a single slot account.
                                    // For testing purposes, return None as this can be treated like
                                    // a normal account that was flushed to storage.
                                    entry = None;
                                }
                                internal_callback(entry);
                                entry.is_some()
                            });
                    if !found && matches!(filter, ScanFilter::OnlyAbnormalWithVerify) {
                        lock.as_ref().unwrap().get_internal_inner(pubkey, |entry| {
                            assert!(entry.is_some(), "{pubkey}, entry: {entry:?}");
                            let entry = entry.unwrap();
                            assert_eq!(entry.slot_list_lock_read_len(), 1, "{pubkey}");
                            (false, ())
                        });
                    }
                }
            }
        });
    }

    pub(crate) fn get_bin(&self, pubkey: &Pubkey) -> &InMemAccountsIndex<T, U> {
        &self.account_maps[self.bin_calculator.bin_from_pubkey(pubkey)]
    }

    pub fn bins(&self) -> usize {
        self.account_maps.len()
    }

    /// Write through to disk the in-mem entries for `pubkeys`. Each entry is only persisted if it
    /// is dirty and `slot_list.len() == 1`. Persisting an entry clears its dirty flag so it
    /// becomes eligible for eviction. No-op when disk index is disabled.
    pub fn write_through_pubkeys(&self, pubkeys: Vec<Pubkey>) {
        if !self.storage.storage.should_write_through() {
            return;
        }
        for pubkey in pubkeys {
            self.get_bin(&pubkey).try_write_through(&pubkey);
        }
    }

    /// Same functionally to upsert, but:
    /// 1. operates on a batch of items in reusable Vec, draining all elements
    /// 2. holds the write lock for the duration of adding the items
    ///
    /// Can save time when inserting lots of new keys.
    /// This is designed to be called at startup time.
    pub(crate) fn insert_new_if_missing_into_primary_index(
        &self,
        slot: Slot,
        items: &mut Vec<(Pubkey, T)>,
    ) -> InsertNewIfMissingIntoPrimaryIndexInfo {
        if !self.storage.storage.is_disk_index_enabled() {
            return self.insert_new_if_missing_into_in_mem_index(slot, items);
        }

        let mut count = 0;

        // offset bin processing in the 'binned' array by a random amount.
        // This results in calls to startup_insert_only from different threads starting at different bins to avoid
        // lock contention.
        let bins = self.bins();
        let random_bin_offset = rng().random_range(0..bins);
        let bin_calc = &self.bin_calculator;
        items.sort_unstable_by(|(pubkey_a, _), (pubkey_b, _)| {
            ((bin_calc.bin_from_pubkey(pubkey_a) + random_bin_offset) % bins)
                .cmp(&((bin_calc.bin_from_pubkey(pubkey_b) + random_bin_offset) % bins))
                .then_with(|| pubkey_a.cmp(pubkey_b))
        });

        while !items.is_empty() {
            let mut start_index = items.len() - 1;
            let mut last_pubkey = &items[start_index].0;
            let pubkey_bin = bin_calc.bin_from_pubkey(last_pubkey);
            // Find the smallest index with the same pubkey bin
            while start_index > 0 {
                let next = start_index - 1;
                let next_pubkey = &items[next].0;
                assert_ne!(
                    next_pubkey, last_pubkey,
                    "Accounts may only be stored once per slot: {slot}"
                );
                if bin_calc.bin_from_pubkey(next_pubkey) != pubkey_bin {
                    break;
                }
                start_index = next;
                last_pubkey = next_pubkey;
            }

            let r_account_maps = self.account_maps[pubkey_bin].as_ref();
            // count only considers non-duplicate accounts
            count += items.len() - start_index;

            let items = items.drain(start_index..);
            r_account_maps.startup_insert_only(slot, items);
        }

        InsertNewIfMissingIntoPrimaryIndexInfo {
            count,
            ..Default::default()
        }
    }

    fn insert_new_if_missing_into_in_mem_index(
        &self,
        slot: Slot,
        items: &mut Vec<(Pubkey, T)>,
    ) -> InsertNewIfMissingIntoPrimaryIndexInfo {
        let mut info = InsertNewIfMissingIntoPrimaryIndexInfo {
            count: items.len(),
            ..Default::default()
        };
        let bin_calc = &self.bin_calculator;
        // Inserting in bin order probes the index faster than inserting in storage order.
        items.sort_unstable_by_key(|(pubkey, _)| bin_calc.bin_from_pubkey(pubkey));
        // Threads start at different bins to avoid lock contention.
        let start_bin = rng().random_range(0..self.bins());
        let start =
            items.partition_point(|(pubkey, _)| bin_calc.bin_from_pubkey(pubkey) < start_bin);
        let (before_start, from_start) = items.split_at(start);
        let storage = self.storage.storage.as_ref();
        for &(pubkey, account_info) in from_start.iter().chain(before_start) {
            let r_account_maps = self.account_maps[bin_calc.bin_from_pubkey(&pubkey)].as_ref();
            let new_entry = PreAllocatedAccountMapEntry::new(slot, account_info, storage, false);
            match r_account_maps.insert_new_entry_if_missing_with_lock(pubkey, new_entry) {
                InsertNewEntryResults::DidNotExist => info.num_did_not_exist += 1,
                InsertNewEntryResults::Existed { other_slot, .. } => {
                    let duplicates = other_slot
                        .map(|other_slot| (other_slot, pubkey))
                        .into_iter()
                        .chain([(slot, pubkey)]);
                    r_account_maps.startup_update_duplicates_from_in_memory_only(duplicates);
                    info.num_existed_in_mem += 1;
                }
            }
        }
        items.clear();
        info
    }

    /// use Vec<> because the internal vecs are already allocated per bin
    pub(crate) fn populate_and_retrieve_duplicate_keys_from_startup(
        &self,
        f: impl Fn(Vec<(Slot, Pubkey)>) + Sync + Send,
    ) {
        (0..self.bins())
            .into_par_iter()
            .map(|pubkey_bin| {
                let r_account_maps = &self.account_maps[pubkey_bin];
                if self.storage.storage.is_disk_index_enabled() {
                    r_account_maps.populate_and_retrieve_duplicate_keys_from_startup()
                } else {
                    r_account_maps.startup_take_duplicates_from_in_memory_only()
                }
            })
            .for_each(f);
    }

    /// Updates the primary index for `pubkey` at `new_slot` with `account_info`.
    ///
    /// On return, the previous account info may be returned in `reclaims` depending on `reclaim`.
    pub fn upsert(
        &self,
        new_slot: Slot,
        old_slot: Slot,
        pubkey: &Pubkey,
        account_info: T,
        reclaims: &mut ReclaimsSlotList<T>,
        reclaim: UpsertReclaim,
    ) {
        // vast majority of updates are to item already in accounts index, so store as raw to avoid unnecessary allocations
        let store_raw = true;
        let new_item = PreAllocatedAccountMapEntry::new(
            new_slot,
            account_info,
            &self.storage.storage,
            store_raw,
        );
        let map = self.get_bin(pubkey);
        map.upsert(pubkey, new_item, Some(old_slot), reclaims, reclaim);
    }

    /// Replaces the slot list entry at `old_slot` with `(new_slot, account_info)` for `pubkey`.
    ///
    /// Used by the shrink path: the account already exists in the index at `old_slot`, and
    /// shrink is rewriting it into a new storage at `new_slot`. The previous entry is discarded
    /// (no reclaims are returned — the caller manages the source storage's alive-bytes accounting).
    ///
    /// Panics if `old_slot` is not present in the slot list.
    pub fn replace(&self, new_slot: Slot, old_slot: Slot, pubkey: &Pubkey, account_info: T) {
        let map = self.get_bin(pubkey);
        map.replace(pubkey, (new_slot, account_info), old_slot);
    }

    /// Removes the pubkey from the index
    /// Populate reclaims with any entries previously in the slot list
    pub fn delete(&self, pubkey: &Pubkey, reclaims: &mut ReclaimsSlotList<T>) {
        let map = self.get_bin(pubkey);
        map.delete(pubkey, reclaims);
    }

    /// Length of `pubkey`'s slot list, 0 if the pubkey is not in the index
    #[cfg(feature = "dev-context-only-utils")]
    pub fn slot_list_len(&self, pubkey: &Pubkey) -> usize {
        let map = self.get_bin(pubkey);
        map.get_internal_inner(pubkey, |entry| {
            (
                false,
                entry
                    .map(|entry| entry.slot_list_lock_read_len())
                    .unwrap_or_default(),
            )
        })
    }

    /// Reclaims every entry older than the newest entry at or below the clean root.
    /// Each reclaim carries the slot of that newest entry.
    /// Returns true if the slot list was completely purged (is empty at the end).
    fn purge_older_root_entries(
        &self,
        slot_list: &mut SlotListWriteGuard<T>,
        reclaims: &mut ReclaimsWithNewestSlot<T>,
        max_clean_root_inclusive: Slot,
    ) -> bool {
        if slot_list.len() <= 1 {
            self.purge_older_root_entries_one_slot_list
                .fetch_add(1, Ordering::Relaxed);
        }
        // Find the newest slot at or below the clean root, then reclaim every slot older than it.
        let newest_slot = slot_list
            .iter()
            .map(|(slot, _)| *slot)
            .filter(|slot| slot <= &max_clean_root_inclusive)
            .max()
            .unwrap_or_default();

        slot_list.retain_and_count(|(slot, value)| {
            let should_purge = *slot < newest_slot;
            if should_purge {
                reclaims.push(((*slot, *value), newest_slot));
            }
            !should_purge
        }) == 0
    }

    /// Remove all older rooted entries for `pubkey` from the accounts index, pushing each
    /// removed entry into `reclaims`.
    /// Return true if this call removed the pubkey's entry from the accounts index.
    #[must_use]
    pub fn clean_rooted_entries(
        &self,
        pubkey: &Pubkey,
        reclaims: &mut ReclaimsWithNewestSlot<T>,
        max_clean_root_inclusive: Slot,
    ) -> bool {
        let map = self.get_bin(pubkey);
        // `None` means the pubkey is not in the index; nothing was removed.
        map.slot_list_mut(pubkey, |slot_list| {
            self.purge_older_root_entries(slot_list, reclaims, max_clean_root_inclusive);

            // If only a zero lamport single ref account remains, then reclaim it. It will be converted
            // into a tombstone
            if let &[(slot, account_info)] = &**slot_list
                && account_info.is_zero_lamport()
            {
                reclaims.push(((slot, account_info), slot));
                slot_list.clear();
            }
            slot_list.is_empty()
        })
        .unwrap_or(false)
            && map.remove_if_slot_list_empty(*pubkey)
    }

    /// Cleans all older rooted entries for each pubkey in the accounts index.
    /// All pubkeys must be from a single bin
    pub fn clean_rooted_entries_by_bin(&self, pubkeys_by_bin: &[Pubkey]) -> ReclaimsSlotList<T> {
        let mut reclaims = ReclaimsSlotList::new();

        let map = match pubkeys_by_bin.first() {
            Some(pubkey) => self.get_bin(pubkey),
            None => return reclaims, // no pubkeys to process, return
        };

        for pubkey in pubkeys_by_bin {
            map.clean_slot_list_on_startup(pubkey, &mut reclaims);
        }
        reclaims
    }
}

/// modes the system can be in
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Startup {
    /// not startup, but steady state execution
    Normal,
    /// startup (not steady state execution)
    /// requesting 'startup'-like behavior where in-mem acct idx items are flushed asap
    Startup,
}

#[cfg(test)]
mod tests {
    use {
        super::{bucket_map_holder::BucketMapHolder, *},
        crate::accounts_index::account_map_entry::AccountMapEntryMeta,
        std::collections::HashSet,
        test_case::test_matrix,
    };

    #[test]
    fn test_get_empty() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let ancestors = Ancestors::default();
        let key = &key;
        assert!(!index.contains_with(key, &ancestors));

        let mut num = 0;
        index.scan_accounts(&ancestors, 0, |_pubkey, _index| num += 1, || false);
        assert_eq!(num, 0);
    }

    const UPSERT_RECLAIM_TEST_DEFAULT: UpsertReclaim = UpsertReclaim::ReclaimOldSlots;

    #[test]
    fn test_in_memory_index_without_flusher() {
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        assert_eq!(index.storage.storage.threads, 0);
        let key = Pubkey::new_unique();
        let mut reclaims = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, true, &mut reclaims, UPSERT_RECLAIM_TEST_DEFAULT);
        assert!(index.contains_with(&key, &Ancestors::default()));
    }

    #[test]
    fn test_disk_index_starts_configured_flushers() {
        let config = AccountsIndexConfig {
            index_limit: INDEX_LIMIT_THRESHOLD_FOR_TESTING,
            num_flush_threads: NonZeroUsize::new(2),
            ..ACCOUNTS_INDEX_CONFIG_FOR_TESTING
        };
        let index = AccountsIndex::<bool, bool>::new(&config, Arc::default());
        assert_eq!(index.storage.storage.threads, 2);
    }

    #[test]
    fn test_insert_no_ancestors() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, true, &mut gc, UPSERT_RECLAIM_TEST_DEFAULT);
        assert!(gc.is_empty());

        let ancestors = Ancestors::default();
        assert!(index.contains_with(&key, &ancestors));

        let mut num = 0;
        index.scan_accounts(&ancestors, 0, |_pubkey, _index| num += 1, || false);
        assert_eq!(num, 1);
    }

    #[test]
    fn test_is_alive_in_mem() {
        use crate::account_info::{AccountInfo, StorageLocation};
        let index = AccountsIndex::<AccountInfo, AccountInfo>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        let alive = AccountInfo::new(StorageLocation::AccountsFile(0, 0), false);
        let zero = AccountInfo::new(StorageLocation::AccountsFile(1, 0), true);
        let alive_key = solana_pubkey::new_rand();
        let closed_key = solana_pubkey::new_rand();
        index.upsert(0, 0, &alive_key, alive, &mut gc, UpsertReclaim::IgnoreReclaims);
        index.upsert(0, 0, &closed_key, alive, &mut gc, UpsertReclaim::IgnoreReclaims);
        // The newest version is zero lamport, which clean may purge
        index.upsert(1, 1, &closed_key, zero, &mut gc, UpsertReclaim::IgnoreReclaims);

        assert!(index.is_alive_in_mem(&alive_key));
        assert!(!index.is_alive_in_mem(&closed_key));
        assert!(!index.is_alive_in_mem(&solana_pubkey::new_rand()));
    }

    type AccountInfoTest = f64;

    impl IndexValue for AccountInfoTest {}
    impl DiskIndexValue for AccountInfoTest {}

    impl IsZeroLamport for AccountInfoTest {
        fn is_zero_lamport(&self) -> bool {
            true
        }
    }

    #[test]
    #[should_panic(expected = "Accounts may only be stored once per slot:")]
    fn test_insert_duplicates_disk_index() {
        let key = solana_pubkey::new_rand();
        let pubkey = &key;
        let slot = 0;
        let mut ancestors = Ancestors::default();
        ancestors.insert(slot);

        let account_info = true;
        let mut config = ACCOUNTS_INDEX_CONFIG_FOR_TESTING;
        config.index_limit = INDEX_LIMIT_THRESHOLD_FOR_TESTING;
        let index = AccountsIndex::<bool, bool>::new(&config, Arc::default());
        let account_info2: bool = !account_info;
        let mut items = vec![(*pubkey, account_info), (*pubkey, account_info2)];
        index.set_startup(Startup::Startup);
        index.insert_new_if_missing_into_primary_index(slot, &mut items);
    }

    #[test]
    fn test_insert_new_with_lock_no_ancestors() {
        let key = solana_pubkey::new_rand();
        let pubkey = &key;
        let slot = 0;

        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let account_info = true;
        let mut items = vec![(*pubkey, account_info)];
        index.set_startup(Startup::Startup);
        let expected_len = items.len();
        let result = index.insert_new_if_missing_into_primary_index(slot, &mut items);
        assert_eq!(result.count, expected_len);
        index.set_startup(Startup::Normal);

        let ancestors = Ancestors::default();
        assert!(index.contains_with(pubkey, &ancestors));
        assert_eq!(index.slot_list_len(pubkey), 1);

        let mut num = 0;
        index.scan_accounts(&ancestors, 0, |_pubkey, _index| num += 1, || false);
        assert_eq!(num, 1);

        // not zero lamports
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let account_info = false;
        let mut items = vec![(*pubkey, account_info)];
        index.set_startup(Startup::Startup);
        let expected_len = items.len();
        let result = index.insert_new_if_missing_into_primary_index(slot, &mut items);
        assert_eq!(result.count, expected_len);
        index.set_startup(Startup::Normal);

        let ancestors = Ancestors::default();
        assert!(index.contains_with(pubkey, &ancestors));
        assert_eq!(index.slot_list_len(pubkey), 1);

        let mut num = 0;
        index.scan_accounts(&ancestors, 0, |_pubkey, _index| num += 1, || false);
        assert_eq!(num, 1);
    }

    fn get_pre_allocated<T: IndexValue>(
        slot: Slot,
        account_info: T,
        storage: &Arc<BucketMapHolder<T, T>>,
        store_raw: bool,
        to_raw_first: bool,
    ) -> PreAllocatedAccountMapEntry<T> {
        let entry = PreAllocatedAccountMapEntry::new(slot, account_info, storage, store_raw);

        if to_raw_first {
            // convert to raw
            let (slot2, account_info2) = entry.into();
            // recreate using extracted raw
            PreAllocatedAccountMapEntry::new(slot2, account_info2, storage, store_raw)
        } else {
            entry
        }
    }

    #[test]
    fn test_clean_rooted_entries_by_bin_empty() {
        let index: AccountsIndex<bool, bool> = AccountsIndex::<bool, bool>::default_for_tests();
        let pubkeys_by_bin: Vec<Pubkey> = vec![];

        let reclaims = index.clean_rooted_entries_by_bin(&pubkeys_by_bin);

        assert!(reclaims.is_empty());
    }

    #[test]
    fn test_clean_rooted_entries_by_bin_single_entry() {
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let pubkey = solana_pubkey::new_rand();
        let slot = 0;
        let account_info = true;

        let mut gc = ReclaimsSlotList::new();
        index.upsert(
            slot,
            slot,
            &pubkey,
            account_info,
            &mut gc,
            UPSERT_RECLAIM_TEST_DEFAULT,
        );

        assert!(gc.is_empty());

        let reclaims = index.clean_rooted_entries_by_bin(&[pubkey]);

        assert_eq!(reclaims.len(), 0);
    }

    #[test]
    fn test_clean_rooted_entries_by_bin_with_reclaim() {
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let pubkey = solana_pubkey::new_rand();
        let slot1 = 0;
        let slot2 = 1;
        let account_info1 = 0;
        let account_info2 = 1;

        let mut gc = ReclaimsSlotList::new();
        for (slot, account_info) in [(slot1, account_info1), (slot2, account_info2)] {
            index.upsert(
                slot,
                slot,
                &pubkey,
                account_info,
                &mut gc,
                UpsertReclaim::IgnoreReclaims,
            );
        }

        assert!(gc.is_empty());

        let reclaims = index.clean_rooted_entries_by_bin(&[pubkey]);
        assert_eq!(reclaims, ReclaimsSlotList::from([(slot1, account_info1)]));
    }

    #[test]
    fn test_clean_rooted_entries_by_bin_multiple_pubkeys() {
        let index: AccountsIndex<bool, bool> = AccountsIndex::<bool, bool>::default_for_tests();
        let bin_index = 0;
        let mut pubkeys = Vec::new();
        let mut expected_reclaims = ReclaimsSlotList::new();
        let mut gc = ReclaimsSlotList::new();

        while pubkeys.len() < 10 {
            let new_pubkey = solana_pubkey::new_rand();

            // Ensure the pubkey is in the desired bin
            if index.bin_calculator.bin_from_pubkey(&new_pubkey) == bin_index {
                pubkeys.push(new_pubkey);
            }
        }

        for (i, pubkey) in pubkeys.iter().enumerate() {
            let num_inserts: u64 = i as u64 % 4 + 1;

            for slot in 0..num_inserts {
                if slot > 0 {
                    expected_reclaims.push((slot - 1, true));
                }
                index.upsert(
                    slot,
                    slot,
                    pubkey,
                    true,
                    &mut gc,
                    UpsertReclaim::IgnoreReclaims,
                );
            }
        }

        assert!(gc.is_empty());

        let mut reclaims = index.clean_rooted_entries_by_bin(&pubkeys);
        reclaims.sort_unstable();
        expected_reclaims.sort_unstable();

        assert!(!reclaims.is_empty());
        assert_eq!(reclaims, expected_reclaims);
    }

    #[test]
    fn test_new_entry() {
        for store_raw in [false, true] {
            for to_raw_first in [false, true] {
                let slot = 0;
                // account_info type that is NOT cached
                let account_info = true;
                let index = AccountsIndex::default_for_tests();

                let new_entry = get_pre_allocated(
                    slot,
                    account_info,
                    &index.storage.storage,
                    store_raw,
                    to_raw_first,
                )
                .into_account_map_entry(&index.storage.storage);
                assert_eq!(new_entry.slot_list_lock_read_len(), 1);
                assert_eq!(
                    new_entry.slot_list_read_lock().to_vec(),
                    vec![(slot, account_info)]
                );
            }
        }
    }

    #[test]
    fn test_batch_insert() {
        let slot0 = 0;
        let key0 = solana_pubkey::new_rand();
        let key1 = solana_pubkey::new_rand();

        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let account_infos = [true, false];

        index.set_startup(Startup::Startup);
        let mut items = vec![(key0, account_infos[0]), (key1, account_infos[1])];
        let expected_len = items.len();
        let result = index.insert_new_if_missing_into_primary_index(slot0, &mut items);
        assert_eq!(result.count, expected_len);
        index.set_startup(Startup::Normal);

        for (i, key) in [key0, key1].iter().enumerate() {
            index.get_and_then(key, |entry| {
                assert_eq!(
                    entry.unwrap().slot_list_read_lock().as_ref(),
                    &[(slot0, account_infos[i])],
                );
                (false, ())
            });
        }
    }

    fn test_new_entry_code_paths_helper<T: IndexValue>(
        account_infos: [T; 2],
        upsert_method: Option<UpsertReclaim>,
        use_disk: bool,
    ) {
        let slot0 = 0;
        let slot1 = 1;
        let key = solana_pubkey::new_rand();

        let mut config = ACCOUNTS_INDEX_CONFIG_FOR_TESTING;
        config.index_limit = if use_disk {
            INDEX_LIMIT_THRESHOLD_FOR_TESTING
        } else {
            IndexLimit::InMemOnly
        };
        let index = AccountsIndex::<T, T>::new(&config, Arc::default());
        let mut gc = ReclaimsSlotList::new();

        match upsert_method {
            Some(upsert_method) => {
                // insert first entry for pubkey. This will use new_entry_after_update and not call update.
                index.upsert(slot0, slot0, &key, account_infos[0], &mut gc, upsert_method);
            }
            None => {
                let mut items = vec![(key, account_infos[0])];
                index.set_startup(Startup::Startup);
                let expected_len = items.len();
                let result = index.insert_new_if_missing_into_primary_index(slot0, &mut items);
                assert_eq!(result.count, expected_len);
                index.set_startup(Startup::Normal);
            }
        }
        assert!(gc.is_empty());

        // verify the added entry matches expected
        index.get_and_then(&key, |entry| {
            let entry = entry.unwrap();
            let slot_list = entry.slot_list_read_lock();
            assert_eq!(slot_list.as_ref(), &[(slot0, account_infos[0])]);
            let new_entry = PreAllocatedAccountMapEntry::new(
                slot0,
                account_infos[0],
                &index.storage.storage,
                false,
            )
            .into_account_map_entry(&index.storage.storage);
            assert_eq!(slot_list.as_ref(), new_entry.slot_list_read_lock().as_ref(),);
            (false, ())
        });

        match upsert_method {
            Some(upsert_method) => {
                // insert second entry for pubkey. This will use update and NOT use new_entry_after_update.
                index.upsert(slot1, slot1, &key, account_infos[1], &mut gc, upsert_method);
            }
            None => {
                // this has the effect of aging out everything in the in-mem cache
                for _ in 0..5 {
                    index.set_startup(Startup::Startup);
                    index.set_startup(Startup::Normal);
                }

                let mut items = vec![(key, account_infos[1])];
                index.set_startup(Startup::Startup);
                let expected_len = items.len();
                let result = index.insert_new_if_missing_into_primary_index(slot1, &mut items);
                assert_eq!(result.count, expected_len);
                index.set_startup(Startup::Normal);
            }
        }

        // There should be reclaims if entries are uncached and old slots are being reclaimed
        let should_have_reclaims = upsert_method == Some(UpsertReclaim::ReclaimOldSlots);

        if should_have_reclaims {
            assert!(!gc.is_empty());
            assert_eq!(gc.len(), 1);
            assert_eq!(gc[0], (slot0, account_infos[0]));
        } else {
            assert!(gc.is_empty());
        }

        index.populate_and_retrieve_duplicate_keys_from_startup(|_slot_keys| {});

        let last_item = index.get_and_then(&key, |entry| {
            let entry = entry.unwrap();
            let slot_list = entry.slot_list_read_lock();

            if should_have_reclaims {
                assert_eq!(slot_list.as_ref(), &[(slot1, account_infos[1])],);
            } else {
                assert_eq!(
                    slot_list.as_ref(),
                    &[(slot0, account_infos[0]), (slot1, account_infos[1])],
                );
            }
            (false, *slot_list.last().unwrap())
        });

        let new_entry = PreAllocatedAccountMapEntry::new(
            slot1,
            account_infos[1],
            &index.storage.storage,
            false,
        );

        assert_eq!(last_item, new_entry.into());
    }

    #[test_matrix(
        [false, true],
        [None, Some(UpsertReclaim::ReclaimOldSlots)]
    )]
    fn test_new_entry_and_update_code_paths(use_disk: bool, upsert_method: Option<UpsertReclaim>) {
        test_new_entry_code_paths_helper([1, 2], upsert_method, use_disk);
    }

    #[test]
    fn test_insert_ignore_reclaims() {
        {
            // non-cached
            let key = solana_pubkey::new_rand();
            let index = AccountsIndex::<u64, u64>::default_for_tests();
            let mut reclaims = ReclaimsSlotList::new();
            let slot = 0;
            let value = 1;
            index.upsert(
                slot,
                slot,
                &key,
                value,
                &mut reclaims,
                UpsertReclaim::ReclaimOldSlots,
            );
            assert!(reclaims.is_empty());
            index.upsert(
                slot,
                slot,
                &key,
                value,
                &mut reclaims,
                UpsertReclaim::ReclaimOldSlots,
            );
            // reclaimed
            assert!(!reclaims.is_empty());
            reclaims.clear();
            index.upsert(
                slot,
                slot,
                &key,
                value,
                &mut reclaims,
                // since IgnoreReclaims, we should expect reclaims to be empty
                UpsertReclaim::IgnoreReclaims,
            );
            // reclaims is ignored
            assert!(reclaims.is_empty());
        }
    }

    #[test]
    fn test_insert_with_ancestors() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, true, &mut gc, UPSERT_RECLAIM_TEST_DEFAULT);
        assert!(gc.is_empty());

        let ancestors = Ancestors::from(vec![0]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 0);
                assert!(slot_list_item.info());
            })
            .unwrap();

        let mut num = 0;
        let mut found_key = false;
        index.scan_accounts(
            &ancestors,
            0,
            |pubkey, _index| {
                if pubkey == &key {
                    found_key = true
                };
                num += 1
            },
            || false,
        );

        assert_eq!(num, 1);
        assert!(found_key);
    }

    fn setup_accounts_index_keys(num_pubkeys: usize) -> (AccountsIndex<bool, bool>, Vec<Pubkey>) {
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let root_slot = 0;

        let mut pubkeys: Vec<Pubkey> = std::iter::repeat_with(|| {
            let new_pubkey = solana_pubkey::new_rand();
            index.upsert(
                root_slot,
                root_slot,
                &new_pubkey,
                true,
                &mut ReclaimsSlotList::new(),
                UPSERT_RECLAIM_TEST_DEFAULT,
            );
            new_pubkey
        })
        .take(num_pubkeys.saturating_sub(1))
        .collect();

        if num_pubkeys != 0 {
            pubkeys.push(Pubkey::default());
            index.upsert(
                root_slot,
                root_slot,
                &Pubkey::default(),
                true,
                &mut ReclaimsSlotList::new(),
                UPSERT_RECLAIM_TEST_DEFAULT,
            );
        }

        (index, pubkeys)
    }

    fn run_test_scan_accounts(num_pubkeys: usize) {
        let (index, _) = setup_accounts_index_keys(num_pubkeys);

        let mut scanned_keys = HashSet::new();
        index.scan_accounts(
            &Ancestors::default(),
            0,
            |pubkey, _index| {
                scanned_keys.insert(*pubkey);
            },
            || false,
        );
        assert_eq!(scanned_keys.len(), num_pubkeys);
    }

    #[test]
    fn test_scan_accounts() {
        run_test_scan_accounts(0);
        run_test_scan_accounts(1);
        run_test_scan_accounts(9_999);
        run_test_scan_accounts(10_000);
        run_test_scan_accounts(10_001)
    }

    #[test]
    fn test_insert_with_root() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, true, &mut gc, UPSERT_RECLAIM_TEST_DEFAULT);
        assert!(gc.is_empty());

        let ancestors = Ancestors::from(vec![0]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 0);
                assert!(slot_list_item.info());
            })
            .unwrap();
    }

    #[test]
    fn test_update_last_wins() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let ancestors = Ancestors::from(vec![0]);
        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, 1, &mut gc, UPSERT_RECLAIM_TEST_DEFAULT);
        assert!(gc.is_empty());
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 0);
                assert_eq!(slot_list_item.info(), 1);
            })
            .unwrap();

        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, 0, &mut gc, UPSERT_RECLAIM_TEST_DEFAULT);
        assert_eq!(gc, ReclaimsSlotList::from([(0, 1)]));
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 0);
                assert_eq!(slot_list_item.info(), 0);
            })
            .unwrap();
    }

    #[test]
    fn test_update_new_slot() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let ancestors = Ancestors::from(vec![0]);
        let mut gc = ReclaimsSlotList::new();
        index.upsert(0, 0, &key, true, &mut gc, UpsertReclaim::IgnoreReclaims);
        assert!(gc.is_empty());
        index.upsert(1, 1, &key, false, &mut gc, UpsertReclaim::IgnoreReclaims);
        assert!(gc.is_empty());
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 0);
                assert!(slot_list_item.info());
            })
            .unwrap();
        let ancestors = Ancestors::from(vec![1]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 1);
                assert!(!slot_list_item.info());
            })
            .unwrap();
    }

    #[test]
    fn test_update_gc_purged_slot() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        let max_root = 3;
        index.upsert(0, 0, &key, true, &mut gc, UpsertReclaim::IgnoreReclaims);
        assert!(gc.is_empty());
        index.upsert(1, 1, &key, false, &mut gc, UpsertReclaim::IgnoreReclaims);
        index.upsert(2, 2, &key, true, &mut gc, UpsertReclaim::IgnoreReclaims);
        index.upsert(3, 3, &key, true, &mut gc, UpsertReclaim::IgnoreReclaims);
        index.upsert(4, 4, &key, true, &mut gc, UpsertReclaim::IgnoreReclaims);

        // Updating index should not purge older roots, only purges
        // previous updates within the same slot
        assert_eq!(gc, ReclaimsSlotList::new());
        let ancestors = Ancestors::from(vec![max_root]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), 3);
                assert!(slot_list_item.info());
            })
            .unwrap();

        let mut num = 0;
        let mut found_key = false;
        index.scan_accounts(
            &Ancestors::default(),
            max_root,
            |pubkey, index| {
                if pubkey == &key {
                    found_key = true;
                    assert_eq!((index.info(), index.slot()), (true, 3));
                };
                num += 1
            },
            || false,
        );
        assert_eq!(num, 1);
        assert!(found_key);
    }

    #[test]
    fn test_upsert_reclaims() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let mut reclaims = ReclaimsSlotList::new();

        index.upsert(0, 0, &key, 0, &mut reclaims, UPSERT_RECLAIM_TEST_DEFAULT);
        // Cached item should not be reclaimed
        assert!(reclaims.is_empty());

        // Slot list should only have a single entry
        assert_eq!(index.slot_list_len(&key), 1);

        index.upsert(0, 0, &key, 0, &mut reclaims, UPSERT_RECLAIM_TEST_DEFAULT);

        // Uncached item should be returned as reclaim
        assert!(!reclaims.is_empty());

        // Slot list should only have a single entry
        assert_eq!(index.slot_list_len(&key), 1);
    }

    #[test]
    fn test_replace_same_slot() {
        // When new_slot == old_slot, replace acts as an in-place update of the account_info.
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();

        let slot = 5;
        index.upsert(
            slot,
            slot,
            &key,
            100,
            &mut gc,
            UpsertReclaim::IgnoreReclaims,
        );
        assert_eq!(index.slot_list_len(&key), 1);

        let account_info = 200;

        index.replace(slot, slot, &key, account_info);

        // Slot list now holds the new account_info at the same slot.
        let slot_list = index.get_and_then(&key, |entry| {
            (false, entry.unwrap().slot_list_read_lock().clone_list())
        });
        assert_eq!(slot_list, SlotList::from([(slot, account_info)]));
        // Replace doesn't change the slot list length.
        assert_eq!(index.slot_list_len(&key), 1);
    }

    #[test]
    fn test_replace_moves_entry_to_new_slot() {
        // Replace finds the entry at old_slot, swaps it out for one at new_slot.
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();

        let old_slot = 5;
        let new_slot = 10;
        let account_info = 200;
        index.upsert(
            old_slot,
            old_slot,
            &key,
            100,
            &mut gc,
            UpsertReclaim::IgnoreReclaims,
        );
        assert_eq!(index.slot_list_len(&key), 1);

        index.replace(new_slot, old_slot, &key, account_info);

        let slot_list = index.get_and_then(&key, |entry| {
            (false, entry.unwrap().slot_list_read_lock().clone_list())
        });
        assert_eq!(slot_list, SlotList::from([(new_slot, account_info)]));
        // Moving an entry between slots must not change the slot list length.
        assert_eq!(index.slot_list_len(&key), 1);
    }

    #[test]
    #[should_panic(expected = "Expected to find a slot to replace in the slot list")]
    fn test_replace_missing_old_slot_panics() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();

        index.upsert(5, 5, &key, 100, &mut gc, UpsertReclaim::IgnoreReclaims);
        // No entry at slot 99 — replace must panic rather than silently appending.
        index.replace(10, 99, &key, 200);
    }

    #[test]
    fn test_latest_slot() {
        let slot_slice = vec![(0, true), (5, true), (3, true), (7, true)];
        let index = AccountsIndex::<bool, bool>::default_for_tests();

        // No ancestors: every slot is a root, so return the newest slot (7)
        assert_eq!(index.latest_slot(None, &slot_slice, None).unwrap(), 3);

        // Given a max_root, should return the newest slot <= max_root (5)
        assert_eq!(index.latest_slot(None, &slot_slice, Some(5)).unwrap(), 1);

        // Given a max_root between slots, should return the newest slot <= max_root (3)
        assert_eq!(index.latest_slot(None, &slot_slice, Some(4)).unwrap(), 2);

        // Given a max_root, should filter out roots < max_root, but specified
        // ancestors should not be affected
        let ancestors = Ancestors::from(vec![3, 7]);
        assert_eq!(
            index
                .latest_slot(Some(&ancestors), &slot_slice, Some(4))
                .unwrap(),
            3
        );
        assert_eq!(
            index
                .latest_slot(Some(&ancestors), &slot_slice, Some(7))
                .unwrap(),
            3
        );

        // Given no max_root, should just return the greatest ancestor or root
        assert_eq!(
            index
                .latest_slot(Some(&ancestors), &slot_slice, None)
                .unwrap(),
            3
        );

        // Given ancestors that are *older* than the newest root, should still return ancestors
        let ancestors = Ancestors::from(vec![3]);
        assert_eq!(
            index
                .latest_slot(Some(&ancestors), &slot_slice, None)
                .unwrap(),
            2
        );
    }

    #[test]
    fn test_if_newest_and_then_newest_slot() {
        let key = Pubkey::new_unique();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        index.upsert_simple_test(&key, 1, true);
        index.upsert_simple_test(&key, 2, true);

        // slot 2 is the newest version, so `f` runs
        let mut called = false;
        let result = index.if_newest_and_then(&key, 2, || {
            called = true;
            42
        });
        assert_eq!(result, Some(42));
        assert!(called);
    }

    #[test]
    fn test_if_newest_and_then_older_slot() {
        let key = Pubkey::new_unique();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        index.upsert_simple_test(&key, 1, true);
        index.upsert_simple_test(&key, 2, true);

        // slot 1 is older than slot 2, so `f` does not run
        let mut called = false;
        let result = index.if_newest_and_then(&key, 1, || {
            called = true;
            42
        });
        assert_eq!(result, None);
        assert!(!called);
    }

    #[test]
    fn test_if_newest_and_then_absent_pubkey() {
        let key = Pubkey::new_unique();
        let index = AccountsIndex::<bool, bool>::default_for_tests();

        // `key` is not in the index, so `f` does not run
        let mut called = false;
        let result = index.if_newest_and_then(&key, 1, || {
            called = true;
            42
        });
        assert_eq!(result, None);
        assert!(!called);
    }

    #[test]
    fn test_reclaim_older_items_in_slot_list() {
        let key = solana_pubkey::new_rand();
        let index = AccountsIndex::<u64, u64>::default_for_tests();
        let mut gc = ReclaimsSlotList::new();
        let reclaim_slot = 5;
        let account_value = 50;

        // Insert multiple older items into the slot list
        for slot in 0..reclaim_slot {
            index.upsert(
                slot,
                slot,
                &key,
                slot,
                &mut gc,
                UpsertReclaim::IgnoreReclaims,
            );
        }
        assert_eq!(index.slot_list_len(&key), reclaim_slot as usize);

        // Insert an item newer than the one that we will reclaim old slots on
        index.upsert(
            reclaim_slot + 1,
            reclaim_slot + 1,
            &key,
            account_value + 1,
            &mut gc,
            UpsertReclaim::IgnoreReclaims,
        );
        assert_eq!(index.slot_list_len(&key), (reclaim_slot + 1) as usize);

        // Reclaim all older slots
        index.upsert(
            reclaim_slot,
            reclaim_slot,
            &key,
            account_value,
            &mut gc,
            UpsertReclaim::ReclaimOldSlots,
        );

        // Verify that older items are reclaimed
        assert_eq!(gc.len(), reclaim_slot as usize);
        for (slot, value) in gc.iter() {
            assert!(*slot < reclaim_slot);
            assert_eq!(*value, *slot);
        }

        // Verify that the item added is in in the slot list
        let ancestors = Ancestors::from(vec![reclaim_slot]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), reclaim_slot);
                assert_eq!(slot_list_item.info(), account_value);
            })
            .unwrap();

        // Verify that the newer item remains in the slot list
        let ancestors = Ancestors::from(vec![reclaim_slot + 1]);
        index
            .get_with_and_then(&key, &ancestors, false, |slot_list_item| {
                assert_eq!(slot_list_item.slot(), reclaim_slot + 1);
                assert_eq!(slot_list_item.info(), account_value + 1);
            })
            .unwrap();
    }

    #[test]
    fn test_purge_older_root_entries() {
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let entry = AccountMapEntry::new(
            SlotList::from_iter([(1, true), (2, true), (5, true), (9, true)]),
            AccountMapEntryMeta::default(),
        );
        let mut slot_list = entry.slot_list_write_lock();
        let mut reclaims = ReclaimsWithNewestSlot::new();

        // No max clean root: keep the newest slot (9), reclaim everything older.
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, Slot::MAX));
        assert_eq!(
            reclaims,
            ReclaimsWithNewestSlot::from([((1, true), 9), ((2, true), 9), ((5, true), 9)])
        );
        assert_eq!(slot_list.clone_list(), SlotList::from_iter([(9, true)]));

        // Pass a max root >= than any root in the slot list, should not affect
        // outcome
        slot_list.assign([(1, true), (2, true), (5, true), (9, true)]);
        reclaims = ReclaimsWithNewestSlot::new();
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, 6));
        assert_eq!(
            reclaims,
            ReclaimsWithNewestSlot::from([((1, true), 5), ((2, true), 5)])
        );
        assert_eq!(
            slot_list.clone_list(),
            SlotList::from_iter([(5, true), (9, true)])
        );

        // Pass a max root, earlier slots should be reclaimed
        slot_list.assign([(1, true), (2, true), (5, true), (9, true)]);
        reclaims = ReclaimsWithNewestSlot::new();
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, 5));
        assert_eq!(
            reclaims,
            ReclaimsWithNewestSlot::from([((1, true), 5), ((2, true), 5)])
        );
        assert_eq!(
            slot_list.clone_list(),
            SlotList::from_iter([(5, true), (9, true)])
        );

        // Max clean root 2: newest slot <= 2 is 2, so only slot 1 is older and reclaimed.
        slot_list.assign([(1, true), (2, true), (5, true), (9, true)]);
        reclaims = ReclaimsWithNewestSlot::new();
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, 2));
        assert_eq!(reclaims, ReclaimsWithNewestSlot::from([((1, true), 2)]));
        assert_eq!(
            slot_list.clone_list(),
            SlotList::from_iter([(2, true), (5, true), (9, true)])
        );

        // Max clean root 1: newest slot <= 1 is 1 and nothing is older, so nothing
        // is reclaimed.
        slot_list.assign([(1, true), (2, true), (5, true), (9, true)]);
        reclaims = ReclaimsWithNewestSlot::new();
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, 1));
        assert!(reclaims.is_empty());
        assert_eq!(
            slot_list.clone_list(),
            SlotList::from_iter([(1, true), (2, true), (5, true), (9, true)])
        );

        // Pass a max root that doesn't exist in the list but is greater than
        // some of the roots in the list, shouldn't return those smaller roots
        slot_list.assign([(1, true), (2, true), (5, true), (9, true)]);
        reclaims = ReclaimsWithNewestSlot::new();
        assert!(!index.purge_older_root_entries(&mut slot_list, &mut reclaims, 7));
        assert_eq!(
            reclaims,
            ReclaimsWithNewestSlot::from([((1, true), 5), ((2, true), 5)])
        );
        assert_eq!(
            slot_list.clone_list(),
            SlotList::from_iter([(5, true), (9, true)])
        );
    }

    impl IndexValue for bool {}
    impl IndexValue for u64 {}
    impl DiskIndexValue for bool {}
    impl DiskIndexValue for u64 {}

    impl IsZeroLamport for bool {
        fn is_zero_lamport(&self) -> bool {
            false
        }
    }

    impl IsZeroLamport for u64 {
        fn is_zero_lamport(&self) -> bool {
            false
        }
    }

    impl<T: IndexValue> AccountsIndex<T, T> {
        fn upsert_simple_test(&self, key: &Pubkey, slot: Slot, value: T) {
            let mut gc = ReclaimsSlotList::new();

            // It is invalid to reclaim older slots if the slot being upserted
            // is unrooted
            let reclaim_method = UpsertReclaim::IgnoreReclaims;

            self.upsert(slot, slot, key, value, &mut gc, reclaim_method);
            assert!(gc.is_empty());
        }
    }

    #[test]
    fn test_clean_rooted_entries_return() {
        let value = true;
        let key = solana_pubkey::new_rand();
        let key_unknown = solana_pubkey::new_rand();
        let index = AccountsIndex::<bool, bool>::default_for_tests();
        let slot1 = 1;
        let slot2 = 2;

        let mut gc = ReclaimsWithNewestSlot::new();
        // an unknown key has no index entry, so nothing is removed
        assert!(!index.clean_rooted_entries(&key_unknown, &mut gc, Slot::MAX));

        index.upsert_simple_test(&key, slot1, value);

        assert!(!index.clean_rooted_entries(&key, &mut gc, slot2));
        index.upsert_simple_test(&key, slot2, value);

        index.get_and_then(&key, |entry| {
            let account_map_entry = entry.unwrap();
            let slot_list = account_map_entry.slot_list_read_lock();
            assert_eq!(2, slot_list.len());
            assert_eq!(&[(slot1, value), (slot2, value)], slot_list.as_ref());
            (false, ())
        });
        assert!(!index.clean_rooted_entries(&key, &mut gc, slot1));
        assert_eq!(
            2,
            index.get_and_then(&key, |entry| (
                false,
                entry.unwrap().slot_list_lock_read_len()
            ))
        );

        assert!(gc.is_empty());
        assert!(!index.clean_rooted_entries(&key, &mut gc, slot2));
        // The slot1 entry was reclaimed, updated by the surviving slot2 entry
        assert_eq!(gc, ReclaimsWithNewestSlot::from([((slot1, value), slot2)]));
        // The slot1 entry was removed at reclaim, leaving only the slot2 entry in the slot list
        assert_eq!(index.slot_list_len(&key), 1);
    }
}
