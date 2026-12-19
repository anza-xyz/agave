use {
    super::Bank,
    agave_worker_pool::{WorkerPool, WorkerPoolConfig},
    bitvec::vec::BitVec,
    crossbeam_queue::SegQueue,
    crossbeam_utils::{
        CachePadded,
        sync::{Parker, Unparker},
    },
    rayon::{
        ThreadPool,
        iter::{IndexedParallelIterator, IntoParallelIterator, ParallelIterator},
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_accounts_db::{accounts_db::AccountsDb, storable_accounts::StorableAccounts},
    solana_lattice_hash::{batch, lt_hash::LtHash},
    solana_pubkey::Pubkey,
    std::{
        array,
        cell::Cell,
        collections::hash_map::Entry,
        hint,
        mem::{self, size_of},
        num::NonZeroUsize,
        sync::{
            Arc, LazyLock, Mutex,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    },
};

/// Mainnet measurements under Alpenglow show 8 hashers suffice for the footer's vote state
/// burst, which then holds up the freeze for only a few hundred microseconds.
const MAX_ACCOUNTS_HASHER_THREADS: usize = 8;

/// More hashers shorten bursts that the freeze waits on, such as the footer's vote state
/// updates, but each hasher competes with replay for cores, so the pool grows with the
/// machine's cores.
static NUM_ACCOUNTS_HASHER_THREADS: LazyLock<NonZeroUsize> = LazyLock::new(|| {
    let num_threads = thread::available_parallelism()
        .map_or(4, |num_cores| num_cores.get() / 4)
        .clamp(4, MAX_ACCOUNTS_HASHER_THREADS);
    NonZeroUsize::new(num_threads).unwrap()
});

// Maximum size, in bytes, for the seen-accounts freelist.
const MAX_BYTES_SEEN_ACCOUNTS_FREELIST: usize = 10_000_000;

/// Cut off-chain updates into short chunks to limit the hashers' idle wait at the start
/// of a burst near the freeze. Each chunk loads its accounts in one step and sends their
/// states in one job per mix direction.
const OFF_CHAIN_CHUNK_LEN: usize = 16;

pub(super) enum AccountsLtHashMode {
    /// Hash account updates in the background as the bank processes writes.
    Async(Arc<AccountsLtHashAsyncProgress>),
    /// Hash the bank's final writes on the caller at freeze.
    AtFreeze,
}

impl AccountsLtHashMode {
    pub(super) fn new_async() -> Self {
        Self::Async(Arc::new(AccountsLtHashAsyncProgress::new()))
    }

    pub(super) fn for_child(&self) -> Self {
        match self {
            Self::Async(_) => Self::new_async(),
            Self::AtFreeze => Self::AtFreeze,
        }
    }
}

impl Bank {
    /// Enqueues the accounts lt hash updates for `accounts`, which on-chain
    /// events, ie. transaction processing, are about to store.
    ///
    /// The bank defers each account's current version to freeze time, where it
    /// hashes the version the write cache holds. On an account's first write,
    /// this function enqueues its _previous_ version to be mixed out.
    ///
    /// It loads previous versions inline, assuming they're still in the write
    /// cache, and thus fast to load.
    ///
    /// For non-transaction processing callers, consider
    /// `enqueue_off_chain_accounts_lt_hash_updates()`.
    pub fn enqueue_on_chain_accounts_lt_hash_updates<'a>(
        &self,
        accounts: &impl StorableAccounts<'a>,
    ) {
        let AccountsLtHashMode::Async(async_progress) = &self.accounts_lt_hash_mode else {
            return;
        };
        if accounts.is_empty() {
            return;
        }

        // Record the batch's written accounts in the tracker, collecting those
        // the bank hasn't written before.
        let mut writes: BitVec = BitVec::repeat(false, accounts.len());
        {
            // Holding this lock lets us track all the keys without other writes
            // happening under us.
            let mut written_accounts = async_progress.written_accounts.lock().unwrap();
            if written_accounts.capacity() == 0
                && let Some(container) = seen_accounts_freelist().try_pop()
            {
                *written_accounts = container;
            }
            for index in 0..accounts.len() {
                if written_accounts.insert(*accounts.pubkey(index)) {
                    writes.set(index, true);
                }
            }
        }

        // Their previous versions, to mix out. An account the bank creates has
        // none.
        let mut num_long_prev_accounts = 0;
        let updates = writes.iter_ones().filter_map(|index| {
            let address = accounts.pubkey(index);
            self.rc
                .accounts
                .load_do_not_populate_read_cache(&self.ancestors, address)
                .map(|(prev_account, _slot)| {
                    num_long_prev_accounts += usize::from(is_long(&prev_account));
                    AccountsLtHashUpdate::new(
                        *address,
                        Some(prev_account),
                        None, // current is deferred to freeze time
                    )
                })
        });

        async_progress.enqueue_for_dedup(writes.count_ones(), updates);
        async_progress
            .num_long_written_accounts
            .fetch_add(num_long_prev_accounts, Ordering::Relaxed);
    }

    /// Enqueues the accounts lt hash updates for `accounts` to the accounts hasher threads.
    ///
    /// This fn is meant to be called by off-chain events, meaning we know/control `accounts`.
    /// Contrasting with `enqueue_on_chain_accounts_lt_hash_updates()`, this fn:
    /// - Does not deduplicate accounts, requiring the caller to ensure there are no duplicates.
    /// - Does not assume loading the previous version of accounts is fast,
    ///   e.g. when storing stake accounts as part of partitioned epoch rewards.
    /// - Hashes both versions now, rather than deferring the current version to
    ///   freeze, except for accounts the bank already wrote on-chain (above).
    ///
    /// If Some, `thread_pool_for_loading_accounts` will be used
    /// to load the previous version of accounts in parallel.
    pub fn enqueue_off_chain_accounts_lt_hash_updates<'a>(
        &self,
        accounts: &impl StorableAccounts<'a>,
        thread_pool_for_loading_accounts: Option<&ThreadPool>,
    ) {
        if cfg!(debug_assertions) {
            // if debug assertions are on, we will check for duplicates
            use ahash::HashSetExt as _;
            let mut seen_accounts = ahash::HashSet::with_capacity(accounts.len());
            let mut duplicate_pubkeys = ahash::HashSet::with_capacity(0); // assume no duplicates
            for index in 0..accounts.len() {
                let pubkey = accounts.pubkey(index);
                if !seen_accounts.insert(pubkey) {
                    // we've already seen this account, so add it to the duplicates list
                    duplicate_pubkeys.insert(pubkey);
                }
            }
            if !duplicate_pubkeys.is_empty() {
                let mut duplicate_accounts = ahash::HashMap::<_, Vec<_>>::default();
                for duplicate_pubkey in duplicate_pubkeys {
                    for index in 0..accounts.len() {
                        let pubkey = accounts.pubkey(index);
                        if pubkey == duplicate_pubkey {
                            duplicate_accounts
                                .entry(pubkey)
                                .or_default()
                                .push(accounts.account(index, |account| account.take_account()));
                        }
                    }
                }
                panic!("duplicate accounts were enqueued for hashing: {duplicate_accounts:?}");
            }
        }

        let AccountsLtHashMode::Async(async_progress) = &self.accounts_lt_hash_mode else {
            return;
        };
        // Add the prev and curr states of each account to the pending count (the skipped ones
        // are subtracted at the end of `send_chunked()`).
        async_progress.add_deduped_count(2 * accounts.len());

        let mut is_tracked_write: BitVec = BitVec::repeat(false, accounts.len());
        {
            let written_accounts = async_progress.written_accounts.lock().unwrap();
            for index in 0..accounts.len() {
                if written_accounts.contains(accounts.pubkey(index)) {
                    is_tracked_write.set(index, true);
                }
            }
        }

        // A closure that does the loading and spawning for one chunk, so code is
        // shared whether using the thread_pool_for_loading_accounts or not.
        let bank_accounts = &self.rc.accounts;
        // Each load step should fill whole SIMD batches with its short states.
        debug_assert!(OFF_CHAIN_CHUNK_LEN.is_multiple_of(batch::num_lanes()));
        let load_then_spawn = |start: usize| {
            let end = (start + OFF_CHAIN_CHUNK_LEN).min(accounts.len());
            let updates = (start..end).map(|index| {
                let address = accounts.pubkey(index);
                if is_tracked_write[index] {
                    // We're tracking this write already. We've already enqueued
                    // its previous and deferred its current to freeze time.
                    return AccountsLtHashUpdate::new(*address, None, None);
                }
                let prev_account = bank_accounts
                    .load_do_not_populate_read_cache(&self.ancestors, address)
                    .map(|(account, _slot)| account);
                let curr_account = accounts.account(index, |account| {
                    (account.lamports() != 0).then(|| account.take_account())
                });
                AccountsLtHashUpdate::new(*address, prev_account, curr_account)
            });
            async_progress.send_chunked(
                &accounts_lt_hash_manager().thread_pool,
                updates,
                [OFF_CHAIN_CHUNK_LEN; 2],
            );
        };

        if let Some(thread_pool_for_loading_accounts) = thread_pool_for_loading_accounts {
            // The previous version of accounts must be loaded before subsequent account
            // modifications occur, so ThreadPool::spawn() canot be used here.
            thread_pool_for_loading_accounts.install(|| {
                (0..accounts.len())
                    .into_par_iter()
                    .step_by(OFF_CHAIN_CHUNK_LEN)
                    .for_each(load_then_spawn);
            });
        } else {
            (0..accounts.len())
                .step_by(OFF_CHAIN_CHUNK_LEN)
                .for_each(load_then_spawn);
        }
    }

    /// Hash the rooted parent versions and the final writes in separate batches.
    fn hash_cached_accounts(&self) {
        let accounts = &self.rc.accounts;
        let cache = &accounts.accounts_db.accounts_cache;
        let Some(slot_cache) = cache.bank_cache(self.bank_id()) else {
            return;
        };
        let mut ancestors = self.ancestors.clone();
        let removed = ancestors.remove_max_slot();
        debug_assert_eq!(removed, Some(self.slot()));

        // Return the hasher only after both batches complete, so a panic
        // cannot carry a partial batch into the next fixture.
        thread_local! {
            static HASHER: Cell<Option<Box<batch::Accumulator>>> = const { Cell::new(None) };
        }
        let mut hasher = HASHER
            .take()
            .unwrap_or_else(|| Box::new(batch::Accumulator::new()));
        for entry in slot_cache.iter() {
            let address = entry.key();
            if let Some((previous, _)) = cache.load_latest(address, &ancestors) {
                AccountsDb::add_account_to_lt_hash(&mut hasher, &previous.account, address);
            } else if let Some((previous, _)) =
                accounts.load_do_not_populate_read_cache(&ancestors, address)
            {
                // A flushed parent may only be available in storage.
                AccountsDb::add_account_to_lt_hash(&mut hasher, &previous, address);
            }
        }
        let previous = hasher.take_lt_hash();
        for entry in slot_cache.iter() {
            AccountsDb::add_account_to_lt_hash(&mut hasher, &entry.value().account, entry.key());
        }
        let current = hasher.take_lt_hash();
        HASHER.set(Some(hasher));

        let mut lt_hash = self.accounts_lt_hash.lock().unwrap();
        lt_hash.0.mix_out(&previous);
        lt_hash.0.mix_in(&current);
    }

    /// Updates the accounts lt hash.
    ///
    /// When freezing a bank, we compute and update the accounts lt hash.
    /// For each account modified in this bank, we:
    /// - mix out its previous state, and
    /// - mix in its current state
    ///
    /// In `AtFreeze` mode, compute the delta directly from the write cache.
    /// In `Async` mode, submit the final on-chain versions, wait for the
    /// workers, and mix their combined delta into the bank.
    pub fn finish_accounts_lt_hash_updates(&self) {
        let AccountsLtHashMode::Async(async_progress) = &self.accounts_lt_hash_mode else {
            return self.hash_cached_accounts();
        };
        let timer = Instant::now();
        let num_written_accounts = self.send_written_accounts_current_versions(async_progress);
        let num_updates = {
            let mut accounts_lt_hash = self.accounts_lt_hash.lock().unwrap();
            async_progress.finish(&mut accounts_lt_hash.0)
        };
        let finish_time = timer.elapsed();

        let seen_accounts_freelist_stats = seen_accounts_freelist().stats();
        datapoint_info!(
            "bank-accounts_lt_hash",
            ("slot", self.slot(), i64),
            ("num_updates", num_updates, i64),
            ("finish_us", finish_time.as_micros(), i64),
            ("num_written_accounts", num_written_accounts, i64),
            (
                "seen_accounts_freelist_num_containers",
                seen_accounts_freelist_stats.num_containers,
                i64
            ),
            (
                "seen_accounts_freelist_capacity_elems",
                seen_accounts_freelist_stats.capacity_elems,
                i64
            ),
            (
                "seen_accounts_freelist_capacity_bytes",
                seen_accounts_freelist_stats.capacity_bytes,
                i64
            ),
            (
                "num_banks_waiting",
                accounts_lt_hash_manager()
                    .num_banks_waiting
                    .load(Ordering::Relaxed),
                i64
            ),
        );
    }

    /// Sends the current version of each account the bank wrote on-chain, as
    /// the write cache holds it, to be mixed into the bank's lt hash.
    ///
    /// Returns the number of written accounts.
    fn send_written_accounts_current_versions(
        &self,
        async_progress: &Arc<AccountsLtHashAsyncProgress>,
    ) -> usize {
        let written_accounts = mem::take(&mut *async_progress.written_accounts.lock().unwrap());
        let num_written_accounts = written_accounts.len();
        if num_written_accounts > 0 {
            let accounts_cache = &self.rc.accounts.accounts_db.accounts_cache;
            let updates = written_accounts.iter().map(|address| {
                // An account the bank closed has no version to mix in.
                let curr_account = accounts_cache
                    .load(self.bank_id(), address)
                    .filter(|(cached_account, _slot)| cached_account.lamports() != 0)
                    .map(|(cached_account, _slot)| AccountSharedData::clone(&cached_account));
                // The previous version was enqueued on the first write.
                AccountsLtHashUpdate::new(*address, None, curr_account)
            });
            // Size chunks from previous versions to send jobs without waiting for all loads.
            let num_long = async_progress
                .num_long_written_accounts
                .load(Ordering::Relaxed);
            let chunk_lens = [num_written_accounts - num_long, num_long].map(chunk_len);
            async_progress.add_deduped_count(2 * num_written_accounts);
            async_progress.send_chunked(
                &accounts_lt_hash_manager().thread_pool,
                updates,
                chunk_lens,
            );
        }
        seen_accounts_freelist().try_push(written_accounts);
        num_written_accounts
    }
}

/// Struct for tracking progress of the asynchronous accounts lt hashing for a Bank.
pub struct AccountsLtHashAsyncProgress {
    // Note: use [Mutex<CachePadded<LtHash>>] and *not* [CachePadded<Mutex<LtHash>>].
    // - In both ways each mutex is on its own separate cache line.
    // - In both ways the size used for each element, including padding, is the same.
    // - Only this way ensures that each LtHash is placed for aligned SIMD/AVX access.
    //
    // Here's the layout of [Mutex<CachePadded<LtHash>>; 2]
    //
    //  │element 0                         │element 1
    //  │                                  │
    //  ▼───────┬─────────┬────────────────▼───────┬─────────┬────────────────┐
    //  │ Mutex │ padding │     LtHash     │ Mutex │ padding │     LtHash     │
    //  ├───────┼─────────┼────────────────┼───────┼─────────┼────────────────┤
    //  │       │         │                │       │         │                │
    //  │0      │6        │128 <-- aligned │2176   │2182     │2304            │4352
    //
    //
    // And here's the layout of [CachePadded<Mutex<LtHash>>; 2]
    //
    //  │element 0                         │element 1
    //  │                                  │
    //  ▼───────┬────────────────┬─────────▼───────┬────────────────┬─────────┐
    //  │ Mutex │     LtHash     │ padding │ Mutex │     LtHash     │ padding │
    //  ├───────┼────────────────┼─────────┼───────┼────────────────┼─────────┤
    //  │       │                │         │       │                │         │
    //  │0      │6 <-- unaligned │2054     │2176   │2182            │4230     │4352
    //
    accumulators: [Mutex<CachePadded<LtHash>>; MAX_ACCOUNTS_HASHER_THREADS],
    /// States not hashed yet, two per update. `finish()` waits for this to reach zero.
    num_states_pending: AtomicUsize,
    /// Updates sent for hashing, reported in the freeze metrics.
    num_updates_total: AtomicU64,
    // The accounts the bank wrote on-chain, whose previous versions we've
    // enqueued and whose current versions we'll hash at freeze time.
    written_accounts: Mutex<ahash::HashSet<Pubkey>>,
    /// Number of `written_accounts` whose previous version is long.
    num_long_written_accounts: AtomicUsize,
    /// Flag to indicate if the bank has reached the end of the slot.
    /// When true, this causes the manager to send account updates to
    /// the thread pool for processing as quickly as possible.
    /// See AccountsLtHashManager::num_banks_waiting for more info.
    is_at_end_of_slot: AtomicBool,
}

impl AccountsLtHashAsyncProgress {
    /// Creates a new AccountsLtHashAsyncProgress instance that is suitable for a new Bank.
    pub fn new() -> Self {
        Self {
            accumulators: array::from_fn(|_| Mutex::new(CachePadded::new(LtHash::identity()))),
            num_states_pending: AtomicUsize::new(0),
            num_updates_total: AtomicU64::new(0),
            written_accounts: Mutex::new(ahash::HashSet::default()),
            num_long_written_accounts: AtomicUsize::new(0),
            is_at_end_of_slot: AtomicBool::new(false),
        }
    }

    /// Queues `updates` for asynchronous hashing.
    ///
    /// Returns without waiting for the hashing. The manager dedups updates across
    /// calls and spawns them once per dedup interval, or on `finish()`, which forces
    /// a queue flush. `updates` must hold at most `max_updates_count` updates.
    fn enqueue_for_dedup(
        self: &Arc<Self>,
        max_updates_count: usize,
        updates: impl IntoIterator<Item = AccountsLtHashUpdate>,
    ) {
        // Account for both states of all queued updates in the pending count before queueing
        // (`send_chunked()` subtracts the skipped ones), so a worker cannot drive it below zero.
        // Updating the counter once rather than per account minimizes contention among the
        // threads sharing the counter.
        self.num_states_pending
            .fetch_add(2 * max_updates_count, Ordering::Relaxed);
        let manager = accounts_lt_hash_manager();
        let mut num_enqueued = 0;
        for update in updates {
            manager.queue.push(QueuedAccountsLtHashUpdate {
                async_progress: Arc::clone(self),
                inner: update,
            });
            num_enqueued += 1;
        }
        let num_skipped = max_updates_count - num_enqueued;
        if num_skipped > 0 {
            self.num_states_pending
                .fetch_sub(2 * num_skipped, Ordering::Relaxed);
        }

        // Wake up the manager in case updates were enqueued and banks are waiting.
        if num_enqueued > 0 && manager.num_banks_waiting.load(Ordering::Relaxed) > 0 {
            manager.unparker.unpark();
        }
    }

    /// Adds `count` to the pending states count.
    ///
    /// Off-chain callers call this once before their series of `send_chunked()`
    /// calls, with two states per update, similarly to `enqueue_for_dedup()` for queued
    /// updates.
    fn add_deduped_count(&self, count: usize) {
        self.num_states_pending.fetch_add(count, Ordering::Relaxed);
    }

    /// Spawns `updates` for asynchronous hashing, as jobs of account states sharing
    /// a mix direction and chunked according to `chunk_lens`.
    ///
    /// Returns without waiting for the hashing. `updates` must hold each account at
    /// most once and be counted as pending twice, once per state.
    ///
    /// Off-chain callers skip the queue, so the manager neither dedups nor delays their
    /// updates. They must call this only before the first `enqueue_for_dedup()` or
    /// after the last, so the two paths never interleave.
    fn send_chunked(
        self: &Arc<Self>,
        thread_pool: &WorkerPool<AccountsLtHashChunk>,
        updates: impl IntoIterator<Item = AccountsLtHashUpdate>,
        chunk_lens: ChunkLens,
    ) {
        let mut num_updates = 0;
        let mut num_skipped_states = 0;
        let mut splitter = ChunkSplitter::new(chunk_lens);
        for update in updates {
            num_updates += 1;
            let AccountsLtHashUpdate {
                address,
                prev_account,
                curr_account,
            } = update;
            for (mix, account) in [
                (MixDirection::Out, prev_account),
                (MixDirection::In, curr_account),
            ] {
                let Some(account) = account else {
                    num_skipped_states += 1;
                    continue;
                };
                let state = AccountState { address, account };
                if let Some(states) = splitter.push(mix, state) {
                    Arc::clone(self).send_chunk(thread_pool, mix, states);
                }
            }
        }
        self.num_updates_total
            .fetch_add(num_updates, Ordering::Relaxed);
        for (states, mix) in splitter.finish() {
            Arc::clone(self).send_chunk(thread_pool, mix, states);
        }
        if num_skipped_states > 0 {
            self.num_states_pending
                .fetch_sub(num_skipped_states, Ordering::Relaxed);
        }
    }

    /// Sends `states` to `thread_pool` as one job.
    fn send_chunk(
        self: Arc<Self>,
        thread_pool: &WorkerPool<AccountsLtHashChunk>,
        mix: MixDirection,
        states: Vec<AccountState>,
    ) {
        thread_pool.send(AccountsLtHashChunk {
            async_progress: self,
            mix,
            states,
        });
    }

    /// Waits for all pending states to complete, then mixes the results into `lt_hash`.
    ///
    /// Returns the number of updates hashed.
    ///
    /// Note: Since an LtHash is large, `lt_hash` is passed as an in-out parameter.
    /// This it to avoid Rust compiler bug that fails to perform return value optimization.
    fn finish(&self, lt_hash: &mut LtHash) -> u64 {
        // Signal end of slot, so the manager wakes up and spawns queued updates
        // without waiting out its dedup interval.
        self.set_is_at_end_of_slot();
        while self.num_states_pending.load(Ordering::Relaxed) > 0 {
            // Spin, do not yield! This is called by Bank::freeze() and we want to be fast.
            hint::spin_loop();
        }

        for thread_accumulator in self.accumulators.iter() {
            lt_hash.mix_in(&thread_accumulator.lock().unwrap());
        }
        self.clear_is_at_end_of_slot();
        self.num_updates_total.load(Ordering::Relaxed)
    }

    /// Signals to the accounts lt hash manager that this bank has reached the end
    /// of its slot and needs all of its account updates as soon as possible.
    ///
    /// Replay signals when it loads the slot's last entries, before executing them,
    /// so updates may still follow. The manager then flushes those updates without
    /// waiting to dedup them.
    pub fn set_is_at_end_of_slot(&self) {
        if !self.is_at_end_of_slot.swap(true, Ordering::Relaxed) {
            let manager = accounts_lt_hash_manager();
            manager.num_banks_waiting.fetch_add(1, Ordering::Relaxed);
            manager.unparker.unpark();
        }
    }

    /// Clears the bank-is-at-end-of-slot signal from `set_is_at_end_of_slot()`.
    ///
    /// To be called when a bank is EOL. Either during Bank::freeze(), or being discarded.
    pub fn clear_is_at_end_of_slot(&self) {
        if self.is_at_end_of_slot.swap(false, Ordering::Relaxed) {
            accounts_lt_hash_manager()
                .num_banks_waiting
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Number of states per chunk, as `[short, long]`.
type ChunkLens = [usize; 2];

/// Splits states into jobs of one mix direction, keeping short states apart from long ones.
struct ChunkSplitter {
    chunk_lens: ChunkLens,
    /// The states collected so far, by `[is_long][mix as usize]`.
    chunks: [[Vec<AccountState>; 2]; 2],
}

impl ChunkSplitter {
    fn new([short_len, long_len]: ChunkLens) -> Self {
        Self {
            // Rounding up to the lane count helps to match short states to SIMD batches.
            chunk_lens: [short_len.next_multiple_of(batch::num_lanes()), long_len],
            chunks: Default::default(),
        }
    }

    /// Returns a job once the states of the same kind reach their chunk length.
    #[must_use]
    fn push(&mut self, mix: MixDirection, state: AccountState) -> Option<Vec<AccountState>> {
        let kind_index = usize::from(is_long(&state.account));
        let chunk_len = self.chunk_lens[kind_index];
        let chunk = &mut self.chunks[kind_index][mix as usize];
        if chunk.is_empty() {
            chunk.reserve_exact(chunk_len);
        }
        chunk.push(state);
        (chunk.len() == chunk_len).then(|| mem::take(chunk))
    }

    /// Returns the partly filled jobs.
    fn finish(self) -> impl Iterator<Item = (Vec<AccountState>, MixDirection)> {
        use MixDirection::{In, Out};
        self.chunks
            .into_iter()
            .flatten()
            // Each pair of chunks is in `MixDirection` discriminant order.
            .zip([In, Out, In, Out])
            .filter(|(chunk, _)| !chunk.is_empty())
    }
}

/// Returns whether the account's hash input exceeds one lane of the batched hasher.
fn is_long(account: &AccountSharedData) -> bool {
    AccountsDb::lt_hash_input_len(account) > batch::CHUNK_LEN
}

/// Returns how many states to put in each chunk, given the states to send in both mix
/// directions.
fn chunk_len(num_states: usize) -> usize {
    /// One chunk keeps every worker busy, and a second one lets work-stealing
    /// rebalance a chunk full of large accounts.
    const CHUNKS_PER_THREAD: usize = 2;
    num_states
        .div_ceil(NUM_ACCOUNTS_HASHER_THREADS.get() * CHUNKS_PER_THREAD)
        .max(1)
}

/// Returns the global accounts lt hash manager.
///
/// Note, the manager instance will be created on first call.
fn accounts_lt_hash_manager() -> &'static AccountsLtHashManager {
    static MANAGER: LazyLock<AccountsLtHashManager> = LazyLock::new(AccountsLtHashManager::new);
    &MANAGER
}

/// Manages account updates.
///
/// Replay/etc threads push account updates into a queue owned by the manager.
/// The manager handles deduplicating updates and spawning into the thread pool.
/// This helps speed up the replay/etc threads since they don't need to wait
/// for spawning into the thread pool to complete.
struct AccountsLtHashManager {
    /// the queue of account updates
    queue: Arc<SegQueue<QueuedAccountsLtHashUpdate>>,
    /// thread unparker, used to wake up early and break out of the dedup loop
    unparker: Unparker,
    /// A count used to signal when banks are waiting on updates.
    /// When non-zero, updates are spawned immediately; the manager does not wait to dedup.
    num_banks_waiting: Arc<AtomicUsize>,
    /// the workers hashing the updates
    thread_pool: Arc<WorkerPool<AccountsLtHashChunk>>,
}

impl AccountsLtHashManager {
    /// How long to deduplicate queued updates before sending them for processing.
    const DEDUP_INTERVAL: Duration = Duration::from_millis(2);
    /// The maximum number of updates to pop off the queue before
    /// we stop to check how long we have be deduplicating for.
    const MAX_UPDATES_TO_POP: usize = 10_000;

    fn new() -> Self {
        let queue = Arc::new(SegQueue::<QueuedAccountsLtHashUpdate>::new());
        let num_banks_waiting = Arc::new(AtomicUsize::new(0));
        let parker = Parker::new();
        let unparker = parker.unparker().clone();
        let thread_pool = Arc::new(new_accounts_hasher_thread_pool());
        thread::Builder::new()
            .name("solAcctsHashMgr".into())
            .spawn({
                let queue = Arc::clone(&queue);
                let num_banks_waiting = Arc::clone(&num_banks_waiting);
                let thread_pool = Arc::clone(&thread_pool);
                move || {
                    let mut banks_updates = BanksUpdates::default();
                    loop {
                        // poll the queue for up to DEDUP_INTERVAL
                        let start_time = Instant::now();
                        loop {
                            // Pop updates off the queue and deduplicate them.
                            // Break out of the loop if the queue is empty,
                            // or if we've already popped MAX_UPDATES_TO_POP.
                            // This ensures we don't loop infinitely, popping off
                            // the queue and never processing the updates.
                            let mut queue_was_empty = false;
                            for _ in 0..Self::MAX_UPDATES_TO_POP {
                                let Some(queued_update) = queue.pop() else {
                                    queue_was_empty = true;
                                    break;
                                };
                                banks_updates.insert(queued_update);
                            }

                            // If there are banks actively waiting (i.e. freezing), and updates
                            // to process, then break immediately and spawn the updates we have.
                            //
                            // Do not check the remaining time until after this `if` block.
                            // It lets us skip doing an unnecessary Instant::now().
                            if !banks_updates.is_empty()
                                && num_banks_waiting.load(Ordering::Relaxed) > 0
                            {
                                break;
                            }

                            // Now, check if we've been polling the queue for longer than the
                            // dedup interval, and either break the loop or park the thread.
                            let remaining_time =
                                Self::DEDUP_INTERVAL.saturating_sub(start_time.elapsed());
                            if remaining_time == Duration::ZERO {
                                break;
                            }

                            // If the queue was empty, park the thread to wait for more.
                            // Because if the queue was _not_ empty, loop around to pop
                            // and deduplicate more updates.
                            if queue_was_empty {
                                parker.park_timeout(remaining_time);
                            }
                        }

                        // spawn updates into thread pool for processing
                        banks_updates.send_all(&thread_pool);
                    }
                }
            })
            .expect("new accounts hasher manager thread");
        Self {
            queue,
            unparker,
            num_banks_waiting,
            thread_pool,
        }
    }
}

/// Queued updates, deduplicated per bank by account address.
#[derive(Default)]
struct BanksUpdates {
    banks: Vec<BankUpdates>,
    /// Drained maps, kept to reuse their capacity for the next flush.
    dedup_map_freelist: Vec<ahash::HashMap<Pubkey, AccountsLtHashUpdate>>,
}

/// One bank's updates, keyed by account address.
struct BankUpdates {
    async_progress: Arc<AccountsLtHashAsyncProgress>,
    dedup_map: ahash::HashMap<Pubkey, AccountsLtHashUpdate>,
    /// Duplicate updates skipped in this round, to be subtracted after all updates get sent
    /// through `send_all()`.
    num_duplicates: usize,
    /// Present states in `dedup_map`, as `[short, long]`.
    state_counts: [usize; 2],
}

impl BanksUpdates {
    fn is_empty(&self) -> bool {
        self.banks.is_empty()
    }

    /// Adds `queued_update` to its bank's dedup map.
    ///
    /// If the bank already holds an update for the same account, merges the two:
    /// keeps the held update's 'previous' version and takes `queued_update`'s
    /// 'current' version.
    fn insert(&mut self, queued_update: QueuedAccountsLtHashUpdate) {
        let QueuedAccountsLtHashUpdate {
            async_progress,
            inner: update,
        } = queued_update;
        let bank = match self
            .banks
            .iter_mut()
            .find(|bank| Arc::ptr_eq(&bank.async_progress, &async_progress))
        {
            Some(bank) => bank,
            None => {
                self.banks.push(BankUpdates {
                    async_progress,
                    dedup_map: self.dedup_map_freelist.pop().unwrap_or_default(),
                    num_duplicates: 0,
                    state_counts: [0; 2],
                });
                self.banks.last_mut().expect("just pushed")
            }
        };
        match bank.dedup_map.entry(update.address) {
            Entry::Vacant(entry) => {
                for account in [&update.prev_account, &update.curr_account]
                    .into_iter()
                    .flatten()
                {
                    bank.state_counts[usize::from(is_long(account))] += 1;
                }
                entry.insert(update);
            }
            Entry::Occupied(mut entry) => {
                bank.num_duplicates += 1;
                let held = entry.get_mut();
                if let Some(account) = &held.curr_account {
                    bank.state_counts[usize::from(is_long(account))] -= 1;
                }
                if let Some(account) = &update.curr_account {
                    bank.state_counts[usize::from(is_long(account))] += 1;
                }
                held.curr_account = update.curr_account;
            }
        }
    }

    /// Spawns every bank's updates in chunks and empties every bank.
    fn send_all(&mut self, thread_pool: &WorkerPool<AccountsLtHashChunk>) {
        for mut bank in self.banks.drain(..) {
            let chunk_lens = bank.state_counts.map(chunk_len);
            bank.async_progress.send_chunked(
                thread_pool,
                bank.dedup_map.drain().map(|(_, update)| update),
                chunk_lens,
            );
            // Subtract two states per duplicate: `enqueue_for_dedup()` counted them, but
            // duplicates were never included in jobs.
            if bank.num_duplicates > 0 {
                bank.async_progress
                    .num_states_pending
                    .fetch_sub(2 * bank.num_duplicates, Ordering::Relaxed);
            }
            self.dedup_map_freelist.push(bank.dedup_map);
        }
    }
}

/// An account update, queued to the manager.
struct QueuedAccountsLtHashUpdate {
    /// The async progress instance this account update should apply to.
    async_progress: Arc<AccountsLtHashAsyncProgress>,
    // The actual account update.
    inner: AccountsLtHashUpdate,
}

/// A single accounts lt hash update to process.
#[cfg_attr(test, derive(Clone))]
#[derive(Debug)]
struct AccountsLtHashUpdate {
    address: Pubkey,
    prev_account: Option<AccountSharedData>,
    curr_account: Option<AccountSharedData>,
}

impl AccountsLtHashUpdate {
    fn new(
        address: Pubkey,
        prev_account: Option<AccountSharedData>,
        curr_account: Option<AccountSharedData>,
    ) -> Self {
        Self {
            address,
            prev_account,
            curr_account,
        }
    }
}

/// One state of an account, to be mixed into or out of a bank's lt hash.
struct AccountState {
    address: Pubkey,
    account: AccountSharedData,
}

/// Whether a state mixes into or out of the lt hash.
#[derive(Clone, Copy)]
enum MixDirection {
    In,
    Out,
}

/// Get the freelist of hashsets to use for seen accounts.
fn seen_accounts_freelist() -> &'static HashSetFreelist<Pubkey> {
    // Derived empirically while observing an unstaked node on mnb.
    // Should end up being the same number as replay threads.
    const MAX_CONTAINERS: usize = 50;
    static FREELIST: LazyLock<HashSetFreelist<Pubkey>> = LazyLock::new(|| {
        HashSetFreelist::new(MAX_CONTAINERS, Some(MAX_BYTES_SEEN_ACCOUNTS_FREELIST))
    });
    &FREELIST
}

/// Freelist of containers, to avoid repeat allocations/deallocations.
#[derive(Debug)]
struct HashSetFreelist<T> {
    /// the maximum number of containers this freelist will hold
    max_containers: usize,

    /// the maximum capacity, in elements, this freelist will hold
    max_capacity: Option<usize>,

    inner: Mutex<HashSetFreelistInner<T>>,
}

impl<T> HashSetFreelist<T> {
    /// Creates a new, empty, freelist.
    ///
    /// max_containers:
    /// * The maximum number of containers this freelist can hold.
    ///
    /// max_bytes:
    /// * The maximum number of bytes this freelist can hold.
    /// * This value corresponds to the total capacity across all the containers in the freelist.
    /// * If `None`, there is no maximum.
    fn new(max_containers: usize, max_bytes: Option<usize>) -> Self {
        let max_capacity = max_bytes.map(|max_bytes| max_bytes / size_of::<T>());
        Self {
            max_containers,
            max_capacity,
            inner: Mutex::new(HashSetFreelistInner {
                list: Vec::with_capacity(max_containers),
                total_capacity: 0,
            }),
        }
    }

    /// Pushes `container` on to the freelist (IFF its capacity is greater than zero).
    fn try_push(&self, mut container: ahash::HashSet<T>) {
        // If the capacity is zero, then the container never allocated.
        // In that case, don't waste time putting it back into the freelist,
        // since there's nothing of value to reuse.
        //
        // Else, check if pushing the container would exceed the max capacity of the freelist.
        // If so, also do not put it back into the freelist.
        let capacity = container.capacity();
        if capacity == 0 {
            return;
        }

        // container must be empty to be reused, so do it here outside of the lock
        container.clear();

        let mut inner = self.inner.lock().unwrap();

        if inner.list.len() >= self.max_containers {
            // the num containers would exceed the max, do not push
            return;
        }

        let Some(new_total_capacity) = inner.total_capacity.checked_add(capacity) else {
            // the new total capacity would overflow, do not push
            return;
        };

        let max_capacity = self.max_capacity.unwrap_or(usize::MAX);
        if new_total_capacity > max_capacity {
            // the new total capacity would exceed the max, do not push
            return;
        }

        inner.list.push(container);
        inner.total_capacity = new_total_capacity;
    }

    /// Pops a container off the freelist and returns it.
    ///
    /// The returned container will always be empty.
    fn try_pop(&self) -> Option<ahash::HashSet<T>> {
        let mut inner = self.inner.lock().unwrap();
        let container = inner.list.pop()?;
        assert!(container.is_empty());
        inner.total_capacity -= container.capacity();
        Some(container)
    }

    /// Returns a snapshot of the freelist's stats.
    fn stats(&self) -> FreelistStats {
        let inner = self.inner.lock().unwrap();
        let num_containers = inner.list.len();
        let capacity_elems = inner.total_capacity;
        drop(inner);
        FreelistStats {
            num_containers,
            capacity_elems,
            capacity_bytes: capacity_elems.saturating_mul(size_of::<T>()),
        }
    }
}

/// The mutable state of a [`HashSetFreelist`], guarded by a single lock.
#[derive(Debug)]
struct HashSetFreelistInner<T> {
    /// the containers available for reuse
    list: Vec<ahash::HashSet<T>>,
    /// the capacity, in elements, across all the containers in the freelist
    total_capacity: usize,
}

/// A snapshot of a freelist's stats.
#[derive(Debug, Eq, PartialEq)]
struct FreelistStats {
    /// the number of containers held by the freelist
    num_containers: usize,
    /// the capacity, in elements, across all the containers in the freelist
    capacity_elems: usize,
    /// the capacity, in bytes, across all the containers in the freelist
    capacity_bytes: usize,
}

/// A chunk of account states from one bank to hash on a worker, all sharing a mix direction.
struct AccountsLtHashChunk {
    async_progress: Arc<AccountsLtHashAsyncProgress>,
    mix: MixDirection,
    states: Vec<AccountState>,
}

impl AccountsLtHashChunk {
    /// Hashes the states through `hasher` into the accumulator of worker `worker_id`.
    fn hash(&self, worker_id: usize, hasher: &mut batch::Accumulator) {
        let mut accumulator = self.async_progress.accumulators[worker_id].lock().unwrap();
        for AccountState { address, account } in &self.states {
            AccountsDb::add_account_to_lt_hash(hasher, account, address);
        }
        let lt_hash = hasher.take_lt_hash();
        match self.mix {
            MixDirection::In => accumulator.mix_in(&lt_hash),
            MixDirection::Out => accumulator.mix_out(&lt_hash),
        }
    }
}

impl Drop for AccountsLtHashChunk {
    fn drop(&mut self) {
        // The chunk drops after `hash()` releases the accumulator, so `finish()` cannot
        // observe zero pending states until they are accumulated. A panic while hashing
        // poisons the accumulator instead, so `finish()` panics rather than waiting
        // forever.
        self.async_progress
            .num_states_pending
            .fetch_sub(self.states.len(), Ordering::Relaxed);
    }
}

/// Spawns the worker pool for asynchronous accounts hashing.
fn new_accounts_hasher_thread_pool() -> WorkerPool<AccountsLtHashChunk> {
    /// Each queued job is a chunk of updates, and updates arrive gradually as replay
    /// proceeds, so the headroom is pretty generous. However, occasional bursts such as the
    /// footer's vote accounts queue many jobs at once, and the headroom should keep the
    /// replay thread from blocking when it queues hashing.
    const JOB_QUEUE_CAPACITY: NonZeroUsize = NonZeroUsize::new(1024).unwrap();
    let config = WorkerPoolConfig {
        job_queue_capacity: JOB_QUEUE_CAPACITY,
        ..WorkerPoolConfig::new("solAcctsHashr", *NUM_ACCOUNTS_HASHER_THREADS)
    };
    WorkerPool::spawn(config, |worker_id| {
        let mut hasher = batch::Accumulator::new();
        move |chunk: AccountsLtHashChunk| chunk.hash(worker_id, &mut hasher)
    })
    .expect("new accounts hasher worker pool")
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            genesis_utils::create_genesis_config_with_leader_ex, runtime_config::RuntimeConfig,
            snapshot_bank_utils, snapshot_utils,
        },
        agave_feature_set::FeatureSet,
        agave_snapshots::snapshot_config::SnapshotConfig,
        agave_votor_messages::consensus_message::BlockId,
        ahash::HashSetExt as _,
        solana_accounts_db::{
            accounts_db::{ACCOUNTS_DB_CONFIG_FOR_TESTING, AccountsDbConfig},
            accounts_index::{
                ACCOUNTS_INDEX_CONFIG_FOR_TESTING, AccountsIndexConfig,
                DEFAULT_NUM_ENTRIES_OVERHEAD, DEFAULT_NUM_ENTRIES_TO_EVICT, IndexLimit,
                IndexLimitThreshold,
            },
        },
        solana_cluster_type::ClusterType,
        solana_fee_calculator::FeeRateGovernor,
        solana_fee_structure::FeeStructure,
        solana_genesis_config::{self, GenesisConfig},
        solana_keypair::Keypair,
        solana_leader_schedule::SlotLeader,
        solana_native_token::LAMPORTS_PER_SOL,
        solana_pubkey::{self as pubkey, Pubkey},
        solana_rent::Rent,
        solana_signer::Signer as _,
        std::{
            cmp, iter,
            str::FromStr as _,
            sync::{Arc, Barrier},
            thread,
        },
        tempfile::TempDir,
        test_case::{test_case, test_matrix},
    };

    /// What features should be enabled?
    #[derive(Debug, Copy, Clone, Eq, PartialEq)]
    enum Features {
        /// Do not enable any features
        None,
        /// Enable all features
        All,
    }

    /// Creates a genesis config with `features` enabled
    fn genesis_config_with(features: Features) -> (GenesisConfig, Keypair) {
        let mint_keypair = Keypair::new();
        let mint_lamports = 123_456_789 * LAMPORTS_PER_SOL;
        let validator_lamports = 100 * LAMPORTS_PER_SOL;
        let validator_stake_lamports = 10 * LAMPORTS_PER_SOL;
        let validator_pubkey = Pubkey::new_unique();
        let vote_account_pubkey = Pubkey::new_unique();
        let stake_account_pubkey = Pubkey::new_unique();
        let feature_set = match features {
            Features::None => FeatureSet::default(),
            Features::All => FeatureSet::all_enabled(),
        };

        let config = create_genesis_config_with_leader_ex(
            mint_lamports,
            &mint_keypair.pubkey(),
            &validator_pubkey,
            &vote_account_pubkey,
            &stake_account_pubkey,
            None,
            validator_stake_lamports,
            validator_lamports,
            FeeRateGovernor::default(),
            Rent::default(),
            ClusterType::Development,
            &feature_set,
            vec![],
        );

        (config, mint_keypair)
    }

    #[test]
    fn test_update_accounts_lt_hash() {
        // Write to address 1, 2, and 5 in first bank, so that in second bank we have
        // updates to these three accounts.  Make address 2 go to zero (dead).  Make address 1 and 3 stay
        // alive.  Make address 5 unchanged.  Ensure the updates are expected.
        //
        // 1: alive -> alive
        // 2: alive -> dead
        // 3: dead -> alive
        // 4. dead -> dead
        // 5. alive -> alive *unchanged*

        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();
        let keypair5 = Keypair::new();

        let (mut genesis_config, mint_keypair) =
            solana_genesis_config::create_genesis_config(123_456_789 * LAMPORTS_PER_SOL);
        // This test requires zero fees so that we can easily transfer an account's entire balance.
        genesis_config.fee_rate_governor = FeeRateGovernor::new(0, 0);
        let (bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let amount = cmp::max(
            bank.get_minimum_balance_for_rent_exemption(0),
            LAMPORTS_PER_SOL,
        );

        // send lamports to accounts 1, 2, and 5 so they are alive,
        // and so we'll have a delta in the next bank
        bank.register_unique_recent_blockhash_for_test();
        bank.transfer(amount, &mint_keypair, &keypair1.pubkey())
            .unwrap();
        bank.transfer(amount, &mint_keypair, &keypair2.pubkey())
            .unwrap();
        bank.transfer(amount, &mint_keypair, &keypair5.pubkey())
            .unwrap();

        // manually freeze the bank to trigger updating the accounts lt hash
        bank.freeze();
        let prev_accounts_lt_hash = bank.accounts_lt_hash.lock().unwrap().clone();

        // save the initial values of the accounts to use for asserts later
        let prev_mint = bank.get_account(&mint_keypair.pubkey());
        let prev_account1 = bank.get_account(&keypair1.pubkey());
        let prev_account2 = bank.get_account(&keypair2.pubkey());
        let prev_account3 = bank.get_account(&keypair3.pubkey());
        let prev_account4 = bank.get_account(&keypair4.pubkey());
        let prev_account5 = bank.get_account(&keypair5.pubkey());

        assert!(prev_mint.is_some());
        assert!(prev_account1.is_some());
        assert!(prev_account2.is_some());
        assert!(prev_account3.is_none());
        assert!(prev_account4.is_none());
        assert!(prev_account5.is_some());

        // These sysvars are also updated, but outside of transaction processing.  This means they
        // will not be in the accounts lt hash cache, but *will* be in the list of modified
        // accounts.  They must be included in the accounts lt hash.
        let sysvars = [
            Pubkey::from_str("SysvarS1otHashes111111111111111111111111111").unwrap(),
            Pubkey::from_str("SysvarC1ock11111111111111111111111111111111").unwrap(),
            Pubkey::from_str("SysvarRecentB1ockHashes11111111111111111111").unwrap(),
            Pubkey::from_str("SysvarS1otHistory11111111111111111111111111").unwrap(),
        ];
        let prev_sysvar_accounts: Vec<_> = sysvars
            .iter()
            .map(|address| bank.get_account(address))
            .collect();

        let bank = {
            let slot = bank.slot() + 1;
            Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), slot)
        };

        // send from account 2 to account 1; account 1 stays alive, account 2 ends up dead
        bank.register_unique_recent_blockhash_for_test();
        bank.transfer(amount, &keypair2, &keypair1.pubkey())
            .unwrap();

        // send lamports to account 4, then turn around and send them to account 3
        // account 3 will be alive, and account 4 will end dead
        bank.register_unique_recent_blockhash_for_test();
        bank.transfer(amount, &mint_keypair, &keypair4.pubkey())
            .unwrap();
        bank.register_unique_recent_blockhash_for_test();
        bank.transfer(amount, &keypair4, &keypair3.pubkey())
            .unwrap();

        // store account 5 into this new bank, unchanged
        bank.store_account(&keypair5.pubkey(), prev_account5.as_ref().unwrap());

        // freeze the bank to trigger updating the accounts lt hash
        bank.freeze();

        let post_accounts_lt_hash = bank.accounts_lt_hash.lock().unwrap().clone();
        let post_mint = bank.get_account(&mint_keypair.pubkey());
        let post_account1 = bank.get_account(&keypair1.pubkey());
        let post_account2 = bank.get_account(&keypair2.pubkey());
        let post_account3 = bank.get_account(&keypair3.pubkey());
        let post_account4 = bank.get_account(&keypair4.pubkey());
        let post_account5 = bank.get_account(&keypair5.pubkey());

        assert!(post_mint.is_some());
        assert!(post_account1.is_some());
        assert!(post_account2.is_none());
        assert!(post_account3.is_some());
        assert!(post_account4.is_none());
        assert!(post_account5.is_some());

        let post_sysvar_accounts: Vec<_> = sysvars
            .iter()
            .map(|address| bank.get_account(address))
            .collect();

        let mut expected_accounts_lt_hash = prev_accounts_lt_hash;
        let mut updater =
            |address: &Pubkey, prev: Option<AccountSharedData>, post: Option<AccountSharedData>| {
                // if there was an alive account, mix out
                if let Some(prev) = prev {
                    let prev_lt_hash = AccountsDb::lt_hash_account(&prev, address);
                    expected_accounts_lt_hash.0.mix_out(&prev_lt_hash.0);
                }

                // mix in the new one
                let post = post.unwrap_or_default();
                let post_lt_hash = AccountsDb::lt_hash_account(&post, address);
                expected_accounts_lt_hash.0.mix_in(&post_lt_hash.0);
            };
        updater(&mint_keypair.pubkey(), prev_mint, post_mint);
        updater(&keypair1.pubkey(), prev_account1, post_account1);
        updater(&keypair2.pubkey(), prev_account2, post_account2);
        updater(&keypair3.pubkey(), prev_account3, post_account3);
        updater(&keypair4.pubkey(), prev_account4, post_account4);
        updater(&keypair5.pubkey(), prev_account5, post_account5);
        for (i, sysvar) in sysvars.iter().enumerate() {
            updater(
                sysvar,
                prev_sysvar_accounts[i].clone(),
                post_sysvar_accounts[i].clone(),
            );
        }

        // now make sure the accounts lt hashes match
        let expected = expected_accounts_lt_hash.0.checksum();
        let actual = post_accounts_lt_hash.0.checksum();
        assert_eq!(
            expected, actual,
            "accounts_lt_hash, expected: {expected}, actual: {actual}",
        );
    }

    /// Ensure that the accounts lt hash is correct for slot 0
    ///
    /// This test does a simple transfer in slot 0 so that a primordial account is modified.
    ///
    /// Slot 0 is special because primordial accounts have no previous accounts lt hash entry.
    #[test_case(Features::None; "no features")]
    #[test_case(Features::All; "all features")]
    fn test_slot0_accounts_lt_hash(features: Features) {
        let (genesis_config, mint_keypair) = genesis_config_with(features);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        // ensure this bank is for slot 0, otherwise this test doesn't actually do anything...
        assert_eq!(bank.slot(), 0);

        // process a transaction that modifies a primordial account
        bank.transfer(LAMPORTS_PER_SOL, &mint_keypair, &Pubkey::new_unique())
            .unwrap();

        // manually freeze the bank to trigger updating the accounts lt hash
        bank.freeze();
        let actual_accounts_lt_hash = bank.accounts_lt_hash.lock().unwrap().clone();

        // ensure the actual accounts lt hash matches the value calculated from the index
        let calculated_accounts_lt_hash = bank
            .rc
            .accounts
            .accounts_db
            .calculate_accounts_lt_hash_at_startup_from_index(&bank.ancestors);
        assert_eq!(actual_accounts_lt_hash, calculated_accounts_lt_hash);
    }

    #[test_case(Features::None; "no features")]
    #[test_case(Features::All; "all features")]
    fn test_calculate_accounts_lt_hash_at_startup_from_index(features: Features) {
        let (genesis_config, mint_keypair) = genesis_config_with(features);
        let (mut bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let amount = cmp::max(
            bank.get_minimum_balance_for_rent_exemption(0),
            LAMPORTS_PER_SOL,
        );

        // create some banks with some modified accounts so that there are stored accounts
        // (note: the number of banks and transfers are arbitrary)
        for _ in 0..7 {
            let slot = bank.slot() + 1;
            bank = Bank::new_from_parent_with_bank_forks(
                &bank_forks,
                bank,
                SlotLeader::default(),
                slot,
            );
            for _ in 0..13 {
                bank.register_unique_recent_blockhash_for_test();
                // note: use a random pubkey here to ensure accounts
                // are spread across all the index bins
                bank.transfer(amount, &mint_keypair, &pubkey::new_rand())
                    .unwrap();
            }
            bank.freeze();
        }
        let expected_accounts_lt_hash = bank.accounts_lt_hash.lock().unwrap().clone();

        // root the bank and flush the accounts write cache to disk
        // (this more accurately simulates startup, where accounts are in storages on disk)
        bank.squash();
        bank.force_flush_accounts_cache();

        // call the fn that calculates the accounts lt hash at startup, then ensure it matches
        let calculated_accounts_lt_hash = bank
            .rc
            .accounts
            .accounts_db
            .calculate_accounts_lt_hash_at_startup_from_index(&bank.ancestors);
        assert_eq!(expected_accounts_lt_hash, calculated_accounts_lt_hash);
    }

    const INDEX_LIMIT_THRESHOLD: IndexLimit = IndexLimit::Threshold(IndexLimitThreshold {
        num_bytes: 25_000_000_000,
        num_entries_overhead: DEFAULT_NUM_ENTRIES_OVERHEAD,
        num_entries_to_evict: DEFAULT_NUM_ENTRIES_TO_EVICT,
    });

    #[test_matrix(
        [Features::None, Features::All],
        [INDEX_LIMIT_THRESHOLD, IndexLimit::InMemOnly]
    )]
    fn test_verify_accounts_lt_hash_at_startup(
        features: Features,
        accounts_index_limit: IndexLimit,
    ) {
        let (mut genesis_config, mint_keypair) = genesis_config_with(features);
        // This test requires zero fees so that we can easily transfer an account's entire balance.
        genesis_config.fee_rate_governor = FeeRateGovernor::new(0, 0);
        let (mut bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let amount = cmp::max(
            bank.get_minimum_balance_for_rent_exemption(0),
            LAMPORTS_PER_SOL,
        );

        // Write to this pubkey multiple times, so there are guaranteed duplicates in the storages.
        let duplicate_pubkey = pubkey::new_rand();

        // create some banks with some modified accounts so that there are stored accounts
        // (note: the number of banks and transfers are arbitrary)
        for _ in 0..9 {
            let slot = bank.slot() + 1;
            let leader = *bank.leader();
            bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, leader, slot);
            for _ in 0..3 {
                bank.register_unique_recent_blockhash_for_test();
                bank.transfer(amount, &mint_keypair, &pubkey::new_rand())
                    .unwrap();
                bank.register_unique_recent_blockhash_for_test();
                bank.transfer(amount, &mint_keypair, &duplicate_pubkey)
                    .unwrap();
            }

            // flush the write cache to disk to ensure there are duplicates across the storages
            bank.fill_bank_with_ticks_for_tests();
            bank.squash();
            bank.force_flush_accounts_cache();
        }

        // Create a few more storages to exercise the zero lamport duplicates handling during
        // generate_index(), which is used for the lattice-based accounts verification.
        // There needs to be accounts that only have a single duplicate (i.e. there are only two
        // versions of the accounts), and toggle between non-zero and zero lamports.
        // One account will go zero -> non-zero, and the other will go non-zero -> zero.
        let num_accounts = 2;
        let accounts: Vec<_> = iter::repeat_with(Keypair::new).take(num_accounts).collect();
        for i in 0..num_accounts {
            let slot = bank.slot() + 1;
            let leader = *bank.leader();
            bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, leader, slot);
            bank.register_unique_recent_blockhash_for_test();

            // transfer into the accounts so they start with a non-zero balance
            for account in &accounts {
                bank.transfer(amount, &mint_keypair, &account.pubkey())
                    .unwrap();
                assert_ne!(bank.get_balance(&account.pubkey()), 0);
            }

            // then transfer *out* all the lamports from one of 'em
            bank.transfer(
                bank.get_balance(&accounts[i].pubkey()),
                &accounts[i],
                &pubkey::new_rand(),
            )
            .unwrap();
            assert_eq!(bank.get_balance(&accounts[i].pubkey()), 0);

            // flush the write cache to disk to ensure the storages match the accounts written here
            bank.fill_bank_with_ticks_for_tests();
            bank.squash();
            bank.force_flush_accounts_cache();
        }
        bank.set_block_id(Some(BlockId::default()));

        // verification happens at startup, so mimic the behavior by loading from a snapshot
        let bank_snapshots_dir = TempDir::new().unwrap();
        let snapshot_archives_dir = TempDir::new().unwrap();
        let snapshot_config = SnapshotConfig {
            full_snapshot_archives_dir: snapshot_archives_dir.path().to_path_buf(),
            incremental_snapshot_archives_dir: snapshot_archives_dir.path().to_path_buf(),
            bank_snapshots_dir: bank_snapshots_dir.path().to_path_buf(),
            ..SnapshotConfig::default()
        };
        let snapshot =
            snapshot_bank_utils::bank_to_full_snapshot_archive(&snapshot_config, &bank).unwrap();
        let (_accounts_tempdir, accounts_dir) = snapshot_utils::create_tmp_accounts_dir_for_tests();
        let accounts_index_config = AccountsIndexConfig {
            index_limit: accounts_index_limit,
            ..ACCOUNTS_INDEX_CONFIG_FOR_TESTING
        };
        let accounts_db_config = AccountsDbConfig {
            index: Some(accounts_index_config),
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let roundtrip_bank = snapshot_bank_utils::bank_from_snapshot_archives(
            &[accounts_dir],
            &snapshot,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();

        // Correctly calculating the accounts lt hash in Bank::new_from_snapshot() depends on the
        // bank being frozen.  This is so we don't call `update_accounts_lt_hash()` twice on the
        // same bank!
        assert!(roundtrip_bank.is_frozen());

        assert_eq!(roundtrip_bank, *bank);
    }

    /// Ensure that the snapshot hash is correct
    #[test_case(Features::None; "no features")]
    #[test_case(Features::All; "all features")]
    fn test_snapshots(features: Features) {
        let (genesis_config, mint_keypair) = genesis_config_with(features);
        let (mut bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let amount = cmp::max(
            bank.get_minimum_balance_for_rent_exemption(0),
            LAMPORTS_PER_SOL,
        );

        // create some banks with some modified accounts so that there are stored accounts
        // (note: the number of banks is arbitrary)
        for _ in 0..3 {
            let slot = bank.slot() + 1;
            let leader = *bank.leader();
            bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, leader, slot);
            bank.register_unique_recent_blockhash_for_test();
            bank.transfer(amount, &mint_keypair, &pubkey::new_rand())
                .unwrap();
            bank.fill_bank_with_ticks_for_tests();
            bank.squash();
            bank.force_flush_accounts_cache();
        }
        bank.set_block_id(Some(BlockId::default()));

        let bank_snapshots_dir = TempDir::new().unwrap();
        let snapshot_archives_dir = TempDir::new().unwrap();
        let snapshot_config = SnapshotConfig {
            full_snapshot_archives_dir: snapshot_archives_dir.path().to_path_buf(),
            incremental_snapshot_archives_dir: snapshot_archives_dir.path().to_path_buf(),
            bank_snapshots_dir: bank_snapshots_dir.path().to_path_buf(),
            ..SnapshotConfig::default()
        };
        let snapshot =
            snapshot_bank_utils::bank_to_full_snapshot_archive(&snapshot_config, &bank).unwrap();
        let (_accounts_tempdir, accounts_dir) = snapshot_utils::create_tmp_accounts_dir_for_tests();
        let roundtrip_bank = snapshot_bank_utils::bank_from_snapshot_archives(
            &[accounts_dir],
            &snapshot,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            ACCOUNTS_DB_CONFIG_FOR_TESTING,
            None,
            Arc::default(),
        )
        .unwrap();

        assert_eq!(roundtrip_bank, *bank);
    }

    /// Ensure enqueue_off_chain_accounts_lt_hash_updates() catches duplicates in debug mode.
    #[should_panic(expected = "duplicate accounts were enqueued for hashing")]
    #[test_case(Features::None; "no features")]
    #[test_case(Features::All; "all features")]
    fn test_enqueue_off_chain_accounts_lt_hash_updates_catches_duplicates(features: Features) {
        use rand::seq::SliceRandom as _;
        let (genesis_config, _) = genesis_config_with(features);
        let bank = Bank::new_for_tests(&genesis_config);

        let pubkey1 = pubkey::new_rand();
        let pubkey2 = pubkey::new_rand();
        let pubkey3 = pubkey::new_rand();

        let mut accounts = [
            // one version of pubkey1
            (&pubkey1, &AccountSharedData::empty(11, &Pubkey::default())),
            // two versions of pubkey2
            (&pubkey2, &AccountSharedData::empty(21, &Pubkey::default())),
            (&pubkey2, &AccountSharedData::empty(22, &Pubkey::default())),
            // three versions of pubkey3
            (&pubkey3, &AccountSharedData::empty(31, &Pubkey::default())),
            (&pubkey3, &AccountSharedData::empty(32, &Pubkey::default())),
            (&pubkey3, &AccountSharedData::empty(33, &Pubkey::default())),
        ];
        accounts.shuffle(&mut rand::rng());

        bank.store_accounts((bank.slot(), accounts.as_slice()), None);
    }

    #[test]
    fn test_deduplicate_account_updates() {
        let address = Pubkey::new_unique();
        let async_progress1 = Arc::new(AccountsLtHashAsyncProgress::new());
        let async_progress2 = Arc::new(AccountsLtHashAsyncProgress::new());
        let mut banks_updates = BanksUpdates::default();

        // Account for two states per queued update, as `enqueue_for_dedup()` does.
        async_progress1
            .num_states_pending
            .fetch_add(4, Ordering::Relaxed);
        async_progress2
            .num_states_pending
            .fetch_add(2, Ordering::Relaxed);

        banks_updates.insert(QueuedAccountsLtHashUpdate {
            async_progress: Arc::clone(&async_progress1),
            inner: AccountsLtHashUpdate::new(
                address,
                Some(AccountSharedData::empty(11, &Pubkey::default())),
                Some(AccountSharedData::empty(12, &Pubkey::default())),
            ),
        });
        // An update for the same account; should be deduplicated.
        banks_updates.insert(QueuedAccountsLtHashUpdate {
            async_progress: Arc::clone(&async_progress1),
            inner: AccountsLtHashUpdate::new(
                address,
                Some(AccountSharedData::empty(12, &Pubkey::default())),
                Some(AccountSharedData::empty(13, &Pubkey::default())),
            ),
        });
        // An update for the same account, but in a different slot/bank;
        // should *NOT* be deduplicated.
        banks_updates.insert(QueuedAccountsLtHashUpdate {
            async_progress: Arc::clone(&async_progress2),
            inner: AccountsLtHashUpdate::new(
                address,
                Some(AccountSharedData::empty(21, &Pubkey::default())),
                Some(AccountSharedData::empty(22, &Pubkey::default())),
            ),
        });

        assert_eq!(banks_updates.banks.len(), 2);
        let bank1 = banks_updates
            .banks
            .iter()
            .find(|bank| Arc::ptr_eq(&bank.async_progress, &async_progress1))
            .unwrap();
        assert_eq!(bank1.dedup_map.len(), 1);
        let update = &bank1.dedup_map[&address];
        assert_eq!(update.prev_account.as_ref().unwrap().lamports(), 11);
        assert_eq!(update.curr_account.as_ref().unwrap().lamports(), 13);

        assert_eq!(bank1.num_duplicates, 1);
        assert_eq!(
            async_progress1.num_states_pending.load(Ordering::Relaxed),
            4
        );

        banks_updates.send_all(&accounts_lt_hash_manager().thread_pool);
        let deadline = Instant::now() + Duration::from_secs(10);
        for async_progress in [&async_progress1, &async_progress2] {
            while async_progress.num_states_pending.load(Ordering::Relaxed) > 0 {
                assert!(Instant::now() < deadline, "states stay pending");
                thread::yield_now();
            }
        }
    }

    // Assumes SIMD lanes (num_lanes > 1), which only x86_64 has.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_chunk_splitter() {
        const SHORT_LEN: usize = 100;
        const HEAVY_LEN: usize = 2000;
        let state = |data_len| AccountState {
            address: Pubkey::new_unique(),
            account: AccountSharedData::new_with_data(1, vec![0; data_len], &Pubkey::default()),
        };
        let num_lanes = batch::num_lanes();
        let mut splitter = ChunkSplitter::new([1, 3]);
        let mut push = |mix, data_len| {
            let job = splitter.push(mix, state(data_len));
            job.map(|job| job.len())
        };
        for _ in 1..num_lanes {
            assert_eq!(push(MixDirection::In, SHORT_LEN), None);
        }
        assert_eq!(push(MixDirection::Out, HEAVY_LEN), None);
        assert_eq!(push(MixDirection::In, SHORT_LEN), Some(num_lanes));
        assert_eq!(push(MixDirection::Out, HEAVY_LEN), None);
        assert_eq!(push(MixDirection::Out, HEAVY_LEN), Some(3));
        assert_eq!(push(MixDirection::Out, SHORT_LEN), None);
        let rest: Vec<_> = splitter
            .finish()
            .map(|(states, mix)| (matches!(mix, MixDirection::In), states.len()))
            .collect();
        assert_eq!(rest, [(false, 1)]);
    }

    /// A transaction writes the leader's accounts, then freeze deposits fees into
    /// them. The same accounts thus take the queued and the spawned path.
    #[test_case(Features::None; "no features")]
    #[test_case(Features::All; "all features")]
    fn test_accounts_lt_hash_with_fees_into_written_accounts(features: Features) {
        let (genesis_config, mint_keypair) = genesis_config_with(features);
        let mut bank = Bank::new_for_tests(&genesis_config);
        bank.set_fee_structure(&FeeStructure {
            lamports_per_signature: 5000,
            ..FeeStructure::default()
        });
        let (bank, bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let leader = *bank.leader();
        let slot = bank.slot() + 1;
        let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, leader, slot);

        for address in [leader.id, leader.vote_address] {
            bank.register_unique_recent_blockhash_for_test();
            bank.transfer(LAMPORTS_PER_SOL, &mint_keypair, &address)
                .unwrap();
        }
        let leader_balance =
            |bank: &Bank| bank.get_balance(&leader.id) + bank.get_balance(&leader.vote_address);
        let balance_before_freeze = leader_balance(&bank);
        bank.freeze();
        assert!(
            leader_balance(&bank) > balance_before_freeze,
            "freeze must deposit fees into the leader's accounts",
        );

        let calculated_accounts_lt_hash = bank
            .rc
            .accounts
            .accounts_db
            .calculate_accounts_lt_hash_at_startup_from_index(&bank.ancestors);
        assert_eq!(
            *bank.accounts_lt_hash.lock().unwrap(),
            calculated_accounts_lt_hash,
        );
    }

    #[test]
    fn test_pipeline_matches_serial_hash() {
        let owner = Pubkey::default();
        let mut accounts: Vec<_> = (0..64).map(|_| (Pubkey::new_unique(), None)).collect();
        let async_progress = Arc::new(AccountsLtHashAsyncProgress::new());
        let mut expected_lt_hash = LtHash::identity();
        // Rewrite every account once per round, in a bank's phases: spawn at setup,
        // queue for transactions, spawn at freeze.
        for (round, spawn) in (1..).zip([true, false, false, true]) {
            let updates: Vec<_> = accounts
                .iter_mut()
                .enumerate()
                .map(|(index, (address, last_version))| {
                    // Spread sizes from 0.5KiB to 128KiB, since dispatch may treat large
                    // accounts apart.
                    let data_len = 512 << (index % 9);
                    let curr = AccountSharedData::new_with_data(round, vec![0; data_len], &owner);
                    AccountsLtHashUpdate::new(
                        *address,
                        last_version.replace(curr.clone()),
                        Some(curr),
                    )
                })
                .collect();
            // Hash the same updates serially, for reference.
            for update in &updates {
                if let Some(prev_account) = &update.prev_account {
                    let lt_hash = AccountsDb::lt_hash_account(prev_account, &update.address);
                    expected_lt_hash.mix_out(&lt_hash.0);
                }
                if let Some(curr_account) = &update.curr_account {
                    let lt_hash = AccountsDb::lt_hash_account(curr_account, &update.address);
                    expected_lt_hash.mix_in(&lt_hash.0);
                }
            }
            if spawn {
                async_progress.add_deduped_count(2 * updates.len());
                async_progress.send_chunked(
                    &accounts_lt_hash_manager().thread_pool,
                    updates,
                    [batch::num_lanes(), OFF_CHAIN_CHUNK_LEN],
                );
            } else {
                async_progress.enqueue_for_dedup(updates.len(), updates);
            }
        }

        let mut lt_hash = LtHash::identity();
        async_progress.finish(&mut lt_hash);
        assert_eq!(lt_hash, expected_lt_hash);
    }

    /// Ensure freelist respects max size.
    #[test]
    fn test_freelist_max_capacity() {
        type Container = ahash::HashSet<u64>;

        // This test uses a hashbrown container, which has some special power-of-two sizing plus
        // a buffer.  So create the container first, and use that to derive the max capacity.
        let container = Container::with_capacity(77);

        let max_capacity = container.capacity();
        let max_bytes = max_capacity * size_of::<u64>();
        let mut freelist = HashSetFreelist::new(10, Some(max_bytes));

        // pushing a container that is too big will not actually push
        freelist.try_push(Container::with_capacity(max_capacity + 1));
        let stats0 = freelist.stats();
        assert_eq!(stats0.num_containers, 0);
        assert_eq!(stats0.capacity_elems, 0);
        assert_eq!(stats0.capacity_bytes, 0);

        // pushing a container that is not too big will actually push
        freelist.try_push(container);
        let stats1 = freelist.stats();
        assert_eq!(stats1.num_containers, 1);
        assert_eq!(stats1.capacity_elems, max_capacity);
        assert_eq!(stats1.capacity_bytes, max_bytes);

        // pushing a container that would exceed capacity will not push
        freelist.try_push(Container::with_capacity(1));
        assert_eq!(freelist.stats(), stats1);

        // ...but, if we remove the limit, push should work again
        freelist.max_capacity = None;
        let container = Container::with_capacity(1);
        let container_capacity = container.capacity();
        freelist.try_push(container);
        let stats2 = freelist.stats();
        assert_eq!(stats2.num_containers, 2);
        assert_eq!(stats2.capacity_elems, max_capacity + container_capacity);
        assert_eq!(
            stats2.capacity_bytes,
            max_bytes + container_capacity * size_of::<u64>(),
        );
    }

    /// Ensure concurrent pushes do not exceed the freelist's max capacity.
    #[test]
    fn test_freelist_concurrent_push() {
        // This test uses a hashbrown container, which has some special power-of-two sizing plus
        // a buffer.  So create the container first, and use that to derive the max capacity.
        let container = ahash::HashSet::<u64>::with_capacity(77);

        let num_threads = 16;
        let barrier = Arc::new(Barrier::new(num_threads));
        let max_capacity = container.capacity();
        let max_bytes = max_capacity * size_of::<u64>();
        let freelist = Arc::new(HashSetFreelist::new(num_threads, Some(max_bytes)));

        let threads: Vec<_> = iter::repeat_with(|| {
            let container = container.clone();
            let freelist = Arc::clone(&freelist);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                freelist.try_push(container);
            })
        })
        .take(num_threads)
        .collect();

        for thread in threads {
            thread.join().unwrap();
        }

        let stats = freelist.stats();
        assert_eq!(stats.num_containers, 1);
        assert_eq!(stats.capacity_elems, max_capacity);
        assert_eq!(stats.capacity_bytes, max_bytes);
    }
}
