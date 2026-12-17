use {
    crate::{
        vote_history::VoteHistoryError,
        vote_history_storage::{SavedVoteHistoryVersions, VoteHistoryStorage},
    },
    solana_clock::Slot,
    std::{
        fmt::Display,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread::{self, Builder, JoinHandle, sleep},
        time::{Duration, Instant},
    },
};

#[derive(Debug)]
pub(crate) struct FlushError {
    history_root_slot: Slot,
    last_flush_slot: Slot,
    pub(crate) err: VoteHistoryError,
}

impl Display for FlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            history_root_slot,
            last_flush_slot,
            err,
        } = self;
        write!(
            f,
            "Flushing vote history to disk for slot: {history_root_slot} failed with {err}."
        )?;
        write!(f, "Last successful flush was for slot: {last_flush_slot}.")?;
        write!(f, "{DOC_MSG}")
    }
}

/// The latest signed vote history that has not been written to storage yet.
pub(crate) struct PendingVoteHistory {
    storage: Arc<dyn VoteHistoryStorage>,
    pending: Mutex<Pending>,
    disk_io_lock: Mutex<()>,
    last_flush_slot: LastFlushSlot,
}

impl PendingVoteHistory {
    pub(crate) fn new(storage: Arc<dyn VoteHistoryStorage>) -> Self {
        Self {
            last_flush_slot: LastFlushSlot::default(),
            storage,
            pending: Mutex::new(Pending::None),
            disk_io_lock: Mutex::new(()),
        }
    }

    /// Updates the latest vote history to persist only if there isn't a previous failure there.
    pub(crate) fn set(&self, history: SavedVoteHistoryVersions) -> Result<(), VoteHistoryError> {
        let mut guard = self.pending.lock().unwrap();
        match &mut *guard {
            Pending::None | Pending::Some(_) => {
                *guard = Pending::Some(history);
                Ok(())
            }
            Pending::Flushing { next, .. } => {
                *next = Some(history);
                Ok(())
            }
            Pending::Failed { root_slot, error } => Err(VoteHistoryError::EarlierFail {
                root_slot: *root_slot,
                error: error.clone(),
            }),
        }
    }

    /// Writes the pending vote history to storage, if there is one.
    ///
    /// `pending` is only locked briefly to change the state, never while the store runs, so
    /// `set()` (called from the event loop) does not wait for disk IO. `disk_io_lock` makes
    /// concurrent flushes run one at a time, so an older history never overwrites a newer one.
    pub(crate) fn flush(&self) -> Result<(), FlushError> {
        let _disk_io_guard = self.disk_io_lock.lock().unwrap();
        let history = {
            let mut guard = self.pending.lock().unwrap();
            match std::mem::replace(&mut *guard, Pending::None) {
                Pending::Some(history) => {
                    *guard = Pending::Flushing {
                        root_slot: history.root(),
                        next: None,
                    };
                    history
                }
                Pending::None => return Ok(()),
                Pending::Failed { root_slot, error } => {
                    *guard = Pending::Failed {
                        root_slot,
                        error: error.clone(),
                    };
                    return Err(FlushError {
                        history_root_slot: root_slot,
                        last_flush_slot: self.last_flush_slot.load(),
                        err: VoteHistoryError::EarlierFail { root_slot, error },
                    });
                }
                Pending::Flushing { .. } => {
                    unreachable!("flushes are serialized by disk_io_lock")
                }
            }
        };

        let root_slot = history.root();
        let res = self.storage.store(&history);

        let mut guard = self.pending.lock().unwrap();
        match res {
            Ok(()) => {
                let Pending::Flushing { next, .. } = std::mem::replace(&mut *guard, Pending::None)
                else {
                    unreachable!("only flush changes the state out of Flushing")
                };
                *guard = next.map_or(Pending::None, Pending::Some);
                self.last_flush_slot.store(root_slot);
                Ok(())
            }
            Err(e) => {
                *guard = Pending::Failed {
                    root_slot,
                    error: format!("{e}"),
                };
                Err(FlushError {
                    history_root_slot: root_slot,
                    last_flush_slot: self.last_flush_slot.load(),
                    err: e,
                })
            }
        }
    }
}

/// Service to persist vote history to disk at regular intervals.
pub struct VoteHistoryService {
    handler: JoinHandle<Result<(), VoteHistoryError>>,
}

impl VoteHistoryService {
    pub const NAME: &str = "VoteHistoryService";

    pub(crate) fn new(
        pending_vote_history: Arc<PendingVoteHistory>,
        exit_backpressure: Option<Arc<AtomicBool>>,
        exit: Arc<AtomicBool>,
        event_loop_finished: Arc<AtomicBool>,
    ) -> Self {
        Self::install_panic_hook(pending_vote_history.clone());
        let ctx = Context::new(pending_vote_history, event_loop_finished);
        let handler = Builder::new()
            .name("solVotorHist".to_string())
            .spawn(move || {
                if let Some(flag) = &exit_backpressure {
                    flag.store(true, Ordering::Release);
                }
                info!("{} has started", Self::NAME);
                let ret = ctx.run();
                info!("{} has stopped", Self::NAME);
                if let Some(flag) = &exit_backpressure {
                    flag.store(false, Ordering::Release);
                }
                exit.store(true, Ordering::Relaxed);
                ret
            })
            .unwrap();
        Self { handler }
    }

    /// Returns error if the thread panicked or it returned an error.
    pub(crate) fn join(self) -> thread::Result<()> {
        self.handler
            .join()?
            .map_err(|e| Box::new(e) as Box<dyn std::any::Any + Send>)
    }

    fn install_panic_hook(pending_vote_history: Arc<PendingVoteHistory>) {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            match pending_vote_history.pending.try_lock() {
                Ok(guard) => match &*guard {
                    Pending::Some(history) => {
                        error!(
                            "validator panicked with pending history for slot {}.  Last \
                             successful flush happened for slot {:?}.  {DOC_MSG}",
                            history.root(),
                            pending_vote_history.last_flush_slot.load()
                        );
                    }
                    Pending::Failed { root_slot, error } => {
                        error!(
                            "validator panicked after persisting vote history for slot \
                             {root_slot} failed with {error}.  {DOC_MSG}"
                        );
                    }
                    Pending::Flushing { root_slot, next: _ } => {
                        error!(
                            "validator panicked while persisting vote history for slot \
                             {root_slot}.  Last successful flush happened for slot {:?}.  \
                             {DOC_MSG}",
                            pending_vote_history.last_flush_slot.load()
                        );
                    }
                    Pending::None => (),
                },
                Err(_e) => {
                    error!(
                        "validator panicked while holding vote history lock.  Last successful \
                         flush happened for slot {:?}.  {DOC_MSG}",
                        pending_vote_history.last_flush_slot.load()
                    );
                }
            }

            prev(info);
        }));
    }
}

#[derive(Default)]
struct LastFlushSlot(AtomicU64);

impl LastFlushSlot {
    fn load(&self) -> Slot {
        self.0.load(Ordering::Relaxed)
    }

    fn store(&self, slot: Slot) {
        self.0.store(slot, Ordering::Relaxed)
    }
}

const DOC_MSG: &str = "Persisted history file may be incomplete.  Consult https://docs.anza.xyz/operations/guides/validator-failover#if-the-vote-history-file-is-unavailable on how to restart validator.";

enum Pending {
    None,
    Failed {
        root_slot: Slot,
        error: String,
    },
    Some(SavedVoteHistoryVersions),
    Flushing {
        root_slot: Slot,
        next: Option<SavedVoteHistoryVersions>,
    },
}

/// How often the service writes the pending vote history to storage.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// How often the service checks for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Context {
    pending_vote_history: Arc<PendingVoteHistory>,
    event_loop_finished: Arc<AtomicBool>,
}

impl Context {
    fn new(
        pending_vote_history: Arc<PendingVoteHistory>,
        event_loop_finished: Arc<AtomicBool>,
    ) -> Self {
        Self {
            pending_vote_history,
            event_loop_finished,
        }
    }

    fn run(self) -> Result<(), VoteHistoryError> {
        let mut last_flush = Instant::now();
        while !self.event_loop_finished.load(Ordering::Acquire) {
            sleep(POLL_INTERVAL);
            if last_flush.elapsed() < FLUSH_INTERVAL {
                continue;
            }
            last_flush = Instant::now();
            let res = self.pending_vote_history.flush();
            if let Err(e) = res {
                error!("{e}");
                return Err(e.err);
            }
        }
        // Flush once more after event loop finishes to ensure no pending history
        // is missed.
        let res = self.pending_vote_history.flush();
        if let Err(e) = res {
            error!("{e}");
            return Err(e.err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            vote_history::{VoteHistory, VoteHistoryError},
            vote_history_storage::SavedVoteHistory,
        },
        solana_keypair::Keypair,
        solana_pubkey::Pubkey,
        solana_signer::Signer,
        std::{
            io,
            sync::mpsc::{Receiver, Sender, channel},
        },
    };

    /// A signed vote history for a fresh identity. Each call gives a distinct value.
    fn new_history() -> SavedVoteHistoryVersions {
        let keypair = Keypair::new();
        let vote_history = VoteHistory::new(keypair.pubkey(), 0);
        SavedVoteHistoryVersions::from(SavedVoteHistory::new(&vote_history, &keypair).unwrap())
    }

    fn io_error(msg: &str) -> VoteHistoryError {
        VoteHistoryError::IoError(io::Error::other(msg.to_string()))
    }

    /// Polls `f` until it returns true or `timeout` passes.
    fn wait_until(timeout: Duration, f: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if f() {
                return true;
            }
            sleep(Duration::from_millis(10));
        }
        f()
    }

    /// Records every history it is asked to store.
    #[derive(Default)]
    struct RecordingStorage {
        stored: Mutex<Vec<SavedVoteHistoryVersions>>,
    }

    impl RecordingStorage {
        fn stored(&self) -> Vec<SavedVoteHistoryVersions> {
            self.stored.lock().unwrap().clone()
        }
    }

    impl VoteHistoryStorage for RecordingStorage {
        fn load(&self, _: &Pubkey) -> Result<VoteHistory, VoteHistoryError> {
            Err(io_error("load not supported"))
        }

        fn store(&self, history: &SavedVoteHistoryVersions) -> Result<(), VoteHistoryError> {
            self.stored.lock().unwrap().push(history.clone());
            Ok(())
        }
    }

    /// Fails every store.
    struct FailingStorage;

    impl VoteHistoryStorage for FailingStorage {
        fn load(&self, _: &Pubkey) -> Result<VoteHistory, VoteHistoryError> {
            Err(io_error("load not supported"))
        }

        fn store(&self, _: &SavedVoteHistoryVersions) -> Result<(), VoteHistoryError> {
            Err(io_error("store failed"))
        }
    }

    /// Announces each store on `started`, then blocks until a message arrives on `release`.
    /// If `fail` is set, the store then fails instead of recording the history.
    struct BlockingStorage {
        started: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
        stored: Mutex<Vec<SavedVoteHistoryVersions>>,
        fail: bool,
    }

    impl BlockingStorage {
        /// Returns the storage, the receiver for store starts and the sender that releases them.
        fn new(fail: bool) -> (Arc<Self>, Receiver<()>, Sender<()>) {
            let (started_sender, started_receiver) = channel();
            let (release_sender, release_receiver) = channel();
            let storage = Arc::new(Self {
                started: Mutex::new(started_sender),
                release: Mutex::new(release_receiver),
                stored: Mutex::default(),
                fail,
            });
            (storage, started_receiver, release_sender)
        }
    }

    impl VoteHistoryStorage for BlockingStorage {
        fn load(&self, _: &Pubkey) -> Result<VoteHistory, VoteHistoryError> {
            Err(io_error("load not supported"))
        }

        fn store(&self, history: &SavedVoteHistoryVersions) -> Result<(), VoteHistoryError> {
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            if self.fail {
                return Err(io_error("store failed"));
            }
            self.stored.lock().unwrap().push(history.clone());
            Ok(())
        }
    }

    /// Calls `set` on another thread and asserts that it returns promptly.
    fn set_without_blocking(
        pending: &Arc<PendingVoteHistory>,
        history: SavedVoteHistoryVersions,
    ) -> Result<(), VoteHistoryError> {
        let (sender, receiver) = channel();
        let pending = pending.clone();
        thread::spawn(move || sender.send(pending.set(history)).unwrap());
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("set() blocked on an in-flight store")
    }

    struct TestService {
        service: VoteHistoryService,
        backpressure: Arc<AtomicBool>,
        event_loop_finished: Arc<AtomicBool>,
    }

    fn start_service(pending: Arc<PendingVoteHistory>) -> TestService {
        let backpressure = Arc::new(AtomicBool::new(false));
        let event_loop_finished = Arc::new(AtomicBool::new(false));
        let service = VoteHistoryService::new(
            pending,
            Some(backpressure.clone()),
            Arc::new(AtomicBool::new(false)),
            event_loop_finished.clone(),
        );
        assert!(
            wait_until(Duration::from_secs(5), || backpressure
                .load(Ordering::Acquire)),
            "service never raised the exit backpressure flag"
        );
        TestService {
            service,
            backpressure,
            event_loop_finished,
        }
    }

    #[test]
    fn test_flush_without_pending_history_does_not_store() {
        let storage = Arc::new(RecordingStorage::default());
        let pending = PendingVoteHistory::new(storage.clone());
        pending.flush().unwrap();
        assert!(storage.stored().is_empty());
    }

    #[test]
    fn test_flush_stores_only_latest_history_once() {
        let storage = Arc::new(RecordingStorage::default());
        let pending = PendingVoteHistory::new(storage.clone());
        let older = new_history();
        let newer = new_history();
        pending.set(older).unwrap();
        pending.set(newer.clone()).unwrap();

        pending.flush().unwrap();
        assert_eq!(storage.stored(), vec![newer.clone()]);

        // The pending history was taken, so a second flush stores nothing.
        pending.flush().unwrap();
        assert_eq!(storage.stored(), vec![newer]);
    }

    #[test]
    fn test_flush_returns_store_error() {
        let pending = PendingVoteHistory::new(Arc::new(FailingStorage));
        pending.set(new_history()).unwrap();
        assert!(matches!(
            pending.flush().unwrap_err().err,
            VoteHistoryError::IoError(_)
        ));
    }

    #[test]
    fn test_flush_waits_for_in_flight_store() {
        let (storage, started_receiver, release_sender) = BlockingStorage::new(false);
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));

        // The first flush takes `older` and blocks inside the store.
        let older = new_history();
        pending.set(older.clone()).unwrap();
        let first_flush = {
            let pending = pending.clone();
            thread::spawn(move || pending.flush())
        };
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        // A newer history arrives, and a second flush starts while the first store is in flight.
        let newer = new_history();
        pending.set(newer.clone()).unwrap();
        let second_flush = {
            let pending = pending.clone();
            thread::spawn(move || pending.flush())
        };

        // The second flush must not start its store until the first one has finished.
        sleep(Duration::from_millis(200));
        assert!(started_receiver.try_recv().is_err());
        assert!(!second_flush.is_finished());

        release_sender.send(()).unwrap();
        first_flush.join().unwrap().unwrap();
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        release_sender.send(()).unwrap();
        second_flush.join().unwrap().unwrap();

        // The newer history is written last, so it is what ends up on disk.
        assert_eq!(*storage.stored.lock().unwrap(), vec![older, newer]);
    }

    #[test]
    fn test_set_does_not_block_on_in_flight_store() {
        let (storage, started_receiver, release_sender) = BlockingStorage::new(false);
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));

        let older = new_history();
        pending.set(older.clone()).unwrap();
        let flush = {
            let pending = pending.clone();
            thread::spawn(move || pending.flush())
        };
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        // Both sets return while the store is blocked; only the latest is kept.
        set_without_blocking(&pending, new_history()).unwrap();
        let newest = new_history();
        set_without_blocking(&pending, newest.clone()).unwrap();

        release_sender.send(()).unwrap();
        flush.join().unwrap().unwrap();
        assert_eq!(pending.last_flush_slot.load(), older.root());

        // The history set during the store is written by the next flush.
        release_sender.send(()).unwrap();
        pending.flush().unwrap();
        assert_eq!(*storage.stored.lock().unwrap(), vec![older, newest]);

        // Nothing is left pending.
        pending.flush().unwrap();
        assert_eq!(storage.stored.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_store_failure_during_set_rejects_later_sets() {
        let (storage, started_receiver, release_sender) = BlockingStorage::new(true);
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));

        pending.set(new_history()).unwrap();
        let flush = {
            let pending = pending.clone();
            thread::spawn(move || pending.flush())
        };
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        // A set while the store is in flight is accepted, since the store has not failed yet.
        set_without_blocking(&pending, new_history()).unwrap();

        release_sender.send(()).unwrap();
        assert!(matches!(
            flush.join().unwrap().unwrap_err().err,
            VoteHistoryError::IoError(_)
        ));

        // After the failure, sets and flushes report the earlier failure.
        assert!(matches!(
            pending.set(new_history()),
            Err(VoteHistoryError::EarlierFail { .. })
        ));
        assert!(matches!(
            pending.flush().unwrap_err().err,
            VoteHistoryError::EarlierFail { .. }
        ));
        assert!(storage.stored.lock().unwrap().is_empty());
    }

    #[test]
    fn test_service_flushes_pending_history_when_event_loop_finishes() {
        let storage = Arc::new(RecordingStorage::default());
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));
        let test_service = start_service(pending.clone());

        // Set well before the first periodic flush, so only the final flush can store it.
        let history = new_history();
        pending.set(history.clone()).unwrap();
        test_service
            .event_loop_finished
            .store(true, Ordering::Release);
        test_service.service.join().unwrap();

        assert_eq!(storage.stored(), vec![history]);
        assert!(!test_service.backpressure.load(Ordering::Acquire));
    }
}
