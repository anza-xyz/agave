//! ReadOnlyAccountsCache used to store accounts, such as executable accounts,
//! which can be large, loaded many times, and rarely change.
#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::{field_qualifiers, qualifiers};
use {
    ahash::random_state::RandomState as AHashRandomState,
    dashmap::{DashMap, mapref::entry::Entry},
    log::*,
    rand::{
        Rng, SeedableRng,
        rngs::SmallRng,
        seq::{IndexedRandom as _, IteratorRandom},
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_clock::Slot,
    solana_measure::{meas_dur, measure::Measure, measure_us},
    solana_pubkey::Pubkey,
    std::{
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    },
};

#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
const CACHE_ENTRY_SIZE: usize =
    size_of::<ReadOnlyAccountCacheEntry>() + size_of::<ReadOnlyCacheKey>();

type ReadOnlyCacheKey = Pubkey;

#[derive(Debug)]
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
#[cfg_attr(
    feature = "dev-context-only-utils",
    field_qualifiers(account(pub), slot(pub), last_update_time(pub))
)]
struct ReadOnlyAccountCacheEntry {
    account: AccountSharedData,
    /// 'slot' tracks when the 'account' is stored. This important for
    /// correctness. When 'loading' from the cache by pubkey+slot, we need to
    /// make sure that both pubkey and slot matches in the cache. Otherwise, we
    /// may return the wrong account.
    slot: Slot,
    /// Timestamp when the entry was updated, in ns
    last_update_time: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct ReadOnlyCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evicts: u64,
    pub load_ns: u64,
    pub store_ns: u64,
    pub evict_us: u64,
    pub evict_run_count: u64,
}

#[derive(Default, Debug)]
struct AtomicReadOnlyCacheStats {
    hits: AtomicU64,
    misses: AtomicU64,
    evicts: AtomicU64,
    load_ns: AtomicU64,
    store_ns: AtomicU64,
    evict_us: AtomicU64,
    evict_run_count: AtomicU64,
}

/// Shared state between the cache and its evictor thread, used to signal
/// the evictor to wake up early (e.g. on drop) instead of waiting for
/// the full polling interval to elapse.
#[derive(Debug)]
struct EvictorControl {
    exit: Mutex<bool>,
    wake: Condvar,
}

#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
#[derive(Debug)]
pub(crate) struct ReadOnlyAccountsCache {
    cache: Option<Arc<DashMap<ReadOnlyCacheKey, ReadOnlyAccountCacheEntry, AHashRandomState>>>,
    _max_data_size_lo: usize,
    data_size: Arc<AtomicUsize>,
    cache_len: Arc<AtomicUsize>,

    // Performance statistics
    stats: Arc<AtomicReadOnlyCacheStats>,

    /// Timer for generating timestamps for entries.
    timer: Instant,

    /// The eviction thread and its shutdown signal, for bounded caches only.
    evictor: Option<(thread::JoinHandle<()>, Arc<EvictorControl>)>,
}

impl ReadOnlyAccountsCache {
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn new(
        max_data_size_lo: usize,
        max_data_size_hi: usize,
        evict_sample_size: usize,
        num_shards: usize,
    ) -> Self {
        assert!(max_data_size_lo <= max_data_size_hi);
        assert!(evict_sample_size > 0);
        assert!(
            num_shards.is_power_of_two(),
            "num_shards must be a power of two, got {num_shards}"
        );
        let cache = (max_data_size_hi > 0).then(|| {
            Arc::new(DashMap::with_hasher_and_shard_amount(
                AHashRandomState::default(),
                num_shards,
            ))
        });
        let data_size = Arc::new(AtomicUsize::default());
        let cache_len = Arc::new(AtomicUsize::default());
        let stats = Arc::new(AtomicReadOnlyCacheStats::default());
        let timer = Instant::now();
        let evictor = if let Some(cache) = &cache
            && max_data_size_hi != usize::MAX
        {
            let control = Arc::new(EvictorControl {
                exit: Mutex::new(false),
                wake: Condvar::new(),
            });
            let handle = Self::spawn_evictor(
                Arc::clone(&control),
                max_data_size_lo,
                max_data_size_hi,
                Arc::clone(&data_size),
                Arc::clone(&cache_len),
                evict_sample_size,
                Arc::clone(cache),
                Arc::clone(&stats),
            );
            Some((handle, control))
        } else {
            None
        };

        Self {
            _max_data_size_lo: max_data_size_lo,
            cache,
            data_size,
            cache_len,
            stats,
            timer,
            evictor,
        }
    }

    /// Load `pubkey`'s cached account, and the slot it was cached at, if `valid_slot` accepts
    /// that slot.
    ///
    /// The cache holds one version per pubkey: loads store only the newest version in storage,
    /// and flushing a newer version drops that pubkey's entry, so a hit is the newest version
    /// in storage.
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn load(
        &self,
        pubkey: &Pubkey,
        valid_slot: impl FnOnce(Slot) -> bool,
    ) -> Option<(AccountSharedData, Slot)> {
        let cache = self.cache.as_ref()?;
        let (found, load_duration) = meas_dur!({
            let mut found = None;
            if let Some(entry) = cache.get(pubkey)
                && valid_slot(entry.slot)
            {
                entry
                    .last_update_time
                    .store(self.timestamp(), Ordering::Relaxed);
                let account_and_slot = (entry.account.clone(), entry.slot);
                drop(entry);
                self.stats.hits.fetch_add(1, Ordering::Relaxed);
                found = Some(account_and_slot);
            }

            if found.is_none() {
                self.stats.misses.fetch_add(1, Ordering::Relaxed);
            }
            found
        });
        self.stats
            .load_ns
            .fetch_add(load_duration.as_nanos() as u64, Ordering::Relaxed);
        found
    }

    fn account_size(account: &AccountSharedData) -> usize {
        CACHE_ENTRY_SIZE + account.data().len()
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn store(&self, pubkey: Pubkey, slot: Slot, account: AccountSharedData) {
        self.store_with_timestamp(pubkey, slot, account, self.timestamp())
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    fn store_with_timestamp(
        &self,
        pubkey: Pubkey,
        slot: Slot,
        account: AccountSharedData,
        timestamp: u64,
    ) {
        let Some(cache) = &self.cache else {
            return;
        };
        let measure_store = Measure::start("");
        let new_account_size = Self::account_size(&account);
        let old_account_size;
        match cache.entry(pubkey) {
            Entry::Vacant(entry) => {
                old_account_size = 0;
                entry.insert(ReadOnlyAccountCacheEntry::new(account, slot, timestamp));
                self.cache_len.fetch_add(1, Ordering::Relaxed);
            }
            Entry::Occupied(mut entry) => {
                let entry = entry.get_mut();
                old_account_size = Self::account_size(&entry.account);
                entry.account = account;
                entry.slot = slot;
                entry.last_update_time.store(timestamp, Ordering::Relaxed);
            }
        };
        update_stat(&self.data_size, old_account_size, new_account_size);
        let store_ns = measure_store.end_as_ns();
        self.stats.store_ns.fetch_add(store_ns, Ordering::Relaxed);
    }

    /// remove entry if it exists.
    /// Assume the entry does not exist for performance.
    pub(crate) fn remove_assume_not_present(&self, pubkey: &Pubkey) -> Option<AccountSharedData> {
        // get read lock first to see if the entry exists
        self.cache
            .as_ref()?
            .contains_key(pubkey)
            .then(|| self.remove(pubkey))
            .flatten()
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn remove(&self, pubkey: &Pubkey) -> Option<AccountSharedData> {
        Self::do_remove(
            pubkey,
            self.cache.as_ref()?,
            &self.data_size,
            &self.cache_len,
        )
        .map(|entry| entry.account)
    }

    /// Removes `key` from the cache, if present, and returns the account entry.
    fn do_remove(
        key: &ReadOnlyCacheKey,
        cache: &DashMap<ReadOnlyCacheKey, ReadOnlyAccountCacheEntry, AHashRandomState>,
        data_size: &AtomicUsize,
        cache_len: &AtomicUsize,
    ) -> Option<ReadOnlyAccountCacheEntry> {
        let (_, entry) = cache.remove(key)?;
        let account_size = Self::account_size(&entry.account);
        data_size.fetch_sub(account_size, Ordering::Relaxed);
        cache_len.fetch_sub(1, Ordering::Relaxed);
        Some(entry)
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn cache_len(&self) -> usize {
        self.cache_len.load(Ordering::Relaxed)
    }

    pub(crate) fn data_size(&self) -> usize {
        self.data_size.load(Ordering::Relaxed)
    }

    pub(crate) fn get_and_reset_stats(&self) -> ReadOnlyCacheStats {
        let hits = self.stats.hits.swap(0, Ordering::Relaxed);
        let misses = self.stats.misses.swap(0, Ordering::Relaxed);
        let evicts = self.stats.evicts.swap(0, Ordering::Relaxed);
        let load_ns = self.stats.load_ns.swap(0, Ordering::Relaxed);
        let store_ns = self.stats.store_ns.swap(0, Ordering::Relaxed);
        let evict_us = self.stats.evict_us.swap(0, Ordering::Relaxed);
        let evict_run_count = self.stats.evict_run_count.swap(0, Ordering::Relaxed);

        ReadOnlyCacheStats {
            hits,
            misses,
            evicts,
            load_ns,
            store_ns,
            evict_us,
            evict_run_count,
        }
    }

    /// Spawns the background thread to handle evictions
    fn spawn_evictor(
        control: Arc<EvictorControl>,
        max_data_size_lo: usize,
        max_data_size_hi: usize,
        data_size: Arc<AtomicUsize>,
        cache_len: Arc<AtomicUsize>,
        evict_sample_size: usize,
        cache: Arc<DashMap<ReadOnlyCacheKey, ReadOnlyAccountCacheEntry, AHashRandomState>>,
        stats: Arc<AtomicReadOnlyCacheStats>,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("solAcctReadCache".to_string())
            .spawn(move || {
                info!("AccountsReadCacheEvictor has started");
                let mut rng = SmallRng::from_os_rng();
                loop {
                    // Wait up to 10 ms, or until the exit flag is set.
                    // Ensure this timeout stays many times smaller than the slot time.
                    let exit_flag = control.exit.lock().unwrap();
                    let (exit_flag, _) = control
                        .wake
                        .wait_timeout_while(exit_flag, Duration::from_millis(10), |exit| !*exit)
                        .unwrap();
                    if *exit_flag {
                        break;
                    }
                    drop(exit_flag);

                    if data_size.load(Ordering::Relaxed) <= max_data_size_hi {
                        continue;
                    }
                    stats.evict_run_count.fetch_add(1, Ordering::Relaxed);

                    #[cfg(not(feature = "dev-context-only-utils"))]
                    let (num_evicts, evict_us) = measure_us!(Self::evict(
                        max_data_size_lo,
                        &data_size,
                        &cache_len,
                        evict_sample_size,
                        &cache,
                        &mut rng,
                    ));
                    #[cfg(feature = "dev-context-only-utils")]
                    let (num_evicts, evict_us) = measure_us!(Self::evict(
                        max_data_size_lo,
                        &data_size,
                        &cache_len,
                        evict_sample_size,
                        &cache,
                        &mut rng,
                        |_, _| {}
                    ));
                    stats.evicts.fetch_add(num_evicts, Ordering::Relaxed);
                    stats.evict_us.fetch_add(evict_us, Ordering::Relaxed);
                }
                info!("AccountsReadCacheEvictor has stopped");
            })
            .expect("spawn accounts read cache evictor thread")
    }

    /// Evicts entries until the cache's size is <= `target_data_size`,
    /// following the sampled LRU eviction method, where a sample of size
    /// `evict_sample_size` is randomly selected from the cache, using the
    /// provided `rng`.
    ///
    /// Returns the number of entries evicted.
    fn evict<R>(
        target_data_size: usize,
        data_size: &AtomicUsize,
        cache_len: &AtomicUsize,
        evict_sample_size: usize,
        cache: &DashMap<ReadOnlyCacheKey, ReadOnlyAccountCacheEntry, AHashRandomState>,
        rng: &mut R,
        #[cfg(feature = "dev-context-only-utils")] mut callback: impl FnMut(
            &Pubkey,
            Option<ReadOnlyAccountCacheEntry>,
        ),
    ) -> u64
    where
        R: Rng,
    {
        let mut num_evicts: u64 = 0;
        while data_size.load(Ordering::Relaxed) > target_data_size {
            let mut key_to_evict = None;
            let mut min_update_time = u64::MAX;
            let mut remaining_samples = evict_sample_size;
            // NOTE: This can loop indefinitely if the cache is misconfigured
            // and when we get here there aren't at least `evict_sample_size`
            // elements. We could break the loop on `cache.is_empty()` but
            // calling `is_empty()` and `len()` on a dashmap is very expensive
            // as it requires iterating and locking all the shards. So, avoid
            // paying that cost and assume that when eviction triggers the
            // cache contains enough items.
            while remaining_samples > 0 {
                let shard = cache
                    .shards()
                    .choose(rng)
                    .expect("number of shards should be greater than zero");
                let shard = shard.read();
                // Safety: iteration is done before shard is dropped (iter isn't lifetime bound to it)
                let iter = unsafe { shard.iter() };
                for bucket in iter.choose_multiple(rng, remaining_samples) {
                    // Safety: element is not ZST and iteration is over read-locked view of the table,
                    // so all buckets (pointers) are valid
                    let (key, entry) = unsafe { bucket.as_ref() };
                    let last_update_time = entry.get().last_update_time.load(Ordering::Relaxed);
                    if last_update_time < min_update_time {
                        min_update_time = last_update_time;
                        key_to_evict = Some(key.to_owned());
                    }

                    remaining_samples = remaining_samples.saturating_sub(1);
                }
            }

            let key = key_to_evict.expect("eviction sample should not be empty");
            let _entry = Self::do_remove(&key, cache, data_size, cache_len);
            #[cfg(feature = "dev-context-only-utils")]
            {
                #[allow(clippy::used_underscore_binding)]
                callback(&key, _entry);
            }
            num_evicts = num_evicts.saturating_add(1);
        }
        num_evicts
    }

    /// Return the elapsed time of the cache.
    fn timestamp(&self) -> u64 {
        self.timer.elapsed().as_nanos() as u64
    }

    // Evict entries, but in the foreground
    //
    // Evicting in the background is non-deterministic w.r.t. when the evictor runs,
    // which can make asserting invariants difficult in tests.
    #[cfg(feature = "dev-context-only-utils")]
    pub fn evict_in_foreground<R, C>(
        &self,
        evict_sample_size: usize,
        rng: &mut R,
        callback: C,
    ) -> u64
    where
        R: Rng,
        C: FnMut(&Pubkey, Option<ReadOnlyAccountCacheEntry>),
    {
        let Some(cache) = &self.cache else {
            return 0;
        };
        #[allow(clippy::used_underscore_binding)]
        let target_data_size = self._max_data_size_lo;
        Self::evict(
            target_data_size,
            &self.data_size,
            &self.cache_len,
            evict_sample_size,
            cache,
            rng,
            callback,
        )
    }
}

impl Drop for ReadOnlyAccountsCache {
    fn drop(&mut self) {
        let Some((handle, control)) = self.evictor.take() else {
            return;
        };
        *control.exit.lock().unwrap() = true;
        control.wake.notify_one();
        handle
            .join()
            .expect("join accounts read cache evictor thread");
    }
}

impl ReadOnlyAccountCacheEntry {
    fn new(account: AccountSharedData, slot: Slot, timestamp: u64) -> Self {
        Self {
            account,
            slot,
            last_update_time: AtomicU64::new(timestamp),
        }
    }
}

/// Updates atomic `stat` with the delta of `old` and `new`
#[inline]
fn update_stat(stat: &AtomicUsize, old: usize, new: usize) {
    if new != old {
        stat.fetch_add(new.wrapping_sub(old), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        rand::{Rng, SeedableRng},
        rand_chacha::ChaChaRng,
        solana_account::Account,
        std::{
            collections::HashMap,
            iter::repeat_with,
            sync::Arc,
            time::{Duration, Instant},
        },
        test_case::{test_case, test_matrix},
    };

    impl ReadOnlyAccountsCache {
        pub(crate) fn has_evictor(&self) -> bool {
            self.evictor.is_some()
        }

        /// reset the read only accounts cache
        #[cfg(feature = "dev-context-only-utils")]
        pub fn reset_for_tests(&self) {
            if let Some(cache) = &self.cache {
                cache.clear();
            }
            self.data_size.store(0, Ordering::Relaxed);
            self.cache_len.store(0, Ordering::Relaxed);
        }
    }

    #[test_case(usize::MAX, false)]
    #[test_case(usize::MAX - 1, true)]
    #[test_case(0, false)]
    fn test_evictor_high_watermark(high: usize, expected: bool) {
        let cache = ReadOnlyAccountsCache::new(0, high, 1, 2);
        assert_eq!(cache.has_evictor(), expected);
    }

    #[test]
    fn test_disabled_read_cache() {
        let cache = ReadOnlyAccountsCache::new(0, 0, 1, 2);
        assert!(cache.cache.is_none());
        let key = Pubkey::new_unique();
        let account = AccountSharedData::empty(1, &Pubkey::default());
        cache.store(key, 1, account.clone());
        cache.store_with_timestamp(key, 2, account, 0);
        assert_eq!(cache.cache_len(), 0);
        assert_eq!(cache.data_size(), 0);
        assert!(cache.load(&key, |_| true).is_none());
        assert_eq!(cache.get_and_reset_stats().misses, 0);
        assert!(cache.remove(&key).is_none());
        assert!(cache.remove_assume_not_present(&key).is_none());
        assert_eq!(
            cache.evict_in_foreground(1, &mut rand::rng(), |_, _| unreachable!()),
            0
        );
    }

    #[test]
    fn test_accountsdb_sizeof() {
        // size_of(arc(x)) does not return the size of x
        assert!(std::mem::size_of::<Arc<u64>>() == std::mem::size_of::<Arc<u8>>());
        assert!(std::mem::size_of::<Arc<u64>>() == std::mem::size_of::<Arc<[u8; 32]>>());
    }

    /// Checks the integrity of data stored in the cache after sequence of
    /// loads and stores.
    #[test_matrix([10, 16])]
    fn test_read_only_accounts_cache_random(evict_sample_size: usize) {
        const SEED: [u8; 32] = [0xdb; 32];
        const DATA_SIZE: usize = 19;
        const MAX_CACHE_SIZE: usize = 17 * (CACHE_ENTRY_SIZE + DATA_SIZE);
        let mut rng = ChaChaRng::from_seed(SEED);
        let cache = ReadOnlyAccountsCache::new(
            MAX_CACHE_SIZE,
            usize::MAX, // <-- do not evict in the background
            evict_sample_size,
            8,
        );
        let slots: Vec<Slot> = repeat_with(|| rng.random_range(0..1000)).take(5).collect();
        let pubkeys: Vec<Pubkey> = repeat_with(|| {
            let mut arr = [0u8; 32];
            rng.fill(&mut arr[..]);
            Pubkey::new_from_array(arr)
        })
        .take(35)
        .collect();
        let mut hash_map = HashMap::<ReadOnlyCacheKey, (AccountSharedData, Slot, usize)>::new();
        let entries = cache.cache.as_ref().unwrap();
        for ix in 0..1000 {
            if rng.random_bool(0.1) {
                let element = entries.iter().choose(&mut rng).unwrap();
                let (pubkey, entry) = element.pair();
                let slot = entry.slot;
                let account = cache
                    .load(pubkey, |cached_slot| slot == cached_slot)
                    .unwrap();
                let (other, other_slot, index) = hash_map.get_mut(pubkey).unwrap();
                assert_eq!(&account.0, other);
                assert_eq!(slot, *other_slot);
                *index = ix;
            } else {
                let mut data = vec![0u8; DATA_SIZE];
                rng.fill(&mut data[..]);
                let account = AccountSharedData::from(Account {
                    lamports: rng.random(),
                    data,
                    executable: rng.random(),
                    rent_epoch: rng.random(),
                    owner: Pubkey::default(),
                });
                let slot = *slots.choose(&mut rng).unwrap();
                let pubkey = *pubkeys.choose(&mut rng).unwrap();
                hash_map.insert(pubkey, (account.clone(), slot, ix));
                cache.store(pubkey, slot, account);
                cache.evict_in_foreground(evict_sample_size, &mut rng, |_, _| {});
            }
        }
        assert_eq!(cache.cache_len(), 17);
        assert_eq!(hash_map.len(), 35);
        // Ensure that all the cache entries hold information consistent with
        // what we accumulated in the local hash map.
        // Note that the opposite assertion (checking that all entries from the
        // local hash map exist in the cache) wouldn't work, because of sampled
        // LRU eviction.
        for entry in entries.iter() {
            let pubkey = entry.key();
            let ReadOnlyAccountCacheEntry { account, slot, .. } = entry.value();

            let (local_account, local_slot, _) = hash_map
                .get(pubkey)
                .expect("account to be present in the map");
            assert_eq!(account, local_account);
            assert_eq!(slot, local_slot);
        }
    }

    #[test_matrix([8, 10, 16])]
    fn test_evict_in_background(evict_sample_size: usize) {
        const ACCOUNT_DATA_SIZE: usize = 200;
        const MAX_ENTRIES: usize = 7;
        const MAX_CACHE_SIZE: usize = MAX_ENTRIES * (CACHE_ENTRY_SIZE + ACCOUNT_DATA_SIZE);
        let cache =
            ReadOnlyAccountsCache::new(MAX_CACHE_SIZE, MAX_CACHE_SIZE, evict_sample_size, 8);

        for i in 0..MAX_ENTRIES {
            let pubkey = Pubkey::new_unique();
            let account = AccountSharedData::new_with_data(
                i as u64,
                vec![0; ACCOUNT_DATA_SIZE],
                &Pubkey::default(),
            );
            cache.store(pubkey, i as Slot, account);
        }
        // we haven't exceeded the max cache size yet, so no evictions should've happened
        assert_eq!(cache.cache_len(), MAX_ENTRIES);
        assert_eq!(cache.data_size(), MAX_CACHE_SIZE);
        assert_eq!(cache.stats.evicts.load(Ordering::Relaxed), 0);

        // store another account to trigger evictions
        let slot = MAX_ENTRIES as Slot;
        let pubkey = Pubkey::new_unique();
        let account =
            AccountSharedData::new_with_data(42, vec![0; ACCOUNT_DATA_SIZE], &Pubkey::default());
        cache.store(pubkey, slot, account);

        // wait for the evictor to run...
        let timer = Instant::now();
        while cache.stats.evicts.load(Ordering::Relaxed) == 0 {
            assert!(
                timer.elapsed() < Duration::from_secs(5),
                "timed out waiting for the evictor to run",
            );
            thread::sleep(Duration::from_millis(1));
        }

        // ...now ensure the cache size is right
        assert_eq!(cache.cache_len(), MAX_ENTRIES);
        assert_eq!(cache.data_size(), MAX_CACHE_SIZE);
    }

    #[test]
    fn test_cache_len_sequential_add_remove() {
        const ACCOUNT_DATA_SIZE: usize = 16;
        const NUM_ACCOUNTS: usize = 1_000;
        let cache = ReadOnlyAccountsCache::new(
            usize::MAX,
            usize::MAX,
            1, /* evictions never trigger */
            8,
        );

        let pubkeys: Vec<_> = (0..NUM_ACCOUNTS).map(|_| Pubkey::new_unique()).collect();

        for (i, pubkey) in pubkeys.iter().enumerate() {
            let slot = i as Slot;
            let account = AccountSharedData::new_with_data(
                i as u64,
                vec![0; ACCOUNT_DATA_SIZE],
                &Pubkey::default(),
            );
            cache.store(*pubkey, slot, account);
        }

        // Updating an existing entry should not change the tracked length.
        for (i, pubkey) in pubkeys.iter().enumerate() {
            let slot = i.saturating_add(1) as Slot;
            let account = AccountSharedData::new_with_data(
                i.saturating_add(1) as u64,
                vec![0; ACCOUNT_DATA_SIZE],
                &Pubkey::default(),
            );
            cache.store(*pubkey, slot, account);
            assert_eq!(cache.cache_len(), NUM_ACCOUNTS);
        }

        for (index, pubkey) in pubkeys.iter().enumerate() {
            let removed = cache
                .remove(pubkey)
                .unwrap_or_else(|| panic!("missing account #{index}"));
            assert_eq!(removed.data().len(), ACCOUNT_DATA_SIZE);
            assert_eq!(cache.cache_len(), NUM_ACCOUNTS - index - 1);
        }

        assert_eq!(cache.cache_len(), 0);
        assert!(cache.remove(&Pubkey::new_unique()).is_none());
    }

    #[test_case(11, 11; "equal")]
    #[test_case(22, 27; "greater")]
    #[test_case(33, 30; "less")]
    fn test_update_stat(old: usize, new: usize) {
        let val = old + new;
        let stat = val.into();
        update_stat(&stat, old, new);
        assert_eq!(stat.into_inner(), val - old + new);
    }
}
