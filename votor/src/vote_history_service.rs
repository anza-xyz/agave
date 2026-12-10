use {
    crate::vote_history_storage::{Result, SavedVoteHistoryVersions, VoteHistoryStorage},
    std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, Builder, JoinHandle, sleep},
        time::{Duration, Instant},
    },
};

/// The latest signed vote history that has not been written to storage yet.
pub(crate) struct PendingVoteHistory {
    storage: Arc<dyn VoteHistoryStorage>,
    pending: Mutex<Option<SavedVoteHistoryVersions>>,
    disk_io_lock: Mutex<()>,
}

impl PendingVoteHistory {
    pub(crate) fn new(storage: Arc<dyn VoteHistoryStorage>) -> Self {
        Self {
            storage,
            pending: Mutex::new(None),
            disk_io_lock: Mutex::new(()),
        }
    }

    pub(crate) fn set(&self, history: SavedVoteHistoryVersions) {
        *self.pending.lock().unwrap() = Some(history);
    }

    pub(crate) fn flush(&self) -> Result<()> {
        let _guard = self.disk_io_lock.lock().unwrap();
        let Some(history) = self.pending.lock().unwrap().take() else {
            return Ok(());
        };
        self.storage.store(&history)
    }
}

/// Service to persist vote history to disk at regular intervals.
pub struct VoteHistoryService {
    handler: JoinHandle<()>,
}

impl VoteHistoryService {
    pub const NAME: &str = "VoteHistoryService";

    pub(crate) fn new(
        pending_vote_history: Arc<PendingVoteHistory>,
        exit_backpressure: Option<Arc<AtomicBool>>,
        event_loop_finished: Arc<AtomicBool>,
    ) -> Self {
        let ctx = Context::new(pending_vote_history, exit_backpressure, event_loop_finished);
        let handler = Builder::new()
            .name("solVotorHist".to_string())
            .spawn(move || {
                info!("{} has started", Self::NAME);
                ctx.run();
                info!("{} has stopped", Self::NAME);
            })
            .unwrap();
        Self { handler }
    }

    pub(crate) fn join(self) -> thread::Result<()> {
        self.handler.join()
    }
}

/// How often the service writes the pending vote history to storage.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// How often the service checks for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Context {
    pending_vote_history: Arc<PendingVoteHistory>,
    exit_backpressure: Option<Arc<AtomicBool>>,
    event_loop_finished: Arc<AtomicBool>,
}

impl Context {
    fn new(
        pending_vote_history: Arc<PendingVoteHistory>,
        exit_backpressure: Option<Arc<AtomicBool>>,
        event_loop_finished: Arc<AtomicBool>,
    ) -> Self {
        Self {
            pending_vote_history,
            exit_backpressure,
            event_loop_finished,
        }
    }

    fn run(self) {
        if let Some(flag) = &self.exit_backpressure {
            flag.store(true, Ordering::Release);
        }
        let mut last_flush = Instant::now();
        while !self.event_loop_finished.load(Ordering::Acquire) {
            sleep(POLL_INTERVAL);
            if last_flush.elapsed() < FLUSH_INTERVAL {
                continue;
            }
            last_flush = Instant::now();
            if let Err(e) = self.pending_vote_history.flush() {
                error!(
                    "storing vote history failed with {e}. Consider using `--wait-to-vote-slot` \
                     when restarting.",
                );
                break;
            }
        }
        // Flush once more after event loop finishes to ensure no pending history
        // is missed.
        if let Err(e) = self.pending_vote_history.flush() {
            error!(
                "storing vote history failed with {e}. Consider using `--wait-to-vote-slot` when \
                 restarting.",
            );
        }
        if let Some(flag) = &self.exit_backpressure {
            flag.store(false, Ordering::Release);
        }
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
        fn load(&self, _: &Pubkey) -> Result<VoteHistory> {
            Err(io_error("load not supported"))
        }

        fn store(&self, history: &SavedVoteHistoryVersions) -> Result<()> {
            self.stored.lock().unwrap().push(history.clone());
            Ok(())
        }
    }

    /// Fails every store.
    struct FailingStorage;

    impl VoteHistoryStorage for FailingStorage {
        fn load(&self, _: &Pubkey) -> Result<VoteHistory> {
            Err(io_error("load not supported"))
        }

        fn store(&self, _: &SavedVoteHistoryVersions) -> Result<()> {
            Err(io_error("store failed"))
        }
    }

    /// Announces each store on `started`, then blocks until a message arrives on `release`.
    struct BlockingStorage {
        started: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
        stored: Mutex<Vec<SavedVoteHistoryVersions>>,
    }

    impl VoteHistoryStorage for BlockingStorage {
        fn load(&self, _: &Pubkey) -> Result<VoteHistory> {
            Err(io_error("load not supported"))
        }

        fn store(&self, history: &SavedVoteHistoryVersions) -> Result<()> {
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            self.stored.lock().unwrap().push(history.clone());
            Ok(())
        }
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
        pending.set(older);
        pending.set(newer.clone());

        pending.flush().unwrap();
        assert_eq!(storage.stored(), vec![newer.clone()]);

        // The pending history was taken, so a second flush stores nothing.
        pending.flush().unwrap();
        assert_eq!(storage.stored(), vec![newer]);
    }

    #[test]
    fn test_flush_returns_store_error() {
        let pending = PendingVoteHistory::new(Arc::new(FailingStorage));
        pending.set(new_history());
        assert!(matches!(
            pending.flush().unwrap_err(),
            VoteHistoryError::IoError(_)
        ));
    }

    #[test]
    fn test_flush_waits_for_in_flight_store() {
        let (started_sender, started_receiver) = channel();
        let (release_sender, release_receiver) = channel();
        let storage = Arc::new(BlockingStorage {
            started: Mutex::new(started_sender),
            release: Mutex::new(release_receiver),
            stored: Mutex::default(),
        });
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));

        // The first flush takes `older` and blocks inside the store.
        let older = new_history();
        pending.set(older.clone());
        let first_flush = {
            let pending = pending.clone();
            thread::spawn(move || pending.flush())
        };
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        // A newer history arrives, and a second flush starts while the first store is in flight.
        let newer = new_history();
        pending.set(newer.clone());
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
    fn test_service_flushes_pending_history_when_event_loop_finishes() {
        let storage = Arc::new(RecordingStorage::default());
        let pending = Arc::new(PendingVoteHistory::new(storage.clone()));
        let test_service = start_service(pending.clone());

        // Set well before the first periodic flush, so only the final flush can store it.
        let history = new_history();
        pending.set(history.clone());
        test_service
            .event_loop_finished
            .store(true, Ordering::Release);
        test_service.service.join().unwrap();

        assert_eq!(storage.stored(), vec![history]);
        assert!(!test_service.backpressure.load(Ordering::Acquire));
    }
}
