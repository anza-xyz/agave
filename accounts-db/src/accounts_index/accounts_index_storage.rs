use {
    super::{
        AccountsIndexConfig, DiskIndexValue, IndexLimit, IndexValue, Startup,
        bucket_map_holder::BucketMapHolder, in_mem_accounts_index::InMemAccountsIndex,
    },
    crate::{accounts_index, waitable_condvar::WaitableCondvar},
    std::{
        fmt::Debug,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{Builder, JoinHandle},
    },
};

/// Manages the lifetime of the background processing threads.
pub struct AccountsIndexStorage<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>> {
    _bg_threads: Option<BgThreads>,

    pub storage: Arc<BucketMapHolder<T, U>>,
    pub in_mem: Box<[Arc<InMemAccountsIndex<T, U>>]>,
}

impl<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>> Debug for AccountsIndexStorage<T, U> {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

/// low-level managing the bg threads
struct BgThreads {
    exit: Arc<AtomicBool>,
    handles: Option<Vec<JoinHandle<()>>>,
    wait: Arc<WaitableCondvar>,
}

impl Drop for BgThreads {
    fn drop(&mut self) {
        self.exit.store(true, Ordering::Relaxed);
        self.wait.notify_all();
        if let Some(handles) = self.handles.take() {
            handles
                .into_iter()
                .for_each(|handle| handle.join().unwrap());
        }
    }
}

impl BgThreads {
    fn new<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>>(
        storage: &Arc<BucketMapHolder<T, U>>,
        in_mem: &[Arc<InMemAccountsIndex<T, U>>],
        exit: Arc<AtomicBool>,
    ) -> Self {
        // stop signal used for THIS batch of bg threads
        let local_exit = Arc::new(AtomicBool::default());
        let handles = Some(
            (0..storage.threads)
                .map(|idx| {
                    // the first thread we start is special
                    let can_advance_age = idx == 0;
                    let storage_ = Arc::clone(storage);
                    let local_exit = local_exit.clone();
                    let system_exit = exit.clone();
                    let in_mem_ = in_mem.to_vec();

                    // note that using rayon here causes us to exhaust # rayon threads and many tests running in parallel deadlock
                    Builder::new()
                        .name(format!("solIdxFlusher{idx:02}"))
                        .spawn(move || {
                            storage_.background(
                                vec![local_exit, system_exit],
                                in_mem_,
                                can_advance_age,
                            );
                        })
                        .unwrap()
                })
                .collect(),
        );

        BgThreads {
            exit: local_exit,
            handles,
            wait: Arc::clone(&storage.wait_dirty_or_aged),
        }
    }
}

impl<T: IndexValue, U: DiskIndexValue + From<T> + Into<T>> AccountsIndexStorage<T, U> {
    /// startup=true causes:
    ///      in mem to act in a way that flushes to disk asap
    /// startup=false is 'normal' operation
    pub(crate) fn set_startup(&self, startup: Startup) {
        let is_startup = startup != Startup::Normal;
        self.storage.set_startup(is_startup);
    }

    /// Passing `None` for `flusher_exit` skips the stats thread and panics
    /// if the index needs a disk flusher.
    pub fn new(
        bins: usize,
        config: &AccountsIndexConfig,
        flusher_exit: Option<Arc<AtomicBool>>,
    ) -> Self {
        let num_threads = match config.index_limit {
            // An in-memory index only needs a thread to report stats.
            IndexLimit::InMemOnly => usize::from(flusher_exit.is_some()),
            IndexLimit::Threshold(_) => {
                assert!(
                    flusher_exit.is_some(),
                    "disk index requires a background flusher"
                );
                config
                    .num_flush_threads
                    .unwrap_or_else(accounts_index::default_num_flush_threads)
                    .get()
            }
        };
        let storage = Arc::new(BucketMapHolder::new(bins, config, num_threads));

        let num_initial_accounts = config.num_initial_accounts;
        let in_mem: Box<_> = (0..bins)
            .map(|bin| Arc::new(InMemAccountsIndex::new(&storage, bin, num_initial_accounts)))
            .collect();

        Self {
            _bg_threads: flusher_exit.map(|exit| BgThreads::new(&storage, &in_mem, exit)),
            storage,
            in_mem,
        }
    }
}
