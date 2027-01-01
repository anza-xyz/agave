use {
    crate::{
        account_storage_reader::SlotCacheReader, accounts_db::AccountsFileId, ancestors::Ancestors,
        bank_id::BankId,
    },
    dashmap::{
        DashMap,
        mapref::{entry::Entry, multiple::RefMulti},
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    std::{
        collections::BTreeMap,
        ops::Deref,
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    },
};

/// Tracks the maximum flushed root slot.
///
/// Internally stores `slot + 1` so that the default value of `0` naturally
/// represents "no flushed roots".
#[derive(Debug, Default)]
struct MaxFlushedRoot(AtomicU64);

impl MaxFlushedRoot {
    /// Returns the current max flushed root, or `None` if no root has been flushed.
    fn get(&self) -> Option<Slot> {
        self.0.load(Ordering::Acquire).checked_sub(1)
    }

    /// Atomically update to the maximum of the current value and `slot`.
    /// Stores `slot + 1` internally so 0 can represent no slots flushed
    /// Note: Will overflow at u64::MAX, but realistically should never get that high
    fn fetch_max(&self, slot: Slot) {
        self.0.fetch_max(slot + 1, Ordering::Release);
    }
}

#[derive(Debug)]
pub struct SlotCache {
    slot: Slot,
    cache: DashMap<Pubkey, Arc<AccountSharedData>, ahash::RandomState>,
    same_account_writes: AtomicU64,
    same_account_writes_size: AtomicU64,
    unique_account_writes_size: AtomicU64,
    slot_footprint: SlotFootprint,
    total_footprint: Arc<TotalFootprint>,
    is_frozen: AtomicBool,
    /// The number of accounts stored in `cache` (just this slot)
    accounts_count: AtomicU64,
    /// The number of accounts stored in the whole AccountsCache
    total_accounts_count: Arc<AtomicU64>,
}

impl Drop for SlotCache {
    fn drop(&mut self) {
        let slot_bytes = *self.slot_footprint.bytes.get_mut();
        if *self.slot_footprint.is_rooted.get_mut() {
            self.total_footprint
                .rooted_bytes
                .fetch_sub(slot_bytes, Ordering::Relaxed);
        }
        if *self.slot_footprint.is_snapshot.get_mut() {
            self.total_footprint
                .snapshot_bytes
                .fetch_sub(slot_bytes, Ordering::Relaxed);
        }
        // broader cache no longer holds our size/counts in memory
        self.total_footprint
            .total_bytes
            .fetch_sub(slot_bytes, Ordering::Relaxed);
        self.total_accounts_count
            .fetch_sub(*self.accounts_count.get_mut(), Ordering::Relaxed);
    }
}

impl SlotCache {
    pub fn len(&self) -> usize {
        self.accounts_count.load(Ordering::Acquire) as usize
    }

    pub fn report_slot_store_metrics(&self) {
        datapoint_info!(
            "slot_repeated_writes",
            (
                "same_account_writes",
                self.same_account_writes.load(Ordering::Relaxed),
                i64
            ),
            (
                "same_account_writes_size",
                self.same_account_writes_size.load(Ordering::Relaxed),
                i64
            ),
            (
                "unique_account_writes_size",
                self.unique_account_writes_size.load(Ordering::Relaxed),
                i64
            ),
            (
                "footprint",
                self.slot_footprint.bytes.load(Ordering::Relaxed),
                i64
            ),
            (
                "accounts_count",
                self.accounts_count.load(Ordering::Relaxed),
                i64
            )
        );
    }

    /// Insert an account into this slot's cache
    ///
    /// Returns the cached account and whether this was a new unique key for this slot
    fn insert(
        &self,
        pubkey: &Pubkey,
        account: AccountSharedData,
    ) -> (Arc<AccountSharedData>, bool) {
        let new_elem_size = elem_size(&account) as u64;
        let data_len = account.data().len() as u64;
        let item = Arc::new(account);
        let (is_new_key, old_elem_size) = match self.cache.entry(*pubkey) {
            Entry::Occupied(mut entry) => {
                let old = entry.insert(Arc::clone(&item));
                (false, elem_size(&old) as u64)
            }
            Entry::Vacant(entry) => {
                entry.insert(Arc::clone(&item));
                (true, 0)
            }
        };
        if is_new_key {
            self.unique_account_writes_size
                .fetch_add(data_len, Ordering::Relaxed);
            self.accounts_count.fetch_add(1, Ordering::Release);
            self.total_accounts_count.fetch_add(1, Ordering::Relaxed);
        } else {
            self.same_account_writes.fetch_add(1, Ordering::Relaxed);
            self.same_account_writes_size
                .fetch_add(data_len, Ordering::Relaxed);
        }
        self.update_footprint(old_elem_size, new_elem_size);
        (item, is_new_key)
    }

    fn update_footprint(&self, old: u64, new: u64) {
        if new != old {
            // wrapping sub + wrapping fetch_add handles both increase and decrease
            let delta = new.wrapping_sub(old);
            self.slot_footprint
                .bytes
                .fetch_add(delta, Ordering::Relaxed);
            self.total_footprint
                .total_bytes
                .fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn get_cloned(&self, pubkey: &Pubkey) -> Option<Arc<AccountSharedData>> {
        self.cache
            .get(pubkey)
            .map(|account_ref| account_ref.value().clone())
    }

    pub fn slot(&self) -> Slot {
        self.slot
    }

    pub fn mark_slot_frozen(&self) {
        self.is_frozen.store(true, Ordering::Release);
    }

    pub fn is_frozen(&self) -> bool {
        self.is_frozen.load(Ordering::Acquire)
    }

    pub fn total_bytes(&self) -> u64 {
        self.unique_account_writes_size.load(Ordering::Relaxed)
            + self.same_account_writes_size.load(Ordering::Relaxed)
    }

    /// Yields the accounts whose pubkeys are not in `newer_pubkeys`, adding them to it. Called on
    /// roots newest first with the same set, this yields only the newest version of each account.
    pub(crate) fn iter_newest<'a>(
        &'a self,
        newer_pubkeys: &'a mut ahash::HashSet<Pubkey>,
    ) -> impl Iterator<Item = RefMulti<'a, Pubkey, Arc<AccountSharedData>>> + 'a {
        self.cache
            .iter()
            .filter(move |entry| newer_pubkeys.insert(*entry.key()))
    }
}

impl Deref for SlotCache {
    type Target = DashMap<Pubkey, Arc<AccountSharedData>, ahash::RandomState>;
    fn deref(&self) -> &Self::Target {
        &self.cache
    }
}

/// Maps each pubkey to (max_bank_id, ref_count) where max_bank_id is the highest bank id that has
/// written the pubkey into the cache, and ref_count is the number of SlotCache entries that
/// currently hold the pubkey. max_bank_id may be stale after a removal; callers must handle a
/// look-up miss on max_bank_id by falling back to scanning all slots in the cache (see load_latest)
#[derive(Debug, Default)]
struct AccountsCacheIndex {
    entries: DashMap<Pubkey, (BankId, u32), ahash::RandomState>,
    // The number of unique pubkeys in the index, for reporting purposes. This is to avoid having to
    // lock each shard of the entries dashmap to count unique keys on demand
    num_unique_pubkeys: AtomicU64,
}

impl AccountsCacheIndex {
    /// Inserts an entry into the index. If the entry is already present, increase the ref count
    fn insert(&self, pubkey: &Pubkey, bank_id: BankId) {
        self.entries
            .entry(*pubkey)
            .and_modify(|(stored_bank_id, ref_count)| {
                *stored_bank_id = bank_id.max(*stored_bank_id);
                *ref_count += 1;
            })
            .or_insert_with(|| {
                self.num_unique_pubkeys.fetch_add(1, Ordering::Relaxed);
                (bank_id, 1)
            });
    }

    /// Decrement the reference count for each pubkey in `pubkeys`. Removes an entry entirely if
    /// the count reaches zero. `max_bank_id` is not updated; it will become stale if the removed
    /// bank is the highest. Returns a vec of pubkeys removed from the index.
    fn remove(&self, pubkeys: impl IntoIterator<Item = Pubkey>) -> Vec<Pubkey> {
        let mut removed_pubkeys = Vec::new();
        for pubkey in pubkeys {
            let Entry::Occupied(mut occupied_entry) = self.entries.entry(pubkey) else {
                // If this has happened the index is corrupted
                panic!("pubkey {pubkey} not found in cache index during remove");
            };
            let (_, ref_count) = occupied_entry.get_mut();
            *ref_count -= 1;
            if *ref_count == 0 {
                occupied_entry.remove_entry();
                self.num_unique_pubkeys.fetch_sub(1, Ordering::Relaxed);
                removed_pubkeys.push(pubkey);
            }
        }
        removed_pubkeys
    }

    /// Returns the highest bank id that stored `pubkey` in the cache, or `None` if the pubkey is
    /// not present in the cache. That bank's slot cache may since have been flushed or purged, so
    /// this is only an upper bound on the banks whose slot caches hold `pubkey`
    fn max_bank_id_for_pubkey(&self, pubkey: &Pubkey) -> Option<BankId> {
        self.entries.get(pubkey).map(|entry| entry.0)
    }
}

#[derive(Debug, Default)]
pub struct AccountsCache {
    cache: DashMap<BankId, Arc<SlotCache>, ahash::RandomState>,
    // Index to find which banks a pubkey is stored in, to speed up lookups in load_latest
    index: AccountsCacheIndex,
    // Rooted banks that still have accounts in the write cache, and the slot each stored at. A
    // bank enters via `add_root` if it has a slot cache, and is dropped by `remove_bank` when its
    // slot cache is flushed. Roots form one chain, so bank id order is slot order.
    unflushed_roots: RwLock<BTreeMap<BankId, Slot>>,
    max_flushed_root: MaxFlushedRoot,
    total_footprint: Arc<TotalFootprint>,
    /// The number of accounts stored in the whole AccountsCache
    total_accounts_count: Arc<AtomicU64>,
}

impl AccountsCache {
    pub fn new_inner(&self, slot: Slot) -> Arc<SlotCache> {
        Arc::new(SlotCache {
            slot,
            cache: DashMap::default(),
            same_account_writes: AtomicU64::default(),
            same_account_writes_size: AtomicU64::default(),
            unique_account_writes_size: AtomicU64::default(),
            slot_footprint: SlotFootprint::default(),
            total_footprint: Arc::clone(&self.total_footprint),
            is_frozen: AtomicBool::default(),
            accounts_count: AtomicU64::new(0),
            total_accounts_count: Arc::clone(&self.total_accounts_count),
        })
    }

    /// Returns a new slot cache holding the accounts of `slot_cache` whose pubkeys are not in
    /// `newer_pubkeys`, adding them to it. Called on roots newest first with the same set, this
    /// holds only the newest version of each account. The new slot cache is not added to the
    /// cache, but its accounts count towards the cache's size, as held by a snapshot, until it is
    /// dropped.
    pub(crate) fn new_deduped(
        &self,
        slot_cache: &SlotCache,
        newer_pubkeys: &mut ahash::HashSet<Pubkey>,
    ) -> Arc<SlotCache> {
        let deduped = self.new_inner(slot_cache.slot());
        for entry in slot_cache.iter_newest(newer_pubkeys) {
            deduped.insert(entry.key(), AccountSharedData::clone(entry.value()));
        }
        deduped.mark_slot_frozen();
        deduped
            .slot_footprint
            .is_snapshot
            .store(true, Ordering::Relaxed);
        let slot_bytes = deduped.slot_footprint.bytes.load(Ordering::Relaxed);
        self.total_footprint
            .snapshot_bytes
            .fetch_add(slot_bytes, Ordering::Relaxed);
        deduped
    }

    pub fn size(&self) -> u64 {
        self.total_footprint()
    }

    fn total_footprint(&self) -> u64 {
        self.total_footprint.total_bytes.load(Ordering::Relaxed)
    }

    fn rooted_footprint(&self) -> u64 {
        self.total_footprint.rooted_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn snapshot_footprint(&self) -> u64 {
        self.total_footprint.snapshot_bytes.load(Ordering::Relaxed)
    }

    pub fn report_size(&self) {
        let total_footprint = self.total_footprint();
        let rooted_footprint = self.rooted_footprint();
        let snapshot_footprint = self.snapshot_footprint();
        let unrooted_footprint = total_footprint
            .saturating_sub(rooted_footprint)
            .saturating_sub(snapshot_footprint);
        datapoint_info!(
            "accounts_cache_size",
            ("num_roots", self.unflushed_roots.read().unwrap().len(), i64),
            ("num_slots", self.cache.len(), i64),
            ("total_footprint", total_footprint, i64),
            ("rooted_footprint", rooted_footprint, i64),
            ("unrooted_footprint", unrooted_footprint, i64),
            ("snapshot_footprint", snapshot_footprint, i64),
            (
                "total_accounts_count",
                self.total_accounts_count.load(Ordering::Relaxed),
                i64
            ),
            (
                "num_unique_pubkeys",
                self.index.num_unique_pubkeys.load(Ordering::Relaxed),
                i64
            ),
        );
    }

    pub fn store(
        &self,
        slot: Slot,
        bank_id: BankId,
        pubkey: &Pubkey,
        account: AccountSharedData,
    ) -> Arc<AccountSharedData> {
        let slot_cache = self.bank_cache(bank_id).unwrap_or_else(|| {
            // DashMap entry.or_insert() returns a RefMut, essentially a write lock,
            // which is dropped after this block ends, minimizing time held by the lock.
            // However, we still want to persist the reference to the `SlotStores` behind
            // the lock, hence we clone it out, (`SlotStores` is an Arc so is cheap to clone).
            self.cache
                .entry(bank_id)
                .or_insert_with(|| self.new_inner(slot))
                .clone()
        });
        debug_assert_eq!(slot_cache.slot, slot, "{bank_id:?} stores at another slot");

        let (item, is_new_key) = slot_cache.insert(pubkey, account);
        if is_new_key {
            // Only update the index when the pubkey is new to this slot. Overwrites within the
            // same slot (is_new_key = false) cannot update the index because the ref count was
            // already incremented when the pubkey was first stored in this slot
            self.index.insert(pubkey, bank_id);
        }
        item
    }

    /// Returns `pubkey`'s account from `bank_id`'s cache, and the slot it was stored at
    pub fn load(&self, bank_id: BankId, pubkey: &Pubkey) -> Option<(Arc<AccountSharedData>, Slot)> {
        let slot_cache = self.bank_cache(bank_id)?;
        let account = slot_cache.get_cloned(pubkey)?;
        Some((account, slot_cache.slot))
    }

    /// Removes `bank_id`'s cache and returns the set of pubkeys removed from the index.
    #[must_use]
    pub fn remove_bank(&self, bank_id: BankId) -> Option<Vec<Pubkey>> {
        let slot_cache = {
            // Held across the cache removal so a concurrent `add_root` can't re-track this bank
            let mut unflushed_roots = self.unflushed_roots.write().unwrap();
            // If this bank was a root, it has now left the cache, so stop tracking it as unflushed.
            unflushed_roots.remove(&bank_id);
            self.cache
                .remove(&bank_id)
                .map(|(_, slot_cache)| slot_cache)?
        };

        Some(self.index.remove(slot_cache.iter().map(|item| *item.key())))
    }

    /// Finds the newest write-cache entry for `pubkey` visible from `ancestors`. Searches
    /// ancestors first (highest to lowest), then roots (highest to lowest). Ancestors are
    /// checked exhaustively before roots, so a lower-slot ancestor wins over a higher-slot
    /// root. Returns the account and its slot, or `None` if not found.
    pub fn load_latest(
        &self,
        pubkey: &Pubkey,
        ancestors: &Ancestors,
    ) -> Option<(Arc<AccountSharedData>, Slot)> {
        // Exit early if the pubkey isn't in the cache
        let index_max_bank_id = self.index.max_bank_id_for_pubkey(pubkey)?;

        // Ancestors take priority over roots regardless of slot. Walk them in descending order,
        // skipping those above the newest cached version, and return the first (highest) that has it.
        for bank_id in ancestors
            .iter_bank_ids()
            .rev()
            .skip_while(|bank_id| *bank_id > index_max_bank_id)
        {
            if let Some(found) = self.load(bank_id, pubkey) {
                return Some(found);
            }
        }

        // If the slot is not found in the ancestors fall back to searching roots.
        // Bound the search to the oldest ancestor so that roots beyond the querying
        // bank's ancestor chain are not visible. Using the oldest is more correct than
        // the newest because a root between them that is not an ancestor belongs to a
        // different fork and should not be returned.
        let max_root_bank_id = ancestors
            .iter_bank_ids()
            .next()
            .map_or(index_max_bank_id, |bank_id| bank_id.min(index_max_bank_id));

        let r_unflushed_roots = self.unflushed_roots.read().unwrap();
        for &bank_id in r_unflushed_roots
            .range(..=max_root_bank_id)
            .rev()
            .map(|(bank_id, _slot)| bank_id)
        {
            if let Some(found) = self.load(bank_id, pubkey) {
                return Some(found);
            }
        }
        drop(r_unflushed_roots);

        // Found nothing, the version of the account in the cache must be on a different fork
        None
    }

    /// Returns `bank_id`'s cache
    pub fn bank_cache(&self, bank_id: BankId) -> Option<Arc<SlotCache>> {
        self.cache
            .get(&bank_id)
            .map(|result| result.value().clone())
    }

    /// A root without a slot cache is not tracked; nothing stores into a slot once it is rooted
    pub fn add_root(&self, bank_id: BankId) -> Option<Slot> {
        // Held across the lookup so a concurrent `remove_bank` can't leave this root stranded
        let mut unflushed_roots = self.unflushed_roots.write().unwrap();
        if let Some(cache) = self.cache.get(&bank_id) {
            let is_new_root = unflushed_roots.insert(bank_id, cache.slot).is_none();
            if is_new_root {
                cache
                    .slot_footprint
                    .is_rooted
                    .store(true, Ordering::Relaxed);
                let slot_bytes = cache.slot_footprint.bytes.load(Ordering::Relaxed);
                self.total_footprint
                    .rooted_bytes
                    .fetch_add(slot_bytes, Ordering::Relaxed);
            }
            Some(cache.slot)
        } else {
            None
        }
    }

    pub fn num_unflushed_roots(&self) -> usize {
        self.unflushed_roots.read().unwrap().len()
    }

    /// Returns whether `bank_id` is a root that has been added but not yet flushed to storage.
    pub fn contains_unflushed_bank(&self, bank_id: BankId) -> bool {
        self.unflushed_roots.read().unwrap().contains_key(&bank_id)
    }

    /// Returns the unflushed roots up to and including `max_root` (or all roots if `None`), each
    /// with the id of the bank rooted at it. The returned roots remain tracked as unflushed until
    /// `remove_bank` drops each one when its cache is flushed.
    pub fn roots_to_flush(&self, max_root: Option<Slot>) -> BTreeMap<Slot, BankId> {
        // `None` means no upper bound, i.e. every root.
        let max_root = max_root.unwrap_or(Slot::MAX);
        self.unflushed_roots
            .read()
            .unwrap()
            .iter()
            .take_while(|(_bank_id, slot)| **slot <= max_root)
            .map(|(bank_id, slot)| (*slot, *bank_id))
            .collect()
    }

    pub fn contains(&self, bank_id: BankId) -> bool {
        self.cache.contains_key(&bank_id)
    }

    pub fn contains_pubkey(&self, pubkey: &Pubkey) -> bool {
        self.index.entries.contains_key(pubkey)
    }

    /// Returns a vector of all pubkeys currently in the cache index.
    /// In iterator is not returned as the dashmap shards would be readlocked for the duration
    /// of the iterator
    pub(crate) fn cached_pubkeys(&self) -> Vec<Pubkey> {
        self.index
            .entries
            .iter()
            .map(|entry| *entry.key())
            .collect()
    }

    pub fn num_slots(&self) -> usize {
        self.cache.len()
    }

    pub fn fetch_max_flush_root(&self) -> Option<Slot> {
        self.max_flushed_root.get()
    }

    pub fn set_max_flush_root(&self, root: Slot) {
        self.max_flushed_root.fetch_max(root);
    }
}

/// Approximate memory footprint, in bytes, of the whole cache.
#[derive(Debug, Default)]
struct TotalFootprint {
    /// approximate memory footprint, in bytes, across all banks/slots
    total_bytes: AtomicU64,
    /// approximate memory footprint, in bytes, for only *rooted* banks/slots
    rooted_bytes: AtomicU64,
    /// approximate memory footprint, in bytes, for only slot caches held by snapshots
    snapshot_bytes: AtomicU64,
}

/// Approximate memory footprint of this bank/slot, whether it has been rooted, and whether it is
/// held by a snapshot.
#[derive(Debug, Default)]
struct SlotFootprint {
    bytes: AtomicU64,
    is_rooted: AtomicBool,
    is_snapshot: AtomicBool,
}

/// Calculates approximate memory usage of inserting `account` into the cache.
fn elem_size(account: &AccountSharedData) -> usize {
    // element in the map                       40 B
    // ├── key: Pubkey                          32 B
    // └── value: Arc<AccountSharedData> pointer 8 B
    //     │
    //     ▼
    // Arc<AccountSharedData> allocation        80 B
    // ├── Arc strong + weak counters           16 B
    // └── AccountSharedData                    64 B
    //     ├── owner: Pubkey                    32 B
    //     ├── lamports: u64                     8 B
    //     ├── rent_epoch: u64                   8 B
    //     ├── executable: bool                  1 B
    //     ├── padding                           7 B
    //     └── data: Arc<Vec<u8>> pointer        8 B
    //         │
    //         ▼
    // Arc<Vec<u8>> allocation                  40 B
    // ├── Arc strong + weak counters           16 B
    // └── Vec<u8> header                       24 B
    //     ├── length                            8 B
    //     ├── capacity                          8 B
    //     └── buffer pointer                    8 B
    //         │
    //         ▼
    // buffer allocation                 capacity B

    const MAP_KEY: usize = size_of::<Pubkey>();
    const MAP_VALUE: usize = size_of::<Arc<AccountSharedData>>();
    const CACHED_ACCOUNT: usize = size_of::<(usize, usize, AccountSharedData)>();
    const DATA_VEC: usize = size_of::<(usize, usize, Vec<u8>)>();
    const FIXED: usize = MAP_KEY + MAP_VALUE + CACHED_ACCOUNT + DATA_VEC;
    const _: () = assert!(FIXED == 160);

    FIXED + account.capacity()
}

/// The roots that were still in the write cache when a snapshot was taken, held by the snapshot
/// so they do not have to be flushed first. Each is a new slot cache holding only the newest
/// version of each account, the accounts a flush with clean would store, so a flush can free the
/// write cache's slot caches and the versions that were deduped away.
#[derive(Debug, Clone, Default)]
pub struct SnapshotCachedRoots {
    roots: Vec<(AccountsFileId, Arc<SlotCache>)>,
}

impl SnapshotCachedRoots {
    pub(crate) fn new(roots: Vec<(AccountsFileId, Arc<SlotCache>)>) -> Self {
        Self { roots }
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// Returns a reader for each root
    pub fn iter(&self) -> impl Iterator<Item = SlotCacheReader<'_>> {
        self.roots
            .iter()
            .map(|(id, slot_cache)| SlotCacheReader::new(*id, slot_cache))
    }
}

#[cfg(test)]
mod tests {
    use {super::*, test_case::test_case};

    impl AccountsCache {
        // Removes slots less than or equal to `max_root`. Only safe to pass in a rooted slot,
        // otherwise the slot removed could still be undergoing replay!
        pub fn remove_slots_le(&self, max_root: Slot) -> Vec<(Slot, Arc<SlotCache>)> {
            let mut removed_slots = vec![];
            self.cache.retain(|_bank_id, slot_cache| {
                let should_remove = slot_cache.slot <= max_root;
                if should_remove {
                    removed_slots.push((slot_cache.slot, slot_cache.clone()))
                }
                !should_remove
            });
            removed_slots
        }
    }

    #[test]
    fn test_remove_slots_le() {
        let cache = AccountsCache::default();
        // Cache is empty, should return nothing
        assert!(cache.remove_slots_le(1).is_empty());
        let inserted_slot = 0;
        cache.store(
            inserted_slot,
            BankId::new(inserted_slot),
            &Pubkey::new_unique(),
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        // If the cache is told the size limit is 0, it should return the one slot
        let removed = cache.remove_slots_le(0);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, inserted_slot);
    }

    #[test]
    fn test_slot_cache_len_tracks_unique_accounts() {
        let cache = AccountsCache::default();
        let slot = 0;
        let pubkey = Pubkey::new_unique();
        let other_pubkey = Pubkey::new_unique();

        cache.store(
            slot,
            BankId::new(slot),
            &pubkey,
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        let slot_cache = cache.bank_cache(BankId::new(slot)).unwrap();
        assert_eq!(slot_cache.len(), 1);

        cache.store(
            slot,
            BankId::new(slot),
            &pubkey,
            AccountSharedData::empty(2, &Pubkey::default()),
        );
        assert_eq!(slot_cache.len(), 1);

        cache.store(
            slot,
            BankId::new(slot),
            &other_pubkey,
            AccountSharedData::empty(3, &Pubkey::default()),
        );
        assert_eq!(slot_cache.len(), 2);
    }

    #[test]
    fn test_max_flushed_root_fetch_max() {
        let root = MaxFlushedRoot::default();
        assert_eq!(root.get(), None);

        root.fetch_max(0);
        assert_eq!(root.get(), Some(0));

        // first real slot replaces sentinel
        root.fetch_max(10);
        assert_eq!(root.get(), Some(10));

        // larger slot wins
        root.fetch_max(20);
        assert_eq!(root.get(), Some(20));

        // smaller and equal slots are ignored
        root.fetch_max(5);
        assert_eq!(root.get(), Some(20));
        root.fetch_max(20);
        assert_eq!(root.get(), Some(20));
    }

    #[test]
    fn test_cache_index_insert_and_max_bank_id() {
        let index = AccountsCacheIndex::default();
        let pubkey = Pubkey::new_unique();

        // Initially empty
        assert!(index.max_bank_id_for_pubkey(&pubkey).is_none());

        // Insert from bank 5
        index.insert(&pubkey, BankId::new(5));
        assert_eq!(index.max_bank_id_for_pubkey(&pubkey), Some(BankId::new(5)));

        // Insert same pubkey from a higher bank id updates max_bank_id
        index.insert(&pubkey, BankId::new(10));
        assert_eq!(index.max_bank_id_for_pubkey(&pubkey), Some(BankId::new(10)));

        // Insert same pubkey from a lower bank id does not decrease max_bank_id
        index.insert(&pubkey, BankId::new(3));
        assert_eq!(index.max_bank_id_for_pubkey(&pubkey), Some(BankId::new(10)));
    }

    #[test]
    fn test_cache_index_remove_decrements_count() {
        let cache = AccountsCache::default();
        let pk = Pubkey::new_unique();

        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 0);

        // Store pubkey into 3 different slots
        cache.store(
            1,
            BankId::new(1),
            &pk,
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 1);
        cache.store(
            5,
            BankId::new(5),
            &pk,
            AccountSharedData::empty(5, &Pubkey::default()),
        );
        cache.store(
            3,
            BankId::new(3),
            &pk,
            AccountSharedData::empty(3, &Pubkey::default()),
        );
        // Same pubkey across 3 slots — still only 1 unique pubkey
        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 1);

        // Remove and drop slot 1 — entry should still exist (count goes from 3 to 2)
        let removed = cache.remove_bank(BankId::new(1));
        assert!(removed.is_some());
        drop(removed);
        assert_eq!(
            cache.index.max_bank_id_for_pubkey(&pk),
            Some(BankId::new(5))
        );
        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 1);

        // Remove and drop slot 5 — entry should still exist (count goes from 2 to 1)
        // max_bank_id stays stale at 5 because the index doesn't scan for a new max on removal
        let removed = cache.remove_bank(BankId::new(5));
        assert!(removed.is_some());
        drop(removed);
        assert!(cache.index.max_bank_id_for_pubkey(&pk).is_some());
        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 1);

        // Remove and drop slot 3 — last reference gone, entry removed
        let removed = cache.remove_bank(BankId::new(3));
        assert!(removed.is_some());
        drop(removed);
        assert!(cache.index.max_bank_id_for_pubkey(&pk).is_none());
        assert_eq!(cache.index.num_unique_pubkeys.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_remove_bank_cleans_up_index() {
        let cache = AccountsCache::default();
        let pk1 = Pubkey::new_unique();
        let pk2 = Pubkey::new_unique();

        // pk1 in slots 1 and 3; pk2 only in slot 1
        cache.store(
            1,
            BankId::new(1),
            &pk1,
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        cache.store(
            1,
            BankId::new(1),
            &pk2,
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        cache.store(
            3,
            BankId::new(3),
            &pk1,
            AccountSharedData::empty(1, &Pubkey::default()),
        );

        // Before removal: both pubkeys are in the index
        assert!(cache.index.max_bank_id_for_pubkey(&pk1).is_some());
        assert!(cache.index.max_bank_id_for_pubkey(&pk2).is_some());

        // Remove slot 1 — pk2 should disappear, pk1 still present (in slot 3)
        let pubkeys_removed = cache.remove_bank(BankId::new(1));
        assert_eq!(pubkeys_removed, Some(vec![pk2]));
        assert!(cache.index.max_bank_id_for_pubkey(&pk1).is_some());
        assert!(cache.index.max_bank_id_for_pubkey(&pk2).is_none());

        // Remove slot 3 — pk1 should also disappear
        let pubkeys_removed = cache.remove_bank(BankId::new(3));
        assert_eq!(pubkeys_removed, Some(vec![pk1]));
        assert!(cache.index.max_bank_id_for_pubkey(&pk1).is_none());
    }

    /// Tests that `load_latest` returns the correct slot and account value
    /// given various combinations of ancestor slots and root slots.
    ///
    /// Ancestors always take priority over roots regardless of slot
    // None case
    // `uncached_ancestors` are slots added to the Ancestors set but with no account
    // data stored in the cache. This lets us test root bounding by min_slot
    // without the ancestor path short-circuiting the lookup.
    #[test_case(&[], &[], &[], None; "not ancestor not root")]
    #[test_case(&[10], &[], &[], Some(10); "ancestor only")]
    #[test_case(&[5, 10, 15], &[], &[], Some(15); "highest ancestor returned")]
    #[test_case(&[], &[10, 20], &[], Some(20); "rooted, with no ancestors")]
    #[test_case(&[5], &[20], &[], Some(5); "ancestor wins over higher root")]
    // Root beyond ancestors.min_slot() is excluded; older root still found
    #[test_case(&[], &[5, 11], &[10], Some(5); "root beyond min ancestor excluded")]
    // Root within min_slot bound is still returned
    #[test_case(&[], &[10], &[15], Some(10); "root below min ancestor returned")]
    fn test_load_latest_slot_priority(
        ancestor_slots: &[Slot],
        root_slots: &[Slot],
        uncached_ancestors: &[Slot],
        expected: Option<Slot>,
    ) {
        let cache = AccountsCache::default();
        let pk = Pubkey::new_unique();

        for &slot in ancestor_slots {
            cache.store(
                slot,
                BankId::new(slot),
                &pk,
                AccountSharedData::empty(slot, &Pubkey::default()),
            );
        }
        for &slot in root_slots {
            cache.store(
                slot,
                BankId::new(slot),
                &pk,
                AccountSharedData::empty(slot, &Pubkey::default()),
            );
            cache.add_root(BankId::new(slot));
        }

        let mut all_ancestors: Vec<Slot> = ancestor_slots.to_vec();
        all_ancestors.extend_from_slice(uncached_ancestors);
        let ancestors = Ancestors::from(all_ancestors);
        let result = cache.load_latest(&pk, &ancestors).map(|(account, slot)| {
            assert_eq!(account.lamports(), slot);
            slot
        });
        assert_eq!(result, expected);
    }

    #[test]
    fn test_load_latest_ignores_non_ancestor_non_root_slot() {
        let cache = AccountsCache::default();
        let pk = Pubkey::new_unique();

        // Store an account at slot 10, but don't add it as an ancestor or root.
        cache.store(
            10,
            BankId::new(10),
            &pk,
            AccountSharedData::empty(10, &Pubkey::default()),
        );

        let ancestors = Ancestors::from(vec![5, 15]);
        let result = cache.load_latest(&pk, &ancestors);
        assert!(result.is_none());
    }

    #[test]
    fn test_visibility_after_flush() {
        let cache = AccountsCache::default();
        let pk = Pubkey::new_unique();

        cache.store(
            10,
            BankId::new(10),
            &pk,
            AccountSharedData::empty(100, &Pubkey::default()),
        );
        cache.add_root(BankId::new(10));
        // A flush finishes a slot with `remove_bank`, which drops both its cache and its
        // unflushed-root tracking; call it directly here to stand in for that flush.
        let _ = cache.remove_bank(BankId::new(10));

        // With the slot gone from the cache and untracked as a root, it is not visible.
        let empty = Ancestors::default();
        assert!(cache.load_latest(&pk, &empty).is_none());
        assert!(cache.unflushed_roots.read().unwrap().is_empty());
    }

    #[test]
    fn test_roots_to_flush_with_max_root() {
        let cache = AccountsCache::default();
        for slot in [1, 3, 5, 7] {
            cache.store(
                slot,
                BankId::new(slot),
                &Pubkey::new_unique(),
                AccountSharedData::empty(1, &Pubkey::default()),
            );
            cache.add_root(BankId::new(slot));
        }

        // roots_to_flush(Some(5)) returns {1, 3, 5}, excluding 7.
        let to_flush = cache.roots_to_flush(Some(5));
        assert_eq!(to_flush.into_keys().collect::<Vec<_>>(), [1, 3, 5]);

        // roots_to_flush only reads: the tracked roots are unchanged.
        assert_eq!(
            cache.roots_to_flush(None).into_keys().collect::<Vec<_>>(),
            [1, 3, 5, 7]
        );
    }

    #[test]
    fn test_roots_to_flush_none_takes_all() {
        let cache = AccountsCache::default();
        for slot in [2, 4, 6] {
            cache.store(
                slot,
                BankId::new(slot),
                &Pubkey::new_unique(),
                AccountSharedData::empty(1, &Pubkey::default()),
            );
            cache.add_root(BankId::new(slot));
        }

        let to_flush = cache.roots_to_flush(None);
        assert_eq!(to_flush.into_keys().collect::<Vec<_>>(), [2, 4, 6]);

        // roots_to_flush only reads: the tracked roots are unchanged.
        assert_eq!(
            cache.roots_to_flush(None).into_keys().collect::<Vec<_>>(),
            [2, 4, 6]
        );
    }

    #[test]
    fn test_remove_bank_drops_unflushed_root() {
        let cache = AccountsCache::default();
        let pk = Pubkey::new_unique();
        cache.store(
            1,
            BankId::new(1),
            &pk,
            AccountSharedData::empty(1, &Pubkey::default()),
        );
        cache.add_root(BankId::new(1));
        cache.store(
            2,
            BankId::new(2),
            &pk,
            AccountSharedData::empty(2, &Pubkey::default()),
        );
        cache.add_root(BankId::new(2));

        // remove_bank drops slot 1 from both the cache and the tracked roots, leaving slot 2.
        let _ = cache.remove_bank(BankId::new(1));
        assert_eq!(
            cache.roots_to_flush(None).into_keys().collect::<Vec<_>>(),
            [2]
        );
    }

    #[test]
    fn test_cache_footprint() {
        let cache = AccountsCache::default();
        assert_eq!(cache.total_footprint(), 0);
        assert_eq!(cache.rooted_footprint(), 0);

        let rooted_slot = 3;
        let rooted_bank_id = BankId::new(rooted_slot);
        let unrooted_slot = 5;
        let unrooted_bank_id = BankId::new(unrooted_slot);
        let pubkey1 = Pubkey::new_unique();
        let pubkey2 = Pubkey::new_unique();
        let account1_old = AccountSharedData::new_with_data(10, vec![1; 100], &Pubkey::default());
        let account1_new = AccountSharedData::new_with_data(11, vec![2; 500], &Pubkey::default());
        let account2_old = AccountSharedData::new_with_data(20, vec![3; 40], &Pubkey::default());
        let account2_new = AccountSharedData::new_with_data(21, vec![4; 20], &Pubkey::default());
        let empty_account = AccountSharedData::empty(1, &Pubkey::default());

        // grow
        cache.store(rooted_slot, rooted_bank_id, &pubkey1, account1_old.clone());
        cache.store(rooted_slot, rooted_bank_id, &pubkey1, account1_new.clone());

        // shrink
        cache.store(rooted_slot, rooted_bank_id, &pubkey2, account2_old.clone());
        cache.store(rooted_slot, rooted_bank_id, &pubkey2, account2_new.clone());

        // new, unrooted
        cache.store(
            unrooted_slot,
            unrooted_bank_id,
            &Pubkey::new_unique(),
            empty_account.clone(),
        );

        cache.add_root(rooted_bank_id);

        // ensure rooted slot footprint is correct
        let rooted_bank_cache = cache.bank_cache(rooted_bank_id).unwrap();
        let rooted_footprint = &rooted_bank_cache.slot_footprint;
        assert!(rooted_footprint.is_rooted.load(Ordering::Relaxed));
        let rooted_bytes = rooted_footprint.bytes.load(Ordering::Relaxed);
        assert_eq!(
            rooted_bytes as usize,
            elem_size(&account1_new) + elem_size(&account2_new),
        );

        // ensure unrooted slot footprint is correct
        let unrooted_bank_cache = cache.bank_cache(unrooted_bank_id).unwrap();
        let unrooted_footprint = &unrooted_bank_cache.slot_footprint;
        assert!(!unrooted_footprint.is_rooted.load(Ordering::Relaxed));
        let unrooted_bytes = unrooted_footprint.bytes.load(Ordering::Relaxed);
        assert_eq!(unrooted_bytes, elem_size(&empty_account) as u64);

        // ensure total footprint is correct
        assert_eq!(cache.total_footprint(), rooted_bytes + unrooted_bytes);
        assert_eq!(cache.rooted_footprint(), rooted_bytes);
        assert_eq!(cache.snapshot_footprint(), 0);

        // ensure a copy held by a snapshot counts as snapshot, not rooted or unrooted
        let snapshot_cache = cache.new_deduped(&rooted_bank_cache, &mut ahash::HashSet::default());
        let snapshot_footprint = &snapshot_cache.slot_footprint;
        assert!(snapshot_footprint.is_snapshot.load(Ordering::Relaxed));
        assert!(!snapshot_footprint.is_rooted.load(Ordering::Relaxed));
        assert_eq!(
            snapshot_footprint.bytes.load(Ordering::Relaxed),
            rooted_bytes
        );
        assert_eq!(cache.total_footprint(), 2 * rooted_bytes + unrooted_bytes);
        assert_eq!(cache.rooted_footprint(), rooted_bytes);
        assert_eq!(cache.snapshot_footprint(), rooted_bytes);

        // ensure dropping a rooted slot properly updates total footprint
        drop(rooted_bank_cache);
        cache.remove_bank(rooted_bank_id).unwrap();
        assert_eq!(cache.total_footprint(), rooted_bytes + unrooted_bytes);
        assert_eq!(cache.rooted_footprint(), 0);

        // ensure dropping the snapshot's copy properly updates total footprint
        drop(snapshot_cache);
        assert_eq!(cache.total_footprint(), unrooted_bytes);
        assert_eq!(cache.snapshot_footprint(), 0);

        // ensure dropping an unrooted slot properly updates total footprint
        drop(unrooted_bank_cache);
        cache.remove_bank(unrooted_bank_id).unwrap();
        assert_eq!(cache.total_footprint(), 0);
        assert_eq!(cache.rooted_footprint(), 0);
    }
}
