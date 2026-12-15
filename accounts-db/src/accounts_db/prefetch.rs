//! Loads accounts into the read cache before the critical path needs them.
//!
//! Callers write pubkeys into a queue. One thread takes them and skips accounts that are cached or
//! already being read. It reads the rest from storage on io_uring and stores them in the read
//! cache. Without io_uring there is no prefetch.

// Only the io_uring prefetcher uses the db's half of the protocol
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(target_os = "linux")]
mod ring_prefetcher;
mod stats;

use {
    super::{AccountInfoAccountsIndex, AccountsDb},
    crate::{
        account_storage::{AccountStorage, LoadedAccountAccessor},
        accounts_cache::AccountsCache,
        ancestors::Ancestors,
        is_zero_lamport::IsZeroLamport,
        read_only_accounts_cache::ReadOnlyAccountsCache,
    },
    log::*,
    shaq::mpmc::Producer,
    solana_account::AccountSharedData,
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    stats::{PrefetchAccountsStats, PrefetchAccountsStatsSub},
    std::{
        fmt,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
    },
};
#[cfg(target_os = "linux")]
use {
    ring_prefetcher::RingPrefetcher,
    shaq::mpmc,
    std::{sync::mpsc, thread},
};

/// Pubkeys waiting for the prefetch thread. New pubkeys are dropped when it is full. It holds about
/// ten times the largest batch seen on mainnet (~1.5K pubkeys). Most pubkeys are cached and skipped
/// in well under a microsecond, so a full queue drains in a few ms. Pubkeys that wait longer would
/// lose to the critical path anyway.
const MAX_QUEUED_PUBKEYS: usize = 16 * 1024;

impl AccountsDb {
    /// Loads `pubkeys` into the read cache on the prefetch thread so the critical path finds them
    /// there. Call in the order the accounts will be used, such as once per transaction.
    ///
    /// The caller only copies `pubkeys` into a queue and never waits. They are dropped if the queue
    /// is full or there is no prefetch thread.
    ///
    /// Accounts in the write cache are skipped because they are already in memory. Every other
    /// version is rooted, so the newest one is loaded.
    pub fn prefetch_accounts(&self, pubkeys: &[Pubkey]) {
        let stats = &self.prefetcher.stats;
        let Some(producer) = self.prefetcher.producer_if_running() else {
            stats
                .num_disconnected
                .fetch_add(pubkeys.len() as u64, Ordering::Relaxed);
            return;
        };
        if !producer.try_write_slice(pubkeys) {
            stats
                .num_dropped
                .fetch_add(pubkeys.len() as u64, Ordering::Relaxed);
        }
    }
}

pub struct AccountsPrefetcher {
    /// The prefetch thread's queue and handle. `None` when there is no prefetch thread.
    thread: Option<(Producer<Pubkey>, JoinHandle<()>)>,
    /// Set on drop to stop the thread, since the queue cannot be closed
    exit: Arc<AtomicBool>,
    /// Separate from `load_account_stats` so prefetch reads do not count as critical path misses
    pub stats: Arc<PrefetchAccountsStats>,
}

impl AccountsPrefetcher {
    /// Starts the prefetch thread if `enabled` and its io_uring can be set up. Without it every
    /// pubkey is dropped as disconnected.
    ///
    /// Dropping this stops the thread and waits for it to finish its reads.
    pub fn new(db: PrefetchDb, enabled: bool) -> Self {
        let exit = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(PrefetchAccountsStats::default());
        let thread = if enabled {
            start_prefetch_thread(db, Arc::clone(&stats), Arc::clone(&exit))
        } else {
            None
        };
        Self {
            thread,
            exit,
            stats,
        }
    }

    /// Reports the stats, unless prefetch is disabled or could not start
    pub fn report_stats(&self) {
        if self.thread.is_some() {
            self.stats.report();
        }
    }

    /// The queue of the prefetch thread. `None` if there is no thread or it stopped on an error,
    /// since nothing would read the queue.
    fn producer_if_running(&self) -> Option<&Producer<Pubkey>> {
        match &self.thread {
            Some((producer, thread_handle)) if !thread_handle.is_finished() => Some(producer),
            _ => None,
        }
    }
}

// Hand written because `AccountsDb` derives `Debug` and the queue's `Producer` has none
impl fmt::Debug for AccountsPrefetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountsPrefetcher")
            .field("has_thread", &self.thread.is_some())
            .field("stats", &self.stats)
            .finish()
    }
}

impl Drop for AccountsPrefetcher {
    fn drop(&mut self) {
        self.exit.store(true, Ordering::Relaxed);
        if let Some((_, thread_handle)) = self.thread.take()
            && thread_handle.join().is_err()
        {
            error!("prefetch thread panicked");
        }
    }
}

/// Starts the prefetch thread and returns its queue. `None` if its ring cannot be set up.
#[cfg(target_os = "linux")]
fn start_prefetch_thread(
    db: PrefetchDb,
    stats: Arc<PrefetchAccountsStats>,
    exit: Arc<AtomicBool>,
) -> Option<(Producer<Pubkey>, JoinHandle<()>)> {
    let (producer, consumer) = mpmc::pair(MAX_QUEUED_PUBKEYS).expect("prefetch queue");
    // the thread sets up its own ring and reports whether that worked
    let (started_sender, started_receiver) = mpsc::sync_channel(1);
    let thread_handle = thread::Builder::new()
        .name("solAcctPrefetch".to_string())
        .spawn(move || {
            let ring_prefetcher = match RingPrefetcher::new(db, stats) {
                Ok(ring_prefetcher) => ring_prefetcher,
                Err(err) => {
                    warn!("no prefetch: {err}");
                    _ = started_sender.send(false);
                    return;
                }
            };
            _ = started_sender.send(true);
            ring_prefetcher.run(&consumer, &exit);
        })
        .expect("spawn prefetch thread");
    let started = started_receiver.recv().unwrap_or(false);
    started.then_some((producer, thread_handle))
}

/// Without io_uring there is no prefetch
#[cfg(not(target_os = "linux"))]
fn start_prefetch_thread(
    _db: PrefetchDb,
    _stats: Arc<PrefetchAccountsStats>,
    _exit: Arc<AtomicBool>,
) -> Option<(Producer<Pubkey>, JoinHandle<()>)> {
    None
}

/// The parts of `AccountsDb` the prefetch thread uses
pub struct PrefetchDb {
    pub accounts_index: Arc<AccountInfoAccountsIndex>,
    pub storage: Arc<AccountStorage>,
    pub accounts_cache: Arc<AccountsCache>,
    pub read_only_accounts_cache: Arc<ReadOnlyAccountsCache>,
}

/// The account a read is for
pub(super) struct AccountRead {
    pub(super) pubkey: Pubkey,
    pub(super) slot: Slot,
    /// where the account is stored, which keeps its file open until the read completes
    pub(super) accessor: LoadedAccountAccessor,
}

/// Pubkeys being prefetched, from `start` until `finish`
#[derive(Default)]
struct PrefetchesInFlight(ahash::HashSet<Pubkey>);

impl PrefetchesInFlight {
    /// Marks `pubkey` in flight and returns the read of its newest version. `None` if it is
    /// cached, already in flight or not in the index.
    fn start(
        &mut self,
        db: &PrefetchDb,
        pubkey: Pubkey,
        pass_stats: &mut PrefetchAccountsStatsSub,
    ) -> Option<AccountRead> {
        if db.accounts_cache.contains_pubkey(&pubkey)
            || db.read_only_accounts_cache.contains_key(&pubkey)
        {
            pass_stats.num_skipped_cached += 1;
            return None;
        }
        if !self.0.insert(pubkey) {
            pass_stats.num_skipped_outstanding += 1;
            return None;
        }
        // Storages are removed only after the index stops referring to them, so the storage is
        // present under the index entry's lock
        let Some((slot, accessor)) = db.accounts_index.get_with_and_then(
            &pubkey,
            &Ancestors::default(),
            true,
            |slot_list_item| {
                (
                    slot_list_item.slot(),
                    db.storage.get_account_accessor(slot_list_item),
                )
            },
        ) else {
            self.0.remove(&pubkey);
            pass_stats.num_not_in_index += 1;
            return None;
        };
        pass_stats.num_issued += 1;
        Some(AccountRead {
            pubkey,
            slot,
            accessor,
        })
    }

    /// Stores a completed read's account, or `None` if there is nothing to store, if it is still
    /// the newest version. The pubkey leaves the in-flight set, or it could never be prefetched
    /// again.
    fn finish(
        &mut self,
        db: &PrefetchDb,
        pubkey: Pubkey,
        slot: Slot,
        account: Option<AccountSharedData>,
        pass_stats: &mut PrefetchAccountsStatsSub,
    ) {
        // `do_load` does not cache zero lamport accounts either
        if let Some(account) = account
            && !account.is_zero_lamport()
        {
            // Stores under the index entry's lock while `slot` is newest, like `do_load`
            let already_cached = db.accounts_index.if_newest_and_then(&pubkey, slot, || {
                let already_cached = db.read_only_accounts_cache.contains_key(&pubkey);
                if !already_cached {
                    db.read_only_accounts_cache.store(pubkey, slot, account);
                }
                already_cached
            });
            match already_cached {
                Some(false) => pass_stats.num_stored += 1,
                Some(true) => pass_stats.num_already_cached += 1,
                // a newer version was stored since the read started
                None => {}
            }
        }
        self.0.remove(&pubkey);
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of `db` a prefetch thread uses
    fn new_prefetch_db(db: &AccountsDb) -> PrefetchDb {
        PrefetchDb {
            accounts_index: Arc::clone(&db.accounts_index),
            storage: Arc::clone(&db.storage),
            accounts_cache: Arc::clone(&db.accounts_cache),
            read_only_accounts_cache: Arc::clone(&db.read_only_accounts_cache),
        }
    }

    #[test]
    fn test_start_prefetch_skips_in_flight() {
        let db = AccountsDb::default_for_tests();
        let pubkey = Pubkey::new_unique();
        let account = AccountSharedData::new_with_data(42, vec![0; 1], &Pubkey::default());
        db.store_for_tests((0, &[(&pubkey, &account)][..]));
        db.add_root_and_flush_write_cache(0);
        let prefetch_db = new_prefetch_db(&db);
        let mut in_flight = PrefetchesInFlight::default();
        let mut pass_stats = PrefetchAccountsStatsSub::default();

        assert!(
            in_flight
                .start(&prefetch_db, pubkey, &mut pass_stats)
                .is_some()
        );

        // still in flight, so not started again
        assert!(
            in_flight
                .start(&prefetch_db, pubkey, &mut pass_stats)
                .is_none()
        );

        // once finished, it is started again
        in_flight.finish(&prefetch_db, pubkey, 0, None, &mut pass_stats);
        assert!(
            in_flight
                .start(&prefetch_db, pubkey, &mut pass_stats)
                .is_some()
        );
    }

    #[test]
    fn test_start_prefetch_not_in_index() {
        let db = AccountsDb::default_for_tests();
        let prefetch_db = new_prefetch_db(&db);
        let pubkey = Pubkey::new_unique();
        let mut in_flight = PrefetchesInFlight::default();
        let mut pass_stats = PrefetchAccountsStatsSub::default();

        assert!(
            in_flight
                .start(&prefetch_db, pubkey, &mut pass_stats)
                .is_none()
        );
        // nothing to read, so nothing is left in flight
        assert!(in_flight.is_empty());
    }
}
