#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
#[cfg(any(test, feature = "dev-context-only-utils"))]
use solana_entry::entry::{Entry, entry_views_for_tests};
use {
    crate::{
        block_error::BlockError,
        blockstore::{Blockstore, BlockstoreError},
        blockstore_meta::SlotMeta,
        entry_notifier_service::{EntryNotification, EntryNotifierSender, send_entry_notification},
        leader_schedule_cache::LeaderScheduleCache,
        shred::MAX_FEC_SETS_PER_SLOT,
        use_snapshot_archives_at_startup::UseSnapshotArchivesAtStartup,
    },
    ExecuteTimingType::{NumExecuteBatches, TotalBatchesLen},
    agave_transaction_view::transaction_view::UnsanitizedTransactionView,
    agave_votor_messages::{
        certificate::Certificate, consensus_message::BlockId, migration::MigrationStatus,
    },
    agave_worker_pool::{WorkerPool, WorkerPoolConfig},
    bytes::Bytes,
    chrono_humanize::{Accuracy, HumanTime, Tense},
    crossbeam_channel::{Receiver, Sender},
    itertools::Itertools,
    log::*,
    rayon::ThreadPool,
    scopeguard::defer,
    smallvec::SmallVec,
    solana_accounts_db::{
        account_locks::{TransactionAccountLockLimits, validate_account_locks},
        accounts_db::AccountsDbConfig,
        accounts_update_notifier_interface::AccountsUpdateNotifier,
    },
    solana_clock::Slot,
    solana_entry::{
        block_component::{ParsedBlockComponent, VersionedBlockMarker},
        entry::{
            self, EntrySliceTickCheck as _, EntryType, EntryView, UnverifiedSignatures,
            create_ticks,
        },
    },
    solana_genesis_config::GenesisConfig,
    solana_hash::Hash,
    solana_keypair::Keypair,
    solana_measure::measure::Measure,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::{Bank, BankId},
        bank_forks::BankForks,
        block_component_processor::BlockComponentProcessorError,
        commitment::VOTE_THRESHOLD_SIZE,
        installed_scheduler_pool::BankWithScheduler,
        leader_schedule_utils::leader_slot_index,
        runtime_config::RuntimeConfig,
        snapshot_controller::SnapshotController,
        transaction_execution::{
            TransactionHistoryPurgeInput, TransactionHistoryPurgeSource, TransactionStatusSender,
            TransactionStatusSenderError,
        },
    },
    solana_runtime_transaction::runtime_transaction::ReplayTransaction,
    solana_shred_version::compute_shred_version,
    solana_svm_timings::{ExecuteTimingType, ExecuteTimings, report_execute_timings},
    solana_svm_transaction::svm_message::SVMMessage,
    solana_transaction::TransactionVerificationMode,
    solana_transaction_error::{TransactionError, TransactionResult as Result},
    solana_vote::vote_account::VoteAccountsHashMap,
    std::{
        cmp,
        collections::{HashMap, HashSet},
        mem,
        num::{NonZeroUsize, Saturating},
        ops::{Index, Range},
        path::PathBuf,
        result,
        sync::{
            Arc, OnceLock, RwLock,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        task::Poll,
        thread,
        time::{Duration, Instant},
    },
    thiserror::Error,
};
struct ReplayEntry {
    entry: EntryType<ReplayTransaction>,
    starting_index: usize,
}

/// Result of checking a child slot's chained block ID against its parent.
pub enum ChainedBlockIdCheck {
    /// Alpenglow is active; no validation performed.
    Inactive,
    /// Chained block ID matches (or parent has no block ID to compare).
    Pass,
    /// Definitive mismatch between child's chained merkle root and parent's block ID.
    Mismatch,
    /// Data shred 0 not received yet; cannot determine chained block ID.
    Unavailable,
}

fn transaction_hash_verify_thread_pool() -> &'static ThreadPool {
    const TX_HASH_VERIFY_THREAD_POOL_SIZE: usize = 4;
    static TX_HASH_VERIFY_THREAD_POOL: OnceLock<ThreadPool> = OnceLock::new();
    TX_HASH_VERIFY_THREAD_POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(TX_HASH_VERIFY_THREAD_POOL_SIZE)
            .thread_name(|i| format!("solReplayHash{i:02}"))
            .build()
            .expect("new transaction hash verify rayon threadpool")
    })
}

#[derive(Default)]
pub struct ExecuteBatchesInternalMetrics {
    execution_timings_per_thread: HashMap<usize, ThreadExecuteTimings>,
    total_batches_len: u64,
    execute_batches_us: u64,
}

impl ExecuteBatchesInternalMetrics {
    pub fn new_with_timings_from_all_threads(execute_timings: ExecuteTimings) -> Self {
        const DUMMY_THREAD_INDEX: usize = 999;
        let mut new = Self::default();
        new.execution_timings_per_thread.insert(
            DUMMY_THREAD_INDEX,
            ThreadExecuteTimings {
                execute_timings,
                ..ThreadExecuteTimings::default()
            },
        );
        new
    }
}

/// Process an ordered list of entries and wait for their completed execution.
/// 1. For each entry in order, up to a block-boundary `Tick`:
///    - `Transactions`: validate each transaction's account locks (and reject duplicate message
///      hashes within the entry) *without* taking the locks, then schedule the transactions directly
///      onto `bank`'s installed unified scheduler. The scheduler orders conflicts across entries
///      itself, so no account locks are held here.
///    - `Tick`: save it to register after the entries are scheduled.
/// 2. Register the `Tick` if it's available
/// 3. Wait for the scheduler's completed execution, so that `Ok(())` means the
///    entries executed successfully.
///
/// Waiting ends the bank's scheduler session; processing further entries against the same bank
/// requires wrapping it with a freshly taken scheduler again.
///
/// This method is for use testing against a single Bank, and assumes `Bank::transaction_count()`
/// represents the number of transactions executed in this Bank
#[cfg(feature = "dev-context-only-utils")]
pub fn process_entries_for_tests(
    bank: &BankWithScheduler,
    entries: Vec<Entry>,
) -> result::Result<(), BlockstoreProcessorError> {
    let result = schedule_entries_for_tests(bank, entries);

    // Wait even if scheduling failed, both to surface any transaction execution error like the
    // replay stage does before freezing the bank, and to return the scheduler to its pool before
    // `bank` is dropped.
    let wait_result = bank
        .wait_for_completed_scheduler()
        .map_or(Ok(()), |(wait_result, _timings)| wait_result)
        .map_err(BlockstoreProcessorError::from);

    result.and(wait_result)
}

#[cfg(feature = "dev-context-only-utils")]
fn schedule_entries_for_tests(
    bank: &BankWithScheduler,
    entries: Vec<Entry>,
) -> result::Result<(), BlockstoreProcessorError> {
    let validate_and_hash_transaction = {
        let bank = bank.clone_with_scheduler();
        move |unsanitized: UnsanitizedTransactionView<Bytes>| {
            bank.verify_transaction(unsanitized, TransactionVerificationMode::HashOnly)
        }
    };

    let num_txs = entries.iter().map(|entry| entry.transactions.len()).sum();
    let entries = entry_views_for_tests(entries);
    let entry::ValidatedHashedTransactions {
        entries,
        unverified_signatures,
    } = entry::validate_and_hash_transactions(
        entries,
        num_txs,
        transaction_hash_verify_thread_pool(),
        validate_and_hash_transaction,
    )?;
    unverified_signatures.verify()?;

    let mut entry_starting_index: usize = bank.transaction_count().try_into().unwrap();
    let replay_entries = entries.into_iter().map(|entry| {
        let starting_index = entry_starting_index;
        if let EntryType::Transactions(ref transactions) = entry {
            entry_starting_index = entry_starting_index.saturating_add(transactions.len());
        }
        Ok(ReplayEntry {
            entry,
            starting_index,
        })
    });

    if let Some(hash) = schedule_entries(bank, replay_entries)? {
        bank.register_tick(&hash);
    }
    Ok(())
}

// Schedules transactions for execution.
//
// Returns the hash of the last tick if a block boundary is reached (the alpentick). The caller must
// call `bank.register_tick(hash)` with it. We avoid registering it here to allow the caller to
// queue more async work, as register_tick(alpentick) will drain the scheduler.
fn schedule_entries(
    bank: &BankWithScheduler,
    entries: impl IntoIterator<Item = result::Result<ReplayEntry, BlockstoreProcessorError>>,
) -> result::Result<Option<Hash>, BlockstoreProcessorError> {
    for entry in entries {
        let ReplayEntry {
            entry,
            starting_index,
        } = entry?;
        match entry {
            EntryType::Tick(hash) => {
                if bank.is_block_boundary(bank.tick_height() + 1) {
                    return Ok(Some(hash));
                }
                bank.register_tick(&hash);
            }
            EntryType::Transactions(transactions) => {
                // Any bank replaying transactions must have a scheduler installed. Slot 0 -
                // the only bank replayed before the scheduler pool is installed - is tick-only,
                // so it never reaches here.
                assert!(
                    bank.has_installed_scheduler(),
                    "no scheduler installed for bank of slot {} during replay",
                    bank.slot()
                );
                validate_entry_transactions(
                    &transactions,
                    bank.get_transaction_account_lock_limits(),
                )?;

                let indexes = starting_index..starting_index + transactions.len();
                // Widening usize index to OrderedTaskId (= u128) won't ever fail.
                let task_ids = indexes.map(|i| i.try_into().unwrap());

                bank.schedule_transaction_executions(transactions.into_iter().zip_eq(task_ids))?;
            }
        }
    }
    Ok(None)
}

/// Validate an entry's transactions before scheduling: each transaction's account
/// locks (count and duplicates). Does not take account locks - the unified scheduler orders conflicts.
fn validate_entry_transactions(
    transactions: &[ReplayTransaction],
    tx_account_lock_limits: TransactionAccountLockLimits,
) -> Result<()> {
    for transaction in transactions {
        validate_account_locks(
            transaction.account_keys(),
            tx_account_lock_limits.for_version(transaction.version().into())?,
        )?;
    }

    Ok(())
}

#[derive(Error, Debug)]
pub enum BlockstoreProcessorError {
    #[error("failed to load entries, error: {0}")]
    FailedToLoadEntries(#[from] BlockstoreError),

    #[error("failed to load meta")]
    FailedToLoadMeta,

    #[error("failed to replay bank 0, did you forget to provide a snapshot")]
    FailedToReplayBank0,

    #[error("invalid block error: {0}")]
    InvalidBlock(#[from] BlockError),

    #[error("invalid transaction error: {0}")]
    InvalidTransaction(#[from] TransactionError),

    #[error("no valid forks found")]
    NoValidForksFound,

    #[error("invalid hard fork slot {0}")]
    InvalidHardFork(Slot),

    #[error("root bank with mismatched capitalization at {0}")]
    RootBankWithMismatchedCapitalization(Slot),

    #[error("invalid parent -> child chained merkle root at slot {0} parent {1}")]
    ChainedBlockIdFailure(Slot, Slot),

    #[error("block component processor error: {0}")]
    BlockComponentProcessor(#[source] BlockComponentProcessorError),

    #[error("bank hash mismatch at slot {0}: expected {1}, got {2}")]
    BankHashMismatch(Slot, Hash, Hash),

    #[error("failed to request transaction-history purge for slot {0}: {1}")]
    FailedToRequestTransactionHistoryPurge(Slot, #[source] TransactionStatusSenderError),

    #[error("failed to purge transaction history for slot {0}: {1}")]
    FailedToPurgeTransactionHistory(Slot, #[source] BlockstoreError),
}

impl From<BlockComponentProcessorError> for BlockstoreProcessorError {
    fn from(err: BlockComponentProcessorError) -> Self {
        Self::BlockComponentProcessor(err)
    }
}

impl BlockstoreProcessorError {
    /// Returns whether replay stopped because a verified genesis certificate advanced the
    /// migration to `ReadyToEnable`. This is control flow, not an invalid block.
    pub fn is_alpenglow_migration_transition(&self) -> bool {
        matches!(
            self,
            Self::BlockComponentProcessor(
                BlockComponentProcessorError::AlpenglowMigrationTransition
            )
        )
    }
}

/// Callback for accessing bank state after each slot is replayed, frozen and
/// verified while processing the blockstore, with the number of entries replayed
pub type ProcessSlotCallback = Arc<dyn Fn(&Bank, u64) + Sync + Send>;

/// Callback for each bank taken up for replay while processing the blockstore,
/// before any of its entries are replayed
pub type NewBankCallback = Arc<dyn Fn(&Bank) + Sync + Send>;

/// Callback for each bank that fails replay while processing the blockstore,
/// after it was passed to the `NewBankCallback` and before it is removed
pub type DeadBankCallback = Arc<dyn Fn(&Bank, &BlockstoreProcessorError) + Sync + Send>;

#[derive(Default, Clone)]
pub struct ProcessOptions {
    /// Run PoH, transaction signature and other transaction verification on the entries.
    pub run_verification: bool,
    /// For startup replay / ledger-tool skip checks that verify a block chains to its parent correctly
    /// For Tower blocks this is validating the chained merkle root, for Alpenglow it is the double merkle root
    pub skip_inter_slot_verification: bool,
    pub halt_at_slot: Option<Slot>,
    pub slot_callback: Option<ProcessSlotCallback>,
    pub new_bank_callback: Option<NewBankCallback>,
    pub dead_bank_callback: Option<DeadBankCallback>,
    pub new_hard_forks: Option<Vec<Slot>>,
    pub debug_keys: Option<Arc<HashSet<Pubkey>>>,
    pub limit_load_slot_count_from_snapshot: Option<usize>,
    pub allow_dead_slots: bool,
    pub accounts_db_config: AccountsDbConfig,
    pub verify_index: bool,
    pub runtime_config: RuntimeConfig,
    /// true if after processing the contents of the blockstore at startup, we should run an accounts hash calc
    /// This is useful for debugging.
    pub run_final_accounts_hash_calc: bool,
    pub use_snapshot_archives_at_startup: UseSnapshotArchivesAtStartup,
    pub abort_on_invalid_block: bool,
    pub no_block_cost_limits: bool,
}

pub(crate) fn process_blockstore_for_bank_0(
    genesis_config: &GenesisConfig,
    blockstore: &Blockstore,
    account_paths: Vec<PathBuf>,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> result::Result<Arc<RwLock<BankForks>>, BlockstoreProcessorError> {
    // Setup bank for slot 0
    let bank0 = Bank::new_from_genesis(
        genesis_config,
        Arc::new(opts.runtime_config.clone()),
        account_paths,
        opts.debug_keys.clone(),
        opts.accounts_db_config.clone(),
        accounts_update_notifier,
        None,
        exit,
        None,
        None,
    );
    let bank0_slot = bank0.slot();
    let hard_forks = bank0.hard_forks();
    let bank_forks = BankForks::new_rw_arc(bank0);

    info!("Processing ledger for slot 0...");
    let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(
        thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
    );
    process_bank_0(
        &bank_forks
            .read()
            .unwrap()
            .get_with_scheduler(bank0_slot)
            .unwrap(),
        compute_shred_version(&genesis_config.hash(), Some(&hard_forks)),
        blockstore,
        &replay_verification_worker_pool,
        opts,
        transaction_status_sender,
        entry_notification_sender,
        &bank_forks.read().unwrap().migration_status(),
    )?;

    Ok(bank_forks)
}

/// Process blockstore from a known root bank
#[allow(clippy::too_many_arguments)]
pub fn process_blockstore_from_root(
    blockstore: &Blockstore,
    bank_forks: &RwLock<BankForks>,
    shred_version: u16,
    leader_schedule_cache: &LeaderScheduleCache,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    snapshot_controller: Option<&SnapshotController>,
) -> result::Result<(), BlockstoreProcessorError> {
    let (start_slot, start_slot_hash) = {
        // Starting slot must be a root, and thus has no parents
        assert_eq!(bank_forks.read().unwrap().banks().len(), 1);
        let bank = bank_forks.read().unwrap().root_bank();
        if opts.no_block_cost_limits {
            warn!("setting block cost limits to MAX");
            bank.write_cost_tracker().unwrap().set_limits_max();
        }
        assert!(bank.parent().is_none());
        (bank.slot(), bank.hash())
    };

    info!("Processing ledger from slot {start_slot}...");
    let now = Instant::now();

    // Ensure start_slot is rooted for correct replay; also ensure start_slot and
    // qualifying children are marked as connected
    if blockstore.is_primary_access() {
        blockstore
            .mark_slots_as_if_rooted_normally_at_startup(
                vec![(start_slot, Some(start_slot_hash))],
                true,
            )
            .expect("Couldn't mark start_slot as root in startup");
        blockstore
            .set_and_chain_connected_on_root_and_next_slots(start_slot)
            .expect("Couldn't mark start_slot as connected during startup")
    } else {
        info!(
            "Start slot {start_slot} isn't a root, and won't be updated due to read-only \
             blockstore access"
        );
    }

    if let Ok(Some(highest_slot)) = blockstore.highest_slot() {
        info!("ledger holds data through slot {highest_slot}");
    }

    let mut timing = ExecuteTimings::default();
    let (num_slots_processed, num_new_roots_found) = if let Some(start_slot_meta) = blockstore
        .meta(start_slot)
        .unwrap_or_else(|_| panic!("Failed to get meta for slot {start_slot}"))
    {
        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(
            thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        );
        load_frozen_forks(
            bank_forks,
            shred_version,
            &start_slot_meta,
            blockstore,
            &replay_verification_worker_pool,
            leader_schedule_cache,
            opts,
            transaction_status_sender,
            entry_notification_sender,
            &mut timing,
            snapshot_controller,
        )?
    } else {
        // If there's no meta in the blockstore for the input `start_slot`,
        // then we started from a snapshot and are unable to process anything.
        //
        // If the ledger has any data at all, the snapshot was likely taken at
        // a slot that is not within the range of ledger min/max slot(s).
        warn!("Starting slot {start_slot} is not in Blockstore, unable to process");
        (0, 0)
    };

    let processing_time = now.elapsed();
    let num_frozen_banks = bank_forks.read().unwrap().frozen_banks().count();
    datapoint_info!(
        "process_blockstore_from_root",
        ("total_time_us", processing_time.as_micros(), i64),
        ("frozen_banks", num_frozen_banks, i64),
        ("slot", bank_forks.read().unwrap().root(), i64),
        ("num_slots_processed", num_slots_processed, i64),
        ("num_new_roots_found", num_new_roots_found, i64),
        ("forks", bank_forks.read().unwrap().banks().len(), i64),
    );

    info!("ledger processing timing: {timing:?}");
    {
        let bank_forks = bank_forks.read().unwrap();
        let mut bank_slots = bank_forks.banks().keys().copied().collect::<Vec<_>>();
        bank_slots.sort_unstable();

        info!(
            "ledger processed in {}. root slot is {}, {} bank{}: {}",
            HumanTime::from(chrono::Duration::from_std(processing_time).unwrap())
                .to_text_en(Accuracy::Precise, Tense::Present),
            bank_forks.root(),
            bank_slots.len(),
            if bank_slots.len() > 1 { "s" } else { "" },
            bank_slots.iter().map(|slot| slot.to_string()).join(", "),
        );
        assert!(bank_forks.active_bank_slots().is_empty());
    }

    Ok(())
}

/// Verifies that `entries` have the correct number of ticks and hashes per tick.
///
/// An Alpenglow block has exactly one tick, the alpentick, which must be its final entry, and every
/// entry must have `num_hashes == 1`. That requirement replaces the `hashes_per_tick` check, which
/// is skipped, so `tick_hash_count` is left unchanged.
///
/// `tick_height` is the bank's tick height before `entries`. It starts at `max_tick_height - 1`
/// (see [`set_alpenglow_ticks`]). It is `max_tick_height` once the alpentick has been replayed,
/// even before [`finish_slot_replay`] registers it on `bank`, so it can be one more than
/// `bank.tick_height()`.
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
fn verify_ticks<D: AsRef<[u8]>>(
    bank: &Bank,
    tick_height: u64,
    entries: &[EntryView<D>],
    slot_full: bool,
    tick_hash_count: &mut u64,
    migration_status: &MigrationStatus,
) -> std::result::Result<(), BlockError> {
    let next_bank_tick_height = tick_height + entries.tick_count();
    let max_bank_tick_height = bank.max_tick_height();

    if next_bank_tick_height > max_bank_tick_height {
        warn!("Too many entry ticks found in slot: {}", bank.slot());
        return Err(BlockError::TooManyTicks);
    }

    if next_bank_tick_height < max_bank_tick_height && slot_full {
        info!("Too few entry ticks found in slot: {}", bank.slot());
        return Err(BlockError::TooFewTicks);
    }

    if next_bank_tick_height == max_bank_tick_height {
        let has_trailing_entry = entries.last().map(|e| !e.is_tick()).unwrap_or_default();
        if has_trailing_entry {
            warn!("Slot: {} did not end with a tick entry", bank.slot());
            return Err(BlockError::TrailingEntry);
        }

        if !slot_full {
            warn!("Slot: {} was not marked full", bank.slot());
            return Err(BlockError::InvalidLastTick);
        }
    }

    if migration_status.should_have_alpenglow_ticks(bank.slot()) {
        // When alpenglow is active, PoH MUST be in low power mode.
        // We require that each block only has 1 tick at the very end
        if entries.iter().any(|entry| entry.num_hashes != 1) {
            warn!(
                "Alpenglow entry with invalid num_hashes found in slot: {}",
                bank.slot()
            );
            return Err(BlockError::InvalidTickHashCount);
        }
        return Ok(());
    }

    let hashes_per_tick = bank.hashes_per_tick().unwrap_or(0);
    if !entries.verify_tick_hash_count(tick_hash_count, hashes_per_tick) {
        warn!(
            "Tick with invalid number of hashes found in slot: {}",
            bank.slot()
        );
        return Err(BlockError::InvalidTickHashCount);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
fn confirm_full_slot(
    blockstore: &Blockstore,
    bank: &BankWithScheduler,
    shred_version: u16,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    opts: &ProcessOptions,
    progress: &mut ConfirmationProgress,
    entry_notification_sender: Option<&EntryNotifierSender>,
    timing: &mut ExecuteTimings,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    let mut confirmation_timing = ConfirmationTiming::default();
    let skip_verification = !opts.run_verification;
    confirm_slot(
        blockstore,
        bank,
        shred_version,
        replay_verification_worker_pool,
        &mut confirmation_timing,
        progress,
        skip_verification,
        entry_notification_sender,
        None,
        opts.allow_dead_slots,
        migration_status,
    )?;

    timing.accumulate(&confirmation_timing.batch_execute.totals);

    // Equivalent to `bank.is_complete()` once the final tick is registered by `finish_slot_replay()`.
    if progress.tick_height(bank) != bank.max_tick_height() {
        return Err(BlockstoreProcessorError::InvalidBlock(
            BlockError::Incomplete,
        ));
    }

    if let Some((result, execute_time)) = bank.wait_for_completed_scheduler() {
        timing.accumulate(&execute_time);
        result?;
    }

    finish_slot_replay(bank, progress)?;
    debug_assert!(bank.is_complete());

    progress.wait_for_all_verification_results(&mut 0, &mut 0)
}

/// Measures different parts of the slot confirmation processing pipeline.
#[derive(Debug)]
pub struct ConfirmationTiming {
    /// Moment when the `ConfirmationTiming` instance was created.  Used to track the total wall
    /// clock time from the moment the first shard for the slot is received and to the moment the
    /// slot is complete.
    pub started: Instant,

    /// Wall clock time used by the slot confirmation code, including PoH/signature verification,
    /// and replay.  As replay can run in parallel with the verification, this value can not be
    /// recovered from the `replay_elapsed` and or `{poh,transaction}_verify_elapsed`.  This
    /// includes failed cases, when `confirm_slot_entries` exist with an error.  In microseconds.
    /// When unified scheduler is enabled, replay excludes the transaction execution, only
    /// accounting for task creation and submission to the scheduler.
    pub confirmation_elapsed: u64,

    /// Wall clock time used by the entry replay code.  Does not include the PoH or the transaction
    /// signature/precompiles verification, but can overlap with the PoH and signature verification.
    /// In microseconds.
    /// When unified scheduler is enabled, replay excludes the transaction execution, only
    /// accounting for task creation and submission to the scheduler.
    pub replay_elapsed: u64,

    /// Wall clock times, used for the PoH verification of entries.  In microseconds.
    pub poh_verify_elapsed: u64,

    /// Wall clock time, used for the signature verification as well as precompiles verification.
    /// In microseconds.
    pub transaction_verify_elapsed: u64,

    /// Wall clock time spent loading data sets (and entries) from the blockstore.  This does not
    /// include the case when the blockstore load failed.  In microseconds.
    pub fetch_elapsed: u64,

    /// Same as `fetch_elapsed` above, but for the case when the blockstore load fails.  In
    /// microseconds.
    pub fetch_fail_elapsed: u64,

    /// `batch_execute()` measurements.
    pub batch_execute: BatchExecutionTiming,

    /// Number of times this slot was switched from an alternate location.
    pub num_bank_switches: u64,
}

impl Default for ConfirmationTiming {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            confirmation_elapsed: 0,
            replay_elapsed: 0,
            poh_verify_elapsed: 0,
            transaction_verify_elapsed: 0,
            fetch_elapsed: 0,
            fetch_fail_elapsed: 0,
            batch_execute: BatchExecutionTiming::default(),
            num_bank_switches: 0,
        }
    }
}

/// Measures times related to transaction execution in a slot.
#[derive(Debug, Default)]
pub struct BatchExecutionTiming {
    /// Time used by transaction execution.  Accumulated across multiple threads that are running
    /// `execute_batch()`.
    pub totals: ExecuteTimings,

    /// Wall clock time used by the transaction execution part of pipeline.
    /// [`ConfirmationTiming::replay_elapsed`] includes this time.  In microseconds.
    wall_clock_us: Saturating<u64>,

    /// Time used to execute transactions, via `execute_batch()`, in the thread that consumed the
    /// most time (in terms of total_thread_us) among rayon threads. Note that the slowest thread
    /// is determined each time a given group of batches is newly processed. So, this is a coarse
    /// approximation of wall-time single-threaded linearized metrics, discarding all metrics other
    /// than the arbitrary set of batches mixed with various transactions, which replayed slowest
    /// as a whole for each rayon processing session.
    ///
    /// When unified scheduler is enabled, this field isn't maintained, because it's not batched at
    /// all.
    slowest_thread: ThreadExecuteTimings,
}

impl BatchExecutionTiming {
    pub fn accumulate(
        &mut self,
        new_batch: ExecuteBatchesInternalMetrics,
        is_unified_scheduler_enabled: bool,
    ) {
        let Self {
            totals,
            wall_clock_us,
            slowest_thread,
        } = self;

        // These metric fields aren't applicable for the unified scheduler
        if !is_unified_scheduler_enabled {
            *wall_clock_us += new_batch.execute_batches_us;

            totals.saturating_add_in_place(TotalBatchesLen, new_batch.total_batches_len);
            totals.saturating_add_in_place(NumExecuteBatches, 1);
        }

        for thread_times in new_batch.execution_timings_per_thread.values() {
            totals.accumulate(&thread_times.execute_timings);
        }

        // This whole metric (replay-slot-end-to-end-stats) isn't applicable for the unified
        // scheduler.
        if !is_unified_scheduler_enabled {
            let slowest = new_batch
                .execution_timings_per_thread
                .values()
                .max_by_key(|thread_times| thread_times.total_thread_us);

            if let Some(slowest) = slowest {
                slowest_thread.accumulate(slowest);
                slowest_thread
                    .execute_timings
                    .saturating_add_in_place(NumExecuteBatches, 1);
            };
        }
    }
}

#[derive(Debug, Default)]
pub struct ThreadExecuteTimings {
    pub total_thread_us: Saturating<u64>,
    pub total_transactions_executed: Saturating<u64>,
    pub execute_timings: ExecuteTimings,
}

impl ThreadExecuteTimings {
    pub fn report_stats(&self, slot: Slot) {
        lazy! {
            datapoint_info!(
                "replay-slot-end-to-end-stats",
                ("slot", slot as i64, i64),
                ("total_thread_us", self.total_thread_us.0 as i64, i64),
                ("total_transactions_executed", self.total_transactions_executed.0 as i64, i64),
                // Everything inside the `eager!` block will be eagerly expanded before
                // evaluation of the rest of the surrounding macro.
                // Pass false because this code-path is never touched by unified scheduler.
                eager!{report_execute_timings!(self.execute_timings, false)}
            );
        };
    }

    pub fn accumulate(&mut self, other: &ThreadExecuteTimings) {
        self.execute_timings.accumulate(&other.execute_timings);
        self.total_thread_us += other.total_thread_us;
        self.total_transactions_executed += other.total_transactions_executed;
    }
}

#[derive(Default)]
pub struct ReplaySlotStats(ConfirmationTiming);
impl std::ops::Deref for ReplaySlotStats {
    type Target = ConfirmationTiming;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for ReplaySlotStats {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl ReplaySlotStats {
    pub fn report_stats(
        &self,
        slot: Slot,
        num_txs: usize,
        num_entries: usize,
        num_shreds: u64,
        bank_complete_time_us: u64,
        is_unified_scheduler_enabled: bool,
    ) {
        let confirmation_elapsed = if is_unified_scheduler_enabled {
            "confirmation_without_replay_us"
        } else {
            "confirmation_time_us"
        };
        let replay_elapsed = if is_unified_scheduler_enabled {
            "task_submission_us"
        } else {
            "replay_time"
        };
        let execute_batches_us = if is_unified_scheduler_enabled {
            None
        } else {
            Some(self.batch_execute.wall_clock_us.0 as i64)
        };

        lazy! {
            datapoint_info!(
                "replay-slot-stats",
                ("slot", slot as i64, i64),
                ("fetch_entries_time", self.fetch_elapsed as i64, i64),
                (
                    "fetch_entries_fail_time",
                    self.fetch_fail_elapsed as i64,
                    i64
                ),
                (
                    "entry_poh_verification_time",
                    self.poh_verify_elapsed as i64,
                    i64
                ),
                (
                    "entry_transaction_verification_time",
                    self.transaction_verify_elapsed as i64,
                    i64
                ),
                (confirmation_elapsed, self.confirmation_elapsed as i64, i64),
                (replay_elapsed, self.replay_elapsed as i64, i64),
                ("execute_batches_us", execute_batches_us, Option<i64>),
                ("num_bank_switches", self.num_bank_switches as i64, i64),
                (
                    "replay_total_elapsed",
                    self.started.elapsed().as_micros() as i64,
                    i64
                ),
                ("bank_complete_time_us", bank_complete_time_us, i64),
                ("total_transactions", num_txs as i64, i64),
                ("total_entries", num_entries as i64, i64),
                ("total_shreds", num_shreds as i64, i64),
                // Everything inside the `eager!` block will be eagerly expanded before
                // evaluation of the rest of the surrounding macro.
                eager!{report_execute_timings!(self.batch_execute.totals, is_unified_scheduler_enabled)}
            );
        };

        // Skip reporting replay-slot-end-to-end-stats entirely if unified scheduler is enabled,
        // because the whole metrics itself is only meaningful for rayon-based worker threads.
        //
        // See slowest_thread doc comment for details.
        if !is_unified_scheduler_enabled {
            self.batch_execute.slowest_thread.report_stats(slot);
        }

        // per_program_timings datapoints are only reported at the trace level, and all preparations
        // required to generate them can only occur when trace level is enabled.
        if log::log_enabled!(log::Level::Trace) {
            let mut per_pubkey_timings: Vec<_> = self
                .batch_execute
                .totals
                .details
                .per_program_timings
                .iter()
                .collect();
            per_pubkey_timings.sort_by_key(|b| cmp::Reverse(b.1.accumulated_us));
            let (total_us, total_units, total_count, total_errored_units, total_errored_count) =
                per_pubkey_timings.iter().fold(
                    (0, 0, 0, 0, 0),
                    |(sum_us, sum_units, sum_count, sum_errored_units, sum_errored_count), a| {
                        (
                            sum_us + a.1.accumulated_us.0,
                            sum_units + a.1.accumulated_units.0,
                            sum_count + a.1.count.0,
                            sum_errored_units + a.1.total_errored_units.0,
                            sum_errored_count + a.1.errored_txs_compute_consumed.len(),
                        )
                    },
                );

            for (pubkey, time) in per_pubkey_timings.iter().take(5) {
                datapoint_trace!(
                    "per_program_timings",
                    ("slot", slot as i64, i64),
                    ("pubkey", pubkey.to_string(), String),
                    ("execute_us", time.accumulated_us.0, i64),
                    ("accumulated_units", time.accumulated_units.0, i64),
                    ("errored_units", time.total_errored_units.0, i64),
                    ("count", time.count.0, i64),
                    (
                        "errored_count",
                        time.errored_txs_compute_consumed.len(),
                        i64
                    ),
                );
            }
            datapoint_info!(
                "per_program_timings",
                ("slot", slot as i64, i64),
                ("pubkey", "all", String),
                ("execute_us", total_us, i64),
                ("accumulated_units", total_units, i64),
                ("count", total_count, i64),
                ("errored_units", total_errored_units, i64),
                ("errored_count", total_errored_count, i64)
            );
        }
    }
}

#[derive(Default)]
pub struct ConfirmationProgress {
    pub last_entry: Hash,
    pub tick_hash_count: u64,
    pub num_shreds: u64,
    pub num_entries: usize,
    pub num_txs: usize,
    async_verification: Option<AsyncVerificationProgress>,
    /// Hash of the bank's final tick, which was replayed but is yet to be registered by
    /// [`finish_slot_replay`].
    final_tick_hash: Option<Hash>,
}

impl ConfirmationProgress {
    pub fn new(last_entry: Hash) -> Self {
        Self {
            last_entry,
            ..Self::default()
        }
    }

    pub fn new_with_async_verification(
        last_entry: Hash,
        async_verification: Option<AsyncVerificationProgress>,
    ) -> Self {
        debug_assert!(
            async_verification
                .as_ref()
                .map(|av| { av.pending_jobs == 0 && av.first_error.is_none() })
                .unwrap_or(true)
        );
        Self {
            last_entry,
            async_verification,
            ..Self::default()
        }
    }

    /// Returns whether all of the bank's entries were processed and its transactions scheduled for
    /// execution, such that only [`finish_slot_replay`] remains to be called once those
    /// transactions have finished executing (see [`Self::poll_ready_to_finish`]).
    pub fn is_pending_finish(&self) -> bool {
        self.final_tick_hash.is_some()
    }

    /// Polls whether the replay of `bank` is ready to be finished by [`finish_slot_replay`], i.e.
    /// all of its entries were processed and its transactions have finished executing, without
    /// blocking.
    ///
    /// Once the replay is pending finish, this ends the scheduler session of `bank` (see
    /// [`BankWithScheduler::poll_scheduler_session_ending`]). Before that, this returns
    /// [`Poll::Pending`] without touching the scheduler, since more transactions may still be
    /// scheduled.
    pub fn poll_ready_to_finish(&self, bank: &BankWithScheduler) -> Poll<()> {
        if !self.is_pending_finish() {
            return Poll::Pending;
        }
        bank.poll_scheduler_session_ending()
    }

    /// The tick height of `bank` once its replayed ticks are all registered.
    fn tick_height(&self, bank: &Bank) -> u64 {
        if self.final_tick_hash.is_some() {
            bank.tick_height() + 1
        } else {
            bank.tick_height()
        }
    }

    fn async_verification(
        &mut self,
        worker_pool: &ReplayVerificationWorkerPool,
    ) -> &mut AsyncVerificationProgress {
        self.async_verification
            .get_or_insert_with(|| AsyncVerificationProgress::new(worker_pool.job_capacity))
    }

    fn collect_available_verification_results(
        &mut self,
        poh_verify_elapsed: &mut u64,
        transaction_verify_elapsed: &mut u64,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let Some(async_verification) = self.async_verification.as_mut() else {
            return Ok(());
        };
        let result = async_verification.collect_available_results();
        let (poh_us, transaction_us) = async_verification.take_timings();
        *poh_verify_elapsed = poh_verify_elapsed.saturating_add(poh_us);
        *transaction_verify_elapsed = transaction_verify_elapsed.saturating_add(transaction_us);
        result
    }

    pub fn wait_for_all_verification_results(
        &mut self,
        poh_verify_elapsed: &mut u64,
        transaction_verify_elapsed: &mut u64,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let Some(async_verification) = self.async_verification.as_mut() else {
            return Ok(());
        };
        let result = async_verification.wait_for_all_results();
        let (poh_us, transaction_us) = async_verification.take_timings();
        *poh_verify_elapsed = poh_verify_elapsed.saturating_add(poh_us);
        *transaction_verify_elapsed = transaction_verify_elapsed.saturating_add(transaction_us);
        result
    }

    pub fn take_async_verification(&mut self) -> Option<AsyncVerificationProgress> {
        debug_assert!(
            self.async_verification
                .as_ref()
                .map(|av| { av.pending_jobs == 0 && av.first_error.is_none() })
                .unwrap_or(true)
        );
        self.async_verification.take()
    }
}

// return entries and signatures to the replay thread for deallocation to avoid creating unnecessary
// arena contention from the pool workers
enum AsyncVerificationResult {
    Poh {
        entries: Arc<VerificationBatch<Vec<entry::EntryVerificationData>>>,
        elapsed_us: u64,
        error: Option<BlockstoreProcessorError>,
    },
    Signatures {
        signatures: Arc<VerificationBatch<UnverifiedSignatures<Bytes>>>,
        elapsed_us: u64,
        error: Option<BlockstoreProcessorError>,
    },
}

// Wrapper used to track wall clock time for work that is split into multiple jobs and executed in
// parallel. The last job to finish will decrement remaining_jobs to 0 and record the total elapsed
// time since the batch was started.
struct VerificationBatch<T> {
    data: T,
    started: Instant,
    remaining_jobs: AtomicUsize,
}

impl<T> VerificationBatch<T> {
    fn finish_job(&self) -> u64 {
        if self.remaining_jobs.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.started.elapsed().as_micros() as u64
        } else {
            0
        }
    }
}

struct PohVerificationJob {
    entries: Arc<VerificationBatch<Vec<entry::EntryVerificationData>>>,
    range: Range<usize>,
    start_hash: Hash,
    slot: Slot,
    result_sender: Sender<AsyncVerificationResult>,
}

impl PohVerificationJob {
    fn run(self) {
        let Self {
            entries,
            range,
            start_hash,
            slot,
            result_sender,
        } = self;
        let verified = range.into_iter().all(|index| {
            let previous_hash = if index == 0 {
                &start_hash
            } else {
                &entries.data[index - 1].hash
            };
            entries.data[index].verify(previous_hash)
        });
        let elapsed_us = entries.finish_job();
        let error = (!verified).then(|| {
            warn!("Ledger proof of history failed at slot: {slot}");
            BlockstoreProcessorError::InvalidBlock(BlockError::InvalidEntryHash)
        });
        let _ = result_sender.send(AsyncVerificationResult::Poh {
            entries,
            elapsed_us,
            error,
        });
    }
}

struct SignaturesVerificationJob {
    signatures: Arc<VerificationBatch<UnverifiedSignatures<Bytes>>>,
    range: Range<usize>,
    slot: Slot,
    result_sender: Sender<AsyncVerificationResult>,
}

impl SignaturesVerificationJob {
    fn run(self) {
        let Self {
            signatures,
            mut range,
            slot,
            result_sender,
        } = self;
        let verified = range.all(|index| signatures.data.verify_signatures(index));
        let elapsed_us = signatures.finish_job();
        let error = (!verified).then_some(BlockstoreProcessorError::InvalidTransaction(
            TransactionError::SignatureFailure,
        ));
        if let Some(err) = &error {
            warn!("Ledger transaction signature verification failed at slot {slot}: {err}");
        }
        let _ = result_sender.send(AsyncVerificationResult::Signatures {
            signatures,
            elapsed_us,
            error,
        });
    }
}

enum VerificationJob {
    Poh(PohVerificationJob),
    Signatures(SignaturesVerificationJob),
}

impl VerificationJob {
    fn run(self) {
        match self {
            Self::Poh(job) => job.run(),
            Self::Signatures(job) => job.run(),
        }
    }
}

pub struct ReplayVerificationWorkerPool {
    inner: WorkerPool<VerificationJob>,
    job_capacity: usize,
}

impl ReplayVerificationWorkerPool {
    pub fn new(num_workers: NonZeroUsize) -> Self {
        // set the maximum number of jobs that can be sent replaying a completely full slot as
        // the capacity, so we avoid blocking the replay thread when sending work. ~8MB of
        // memory. Not load bearing, a smaller capacity would do, just cause more stalls.
        let job_capacity = (MAX_FEC_SETS_PER_SLOT as usize)
            // poh + signature verification
            .checked_mul(2)
            .unwrap()
            // each poh/signature batch can be split into multiple jobs, at most 1 for each worker
            .checked_mul(num_workers.get())
            .expect("verification job queue capacity overflow");
        Self::with_capacity(num_workers, job_capacity)
    }

    fn with_capacity(num_workers: NonZeroUsize, job_capacity: usize) -> Self {
        let config = WorkerPoolConfig {
            job_queue_capacity: NonZeroUsize::new(job_capacity)
                .expect("verification job queue capacity must be nonzero"),
            ..WorkerPoolConfig::new("solReplayVer", num_workers)
        };
        let inner = WorkerPool::spawn(config, |_worker_id| VerificationJob::run)
            .expect("failed to spawn replay verification workers");
        Self {
            inner,
            job_capacity,
        }
    }

    fn send(&self, job: VerificationJob) {
        self.inner.send(job);
    }
}

pub struct AsyncVerificationProgress {
    sender: Sender<AsyncVerificationResult>,
    receiver: Receiver<AsyncVerificationResult>,
    pending_jobs: usize,
    first_error: Option<BlockstoreProcessorError>,
    poh_verify_elapsed: u64,
    transaction_verify_elapsed: u64,
}

impl AsyncVerificationProgress {
    pub fn new(result_channel_capacity: usize) -> Self {
        assert_ne!(
            result_channel_capacity, 0,
            "verification result channel capacity must be nonzero"
        );
        let (sender, receiver) = crossbeam_channel::bounded(result_channel_capacity);
        Self {
            sender,
            receiver,
            pending_jobs: 0,
            first_error: None,
            poh_verify_elapsed: 0,
            transaction_verify_elapsed: 0,
        }
    }

    fn spawn_poh_verification(
        &mut self,
        worker_pool: &ReplayVerificationWorkerPool,
        entries: Vec<entry::EntryVerificationData>,
        start_hash: Hash,
        slot: Slot,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let item_count = entries.len();
        if item_count == 0 {
            return Ok(());
        }
        let sender = self.sender.clone();
        self.send_jobs(worker_pool, entries, item_count, move |range, entries| {
            VerificationJob::Poh(PohVerificationJob {
                entries,
                range,
                start_hash,
                slot,
                result_sender: sender.clone(),
            })
        })
    }

    fn spawn_signature_verification(
        &mut self,
        worker_pool: &ReplayVerificationWorkerPool,
        signatures: UnverifiedSignatures<Bytes>,
        slot: Slot,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let item_count = signatures.len();
        if item_count == 0 {
            return Ok(());
        }
        let sender = self.sender.clone();
        self.send_jobs(
            worker_pool,
            signatures,
            item_count,
            move |range, signatures| {
                VerificationJob::Signatures(SignaturesVerificationJob {
                    signatures,
                    range,
                    slot,
                    result_sender: sender.clone(),
                })
            },
        )
    }

    fn send_jobs<T>(
        &mut self,
        worker_pool: &ReplayVerificationWorkerPool,
        data: T,
        item_count: usize,
        create_job: impl Fn(Range<usize>, Arc<VerificationBatch<T>>) -> VerificationJob,
    ) -> result::Result<(), BlockstoreProcessorError> {
        debug_assert!(item_count > 0);
        let job_count = worker_pool.inner.num_workers().min(item_count);
        let result_capacity = self.sender.capacity().unwrap();
        assert!(
            self.pending_jobs <= result_capacity,
            "verification pending job count exceeds result channel capacity"
        );

        // Split the work evenly across workers. This is kinda naive but a good first impl.
        let items_per_job = item_count / job_count;
        let remainder = item_count % job_count;

        // wrap the data in Arc<VerificationBatch> so that we can track the wall clock time to
        // verify the whole thing
        let data = Arc::new(VerificationBatch {
            data,
            started: Instant::now(),
            remaining_jobs: AtomicUsize::new(job_count),
        });

        let mut range_start = 0;
        for job_index in 0..job_count {
            // The workers can be shared across banks. We never want them to stall because they've
            // done their job but can't post the result.
            if self.pending_jobs == result_capacity {
                let result = self.receiver.recv().map_err(|_| {
                    BlockstoreProcessorError::InvalidBlock(BlockError::InvalidEntryHash)
                })?;
                self.apply_result(result);
            }

            // the first `remainder` workers get an extra item each
            let range_end = range_start + items_per_job + usize::from(job_index < remainder);
            self.pending_jobs = self
                .pending_jobs
                .checked_add(1)
                .expect("verification pending job count overflow");
            worker_pool.send(create_job(range_start..range_end, Arc::clone(&data)));
            range_start = range_end;
        }

        // all jobs must be sent before returning an error because
        // `VerificationBatch::remaining_jobs` was initialized with `job_count`
        if let Some(error) = self.first_error.take() {
            return Err(error);
        }
        Ok(())
    }

    // Collects all available results from the channel.
    fn collect_available_results(&mut self) -> result::Result<(), BlockstoreProcessorError> {
        while let Ok(result) = self.receiver.try_recv() {
            self.apply_result(result);
        }
        if let Some(error) = self.first_error.take() {
            return Err(error);
        }
        Ok(())
    }

    // Waits for all pending jobs to complete and collects their results.
    //
    // This MUST be called at the end of a slot.
    fn wait_for_all_results(&mut self) -> result::Result<(), BlockstoreProcessorError> {
        while self.pending_jobs > 0 {
            let result = self.receiver.recv().map_err(|_| {
                BlockstoreProcessorError::InvalidBlock(BlockError::InvalidEntryHash)
            })?;
            self.apply_result(result);
        }
        if let Some(error) = self.first_error.take() {
            return Err(error);
        }
        Ok(())
    }

    fn apply_result(&mut self, result: AsyncVerificationResult) {
        self.pending_jobs = self
            .pending_jobs
            .checked_sub(1)
            .expect("verification result without a pending job");

        let error = match result {
            AsyncVerificationResult::Poh {
                entries,
                elapsed_us,
                error,
            } => {
                self.poh_verify_elapsed = self.poh_verify_elapsed.saturating_add(elapsed_us);
                drop(entries);
                error
            }
            AsyncVerificationResult::Signatures {
                signatures,
                elapsed_us,
                error,
            } => {
                self.transaction_verify_elapsed =
                    self.transaction_verify_elapsed.saturating_add(elapsed_us);
                drop(signatures);
                error
            }
        };

        if self.first_error.is_none() {
            self.first_error = error;
        }
    }

    fn take_timings(&mut self) -> (u64, u64) {
        (
            mem::take(&mut self.poh_verify_elapsed),
            mem::take(&mut self.transaction_verify_elapsed),
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn confirm_slot(
    blockstore: &Blockstore,
    bank: &BankWithScheduler,
    shred_version: u16,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    timing: &mut ConfirmationTiming,
    progress: &mut ConfirmationProgress,
    skip_verification: bool,
    entry_notification_sender: Option<&EntryNotifierSender>,
    finalization_cert_sender: Option<&Sender<SmallVec<[Certificate; 2]>>>,
    allow_dead_slots: bool,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    let slot = bank.slot();

    let (slot_components, completed_ranges, slot_full) = {
        let mut load_elapsed = Measure::start("load_elapsed");
        let load_result = blockstore
            .get_slot_component_views_with_shred_info(slot, progress.num_shreds, allow_dead_slots)
            .map_err(BlockstoreProcessorError::FailedToLoadEntries);
        load_elapsed.stop();
        if load_result.is_err() {
            timing.fetch_fail_elapsed += load_elapsed.as_us();
        } else {
            timing.fetch_elapsed += load_elapsed.as_us();
        }
        load_result
    }?;

    // Process block components for Alpenglow slots. Note that we don't need to run migration checks
    // for BlockMarkers here, despite BlockMarkers only being active post-Alpenglow. Here's why:
    //
    // Post-Alpenglow migration - validators that have Alpenglow enabled can parse BlockComponents.
    // Things just work.
    //
    // Pre-Alpenglow migration, suppose a validator receives a BlockMarker:
    //
    // (1) validators *incapable* of processing BlockMarkers will mark the slot as dead on shred
    //     ingest in blockstore.
    //
    // (2) validators *capable* of processing BlockMarkers will store the BlockMarkers in shred
    //     ingest, run through this verifying code here, and then error out when processing a
    //     BlockMarker, resulting in the slot being marked as dead.
    // Only replay that starts at the persisted UpdateParent FEC set may accept
    // UpdateParent as its first parent marker. From-shred-zero replay still
    // requires a block header before UpdateParent.
    let replay_starts_at_update_parent = bank.feature_set.snapshot().alpenglow_fast_leader_handover
        && migration_status.should_allow_block_markers(slot)
        && leader_slot_index(slot) == 0
        && blockstore
            .meta(slot)
            .expect("Blockstore operations must succeed")
            .is_some_and(|meta| {
                meta.has_update_parent()
                    && progress.num_shreds == u64::from(meta.replay_fec_set_index)
            });
    let mut processor = bank.block_component_processor.write().unwrap();

    // Find the index of the last EntryBatch in slot_components
    let last_entry_batch_index = slot_components
        .iter()
        .rposition(|bc| matches!(bc, ParsedBlockComponent::EntryBatch(_)));

    for (ix, (completed_range, component)) in
        completed_ranges.iter().zip(slot_components).enumerate()
    {
        let num_shreds = completed_range.end - completed_range.start;
        let is_final = slot_full && ix == completed_ranges.len() - 1;

        match component {
            ParsedBlockComponent::EntryBatch(entries) => {
                let slot_full = slot_full && ix == last_entry_batch_index.unwrap();

                // Skip block component validation for genesis block. Slot 0 is handled specially,
                // since it won't have the required block markers.
                if slot != 0 {
                    processor
                        .on_entry_batch(migration_status, slot, &entries, is_final)
                        .inspect_err(|err| {
                            warn!(
                                "BlockComponentProcessor::on_entry_batch() for slot {slot} failed \
                                 with {err}"
                            );
                        })?;
                }

                confirm_slot_entries(
                    bank,
                    replay_verification_worker_pool,
                    (entries, num_shreds as u64, slot_full),
                    timing,
                    progress,
                    skip_verification,
                    entry_notification_sender,
                    migration_status,
                )?;
            }
            ParsedBlockComponent::BlockMarker(marker) => {
                let block_footer = match &marker {
                    VersionedBlockMarker::V1(marker) => marker.as_block_footer().cloned(),
                };
                if let Some(parent_bank) = bank.parent() {
                    let allow_initial_update_parent =
                        replay_starts_at_update_parent && marker.is_update_parent();
                    processor
                        .on_marker(
                            bank,
                            parent_bank,
                            shred_version,
                            marker,
                            allow_initial_update_parent,
                            finalization_cert_sender,
                            migration_status,
                        )
                        .inspect_err(|err| {
                            if !matches!(
                                err,
                                BlockComponentProcessorError::AbandonedBank(_)
                                    | BlockComponentProcessorError::AlpenglowMigrationTransition
                            ) {
                                warn!(
                                    "BlockComponentProcessor::on_marker() for slot {slot} failed \
                                     with {err}"
                                );
                            }
                        })?;
                    if let Some(block_footer) = block_footer
                        && let Some(entry_notification_sender) = entry_notification_sender
                        && let Err(err) = send_entry_notification(
                            entry_notification_sender,
                            EntryNotification::BlockFooter {
                                slot,
                                bank_id: bank.bank_id(),
                                block_footer: Box::new(block_footer),
                            },
                        )
                    {
                        warn!(
                            "Slot {slot} block footer entry_notification_sender send failed: \
                             {err:?}"
                        );
                    }
                }
                progress.num_shreds += num_shreds as u64;
            }
        }

        // Skip block component validation for genesis block. Slot 0 is handled specially,
        // since it won't have the required block markers.
        if is_final && slot != 0 {
            processor.on_final(migration_status, slot, bank.parent_slot())?;
        }
    }

    Ok(())
}

/// Completes the replay of a bank whose entries were all processed by [`confirm_slot`], by applying
/// its block footer and registering its final tick. This is a no-op if the bank's replay isn't
/// pending finish (see [`ConfirmationProgress::is_pending_finish`]).
///
/// This modifies account state, so it must only be called once all of the bank's transactions have
/// finished executing (see [`ConfirmationProgress::poll_ready_to_finish`]). The bank is complete
/// afterwards.
pub fn finish_slot_replay(
    bank: &BankWithScheduler,
    progress: &mut ConfirmationProgress,
) -> result::Result<(), BlockstoreProcessorError> {
    let Some(final_tick_hash) = progress.final_tick_hash.take() else {
        return Ok(());
    };

    bank.block_component_processor
        .write()
        .unwrap()
        .apply_pending_footer(bank)
        .map_err(BlockComponentProcessorError::UpdateBankFooter)?;

    bank.register_tick(&final_tick_hash);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
fn confirm_slot_entries(
    bank: &BankWithScheduler,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    slot_entries_load_result: (Vec<EntryView<Bytes>>, u64, bool),
    timing: &mut ConfirmationTiming,
    progress: &mut ConfirmationProgress,
    skip_verification: bool,
    entry_notification_sender: Option<&EntryNotifierSender>,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    let ConfirmationTiming {
        confirmation_elapsed,
        replay_elapsed,
        poh_verify_elapsed,
        transaction_verify_elapsed,
        ..
    } = timing;

    let confirmation_elapsed_timer = Measure::start("confirmation_elapsed");
    defer! {
        *confirmation_elapsed += confirmation_elapsed_timer.end_as_us();
    };

    let slot = bank.slot();
    let bank_id = bank.bank_id();
    let (entries, num_shreds, slot_full) = slot_entries_load_result;
    if slot_full {
        bank.set_accounts_lt_hash_async_progress_is_at_end();
    }
    let num_entries = entries.len();
    let mut entry_tx_starting_indexes = Vec::with_capacity(num_entries);
    let mut entry_tx_starting_index = progress.num_txs;
    let num_txs = entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            if let Some(entry_notification_sender) = entry_notification_sender {
                let entry_index = progress.num_entries.saturating_add(i);
                if let Err(err) = send_entry_notification(
                    entry_notification_sender,
                    EntryNotification::Entry {
                        slot,
                        bank_id,
                        index: entry_index,
                        entry: entry.into(),
                        starting_transaction_index: entry_tx_starting_index,
                    },
                ) {
                    warn!(
                        "Slot {slot}, entry {entry_index} entry_notification_sender send failed: \
                         {err:?}"
                    );
                }
            }
            let num_txs = entry.transactions.len();
            let next_tx_starting_index = entry_tx_starting_index.saturating_add(num_txs);
            entry_tx_starting_indexes.push(entry_tx_starting_index);
            entry_tx_starting_index = next_tx_starting_index;
            num_txs
        })
        .sum::<usize>();
    trace!(
        "Fetched entries for slot {slot}, num_entries: {num_entries}, num_shreds: {num_shreds}, \
         num_txs: {num_txs}, slot_full: {slot_full}",
    );

    if !skip_verification {
        let tick_height = progress.tick_height(bank);
        let tick_hash_count = &mut progress.tick_hash_count;
        verify_ticks(
            bank,
            tick_height,
            &entries,
            slot_full,
            tick_hash_count,
            migration_status,
        )
        .map_err(|err| {
            warn!(
                "{:#?}, slot: {}, entry len: {}, tick_height: {}, last entry: {}, last_blockhash: \
                 {}, shred_index: {}, slot_full: {}",
                err,
                slot,
                num_entries,
                tick_height,
                progress.last_entry,
                bank.last_blockhash(),
                num_shreds,
                slot_full,
            );
            err
        })?;
    }

    let last_entry_hash = entries.last().map(|e| e.hash);
    let verify_entries =
        (!skip_verification).then(|| entry::entry_views_to_verification_data(&entries));

    let validate_and_hash_transaction = {
        let bank = bank.clone_with_scheduler();
        move |unsanitized: UnsanitizedTransactionView<Bytes>| {
            bank.verify_transaction(unsanitized, TransactionVerificationMode::HashOnly)
        }
    };

    let entry::ValidatedHashedTransactions {
        entries,
        unverified_signatures,
    } = match entry::validate_and_hash_transactions(
        entries,
        num_txs,
        transaction_hash_verify_thread_pool(),
        validate_and_hash_transaction,
    ) {
        Ok(txs) => txs,
        Err(err) => {
            warn!(
                "Ledger transaction hash verification failed at slot: {}",
                bank.slot()
            );
            return Err(err.into());
        }
    };
    let mut replay_timer = Measure::start("replay_elapsed");
    let replay_entries =
        entries
            .into_iter()
            .zip(entry_tx_starting_indexes)
            .map(|(entry, starting_index)| {
                Ok(ReplayEntry {
                    entry,
                    starting_index,
                })
            });

    let schedule_result = schedule_entries(bank, replay_entries);
    replay_timer.stop();
    *replay_elapsed += replay_timer.as_us();

    if let Some(verify_entries) = verify_entries {
        let start_hash = progress.last_entry;
        datapoint_debug!(
            "verify-batch-size",
            ("size", verify_entries.len() as i64, i64)
        );
        progress
            .async_verification(replay_verification_worker_pool)
            .spawn_poh_verification(
                replay_verification_worker_pool,
                verify_entries,
                start_hash,
                slot,
            )?;
    }

    if !skip_verification {
        progress
            .async_verification(replay_verification_worker_pool)
            .spawn_signature_verification(
                replay_verification_worker_pool,
                unverified_signatures,
                slot,
            )?;
    }

    // Registering the final tick waits for all of the block's transactions to finish executing.
    // Defer it to `finish_slot_replay()`, so that the caller isn't blocked on execution.
    if let Some(hash) = schedule_result? {
        if progress.final_tick_hash.is_some() {
            return Err(BlockError::TooManyTicks.into());
        }
        progress.final_tick_hash = Some(hash);
    }

    progress
        .collect_available_verification_results(poh_verify_elapsed, transaction_verify_elapsed)?;

    progress.num_shreds += num_shreds;
    progress.num_entries += num_entries;
    progress.num_txs += num_txs;
    if let Some(last_entry_hash) = last_entry_hash {
        progress.last_entry = last_entry_hash;
    }

    Ok(())
}

// Special handling required for processing the entries in slot 0
#[allow(clippy::too_many_arguments)]
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
fn process_bank_0(
    bank0: &BankWithScheduler,
    shred_version: u16,
    blockstore: &Blockstore,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    assert_eq!(bank0.slot(), 0);
    let mut progress = ConfirmationProgress::new(bank0.last_blockhash());
    confirm_full_slot(
        blockstore,
        bank0,
        shred_version,
        replay_verification_worker_pool,
        opts,
        &mut progress,
        entry_notification_sender,
        &mut ExecuteTimings::default(),
        migration_status,
    )
    .map_err(|err| match err {
        err @ BlockstoreProcessorError::InvalidTransaction(_) => panic!("{err}"),
        _ => BlockstoreProcessorError::FailedToReplayBank0,
    })?;
    bank0.set_block_id(Some(BlockId::from(
        blockstore
            .get_block_id(bank0.slot(), migration_status)?
            .expect("block id for a full slot must exist"),
    )));
    bank0.freeze();
    if blockstore.is_primary_access() {
        blockstore.insert_bank_hash(bank0.slot(), bank0.hash(), false);
    }

    if let Some(transaction_status_sender) = transaction_status_sender {
        transaction_status_sender.send_transaction_status_freeze_message(bank0);
    }

    Ok(())
}

fn cleanup_outdated_tower_bft_startup_banks(
    root_bank: &Bank,
    blockstore: &Blockstore,
    slots_to_cleanup: &[(Slot, BankId)],
) {
    root_bank.mark_banks_removed(slots_to_cleanup);

    for &(slot, _) in slots_to_cleanup {
        root_bank.clear_slot_signatures(slot);
        root_bank.prune_program_cache_by_deployment_slot(slot);
        reset_dead_if_primary_access(blockstore, slot);
    }
}

/// Clean up failed startup slots and restart processing from the given genesis slot
///
/// `first_alpenglow_bank` and any current `pending_slots` banks are removed from runtime caches,
/// and their dead statuses are reset.
/// `pending_slots` is the current child blocks left to be processed. We clear and update
/// this with the children of `genesis_slot` instead.
fn cleanup_and_populate_pending_from_alpenglow_genesis(
    first_alpenglow_bank: &BankWithScheduler,
    genesis_slot: Slot,
    bank_forks: &RwLock<BankForks>,
    blockstore: &Blockstore,
    leader_schedule_cache: &LeaderScheduleCache,
    pending_slots: &mut Vec<(SlotMeta, Bank, Hash)>,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    // The frontier is now out of date, as all banks were created as TowerBFT banks.
    // Cleanup all the banks in the frontier and recreate them as Alpenglow banks.
    let slots_to_cleanup =
        std::iter::once((first_alpenglow_bank.slot(), first_alpenglow_bank.bank_id()))
            .chain(
                pending_slots
                    .iter()
                    .map(|(_, bank, _)| (bank.slot(), bank.bank_id())),
            )
            .collect::<Vec<_>>();
    let root_bank = bank_forks.read().unwrap().root_bank();
    cleanup_outdated_tower_bft_startup_banks(&root_bank, blockstore, &slots_to_cleanup);

    let genesis_slot_meta = blockstore
        .meta(genesis_slot)
        .map_err(|err| {
            error!("Failed to load meta for slot {genesis_slot}: {err:?}");
            BlockstoreProcessorError::FailedToLoadMeta
        })?
        .unwrap();

    warn!(
        "{}: load_frozen_forks() restart processing from {genesis_slot} treating further blocks \
         as Alpenglow banks",
        migration_status.my_pubkey()
    );
    // Clear current child bank frontier
    pending_slots.clear();
    // And queue up children of genesis instead
    process_next_slots(
        &bank_forks.read().unwrap().get(genesis_slot).unwrap(),
        &genesis_slot_meta,
        blockstore,
        leader_schedule_cache,
        pending_slots,
        opts,
        transaction_status_sender,
        migration_status,
    )?;

    Ok(())
}

// Given a bank, clear stale history for UpdateParent children and add complete children to the
// pending slots queue.
fn process_next_slots(
    bank: &Arc<Bank>,
    meta: &SlotMeta,
    blockstore: &Blockstore,
    leader_schedule_cache: &LeaderScheduleCache,
    pending_slots: &mut Vec<(SlotMeta, Bank, Hash)>,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    if meta.next_slots.is_empty() {
        return Ok(());
    }

    // This is a fork point if there are multiple children, create a new child bank for each fork
    for next_slot in &meta.next_slots {
        if opts
            .halt_at_slot
            .is_some_and(|halt_at_slot| *next_slot > halt_at_slot)
        {
            continue;
        }
        if !opts.allow_dead_slots && blockstore.is_dead(*next_slot) {
            continue;
        }

        let next_meta = blockstore
            .meta(*next_slot)
            .map_err(|err| {
                warn!("Failed to load meta for slot {next_slot}: {err:?}");
                BlockstoreProcessorError::FailedToLoadMeta
            })?
            .unwrap();

        // Clear pre-UpdateParent transaction history before filtering out partial slots. Those
        // slots resume from the UpdateParent boundary in ReplayStage and will not request another
        // purge after restart. Wait here so startup cannot expose the slot before cleanup finishes.
        if next_meta.has_update_parent() {
            if let Some(transaction_status_sender) = transaction_status_sender {
                transaction_status_sender
                    .send_purge_transaction_history_for_slot(
                        *next_slot,
                        TransactionHistoryPurgeSource::StartupReplay,
                        TransactionHistoryPurgeInput::ReplayStage,
                        /*wait_until_finished:*/ true,
                    )
                    .map_err(|err| {
                        BlockstoreProcessorError::FailedToRequestTransactionHistoryPurge(
                            *next_slot, err,
                        )
                    })?;
            } else if blockstore.is_primary_access() {
                blockstore
                    .purge_transaction_history_for_replay_slot_exact(*next_slot)
                    .map_err(|err| {
                        BlockstoreProcessorError::FailedToPurgeTransactionHistory(*next_slot, err)
                    })?;
            }
        }

        // Only process full slots in blockstore_processor, replay_stage
        // handles any partials
        if next_meta.is_full() {
            if !opts.skip_inter_slot_verification {
                let parent_block_id = bank.block_id();
                if migration_status.should_allow_block_markers(*next_slot)
                    && bank.slot() != 0
                    && parent_block_id != Some(BlockId::from(next_meta.parent_block_id))
                {
                    warn!(
                        "startup replay deferring slot {next_slot}: parent {} has block id {:?}, \
                         but SlotMeta expects {:?}",
                        bank.slot(),
                        parent_block_id,
                        next_meta.parent_block_id,
                    );
                    continue;
                }
            }

            let next_bank = Bank::new_from_parent(
                bank.clone(),
                leader_schedule_cache
                    .slot_leader_at(*next_slot, Some(bank))
                    .unwrap(),
                *next_slot,
            );
            set_alpenglow_ticks(&next_bank, migration_status);
            trace!(
                "New bank for slot {}, parent slot is {}",
                next_slot,
                bank.slot(),
            );
            pending_slots.push((next_meta, next_bank, bank.last_blockhash()));
        }
    }

    // Reverse sort by slot, so the next slot to be processed can be popped
    pending_slots.sort_by_key(|b| cmp::Reverse(b.1.slot()));
    Ok(())
}

/// Set alpenglow bank tick height.
///
/// For alpenglow banks the bank tick height is `max_tick_height` - 1, as only the Alpentick
/// (fake tick to signal bank completion) will be present.
///
/// For PoH banks this is 0.
pub fn set_alpenglow_ticks(bank: &Bank, migration_status: &MigrationStatus) {
    if !migration_status.should_have_alpenglow_ticks(bank.slot()) {
        // PoH Bank do not adjust ticks
        return;
    }

    info!(
        "Alpenglow: Setting tick height for slot {} to {}",
        bank.slot(),
        bank.max_tick_height() - 1
    );
    bank.set_tick_height(bank.max_tick_height() - 1);
}

/// Removes a bank that failed startup replay, after its replay has quiesced.
///
/// Returns the error if replay should stop, which only happens for an invalid
/// block with `abort_on_invalid_block` set.
#[allow(clippy::too_many_arguments)]
fn handle_failed_startup_slot(
    bank: &BankWithScheduler,
    error: BlockstoreProcessorError,
    bank_forks: &RwLock<BankForks>,
    blockstore: &Blockstore,
    leader_schedule_cache: &LeaderScheduleCache,
    pending_slots: &mut Vec<(SlotMeta, Bank, Hash)>,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    // Every announced bank that fails replay is closed, as in live replay,
    // including one interrupted for the Alpenglow transition: its slot is
    // replayed again under a new bank id.
    if let Some(dead_bank_callback) = &opts.dead_bank_callback {
        dead_bank_callback(bank, &error);
    }

    if error.is_alpenglow_migration_transition() {
        assert!(bank_forks.write().unwrap().remove(bank.slot()).is_some());
        assert!(migration_status.is_ready_to_enable());
        // This was the first Alpenglow block. Enable Alpenglow and replay it with
        // Alpenglow rules. Handle the transition even when `abort_on_invalid_block`
        // is set because the bank is not invalid; it was deliberately interrupted
        // while configured for TowerBFT.
        let genesis_slot = migration_status.enable_alpenglow_during_startup();

        // We need to clear pending_slots as it might contain Alpenglow blocks initialized as TowerBFT banks.
        // Clear and populate pending slots from alpenglow genesis
        return cleanup_and_populate_pending_from_alpenglow_genesis(
            bank,
            genesis_slot,
            bank_forks,
            blockstore,
            leader_schedule_cache,
            pending_slots,
            opts,
            transaction_status_sender,
            migration_status,
        );
    }

    bank_forks.write().unwrap().clear_bank(bank.slot(), false);

    if opts.abort_on_invalid_block {
        return Err(error);
    }
    Ok(())
}

/// Starting with the root slot corresponding to `start_slot_meta`, iteratively
/// find and process children slots from the blockstore.
///
/// Returns a tuple (a, b) where a is the number of slots processed and b is
/// the number of newly found cluster roots.
#[allow(clippy::too_many_arguments)]
fn load_frozen_forks(
    bank_forks: &RwLock<BankForks>,
    shred_version: u16,
    start_slot_meta: &SlotMeta,
    blockstore: &Blockstore,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    leader_schedule_cache: &LeaderScheduleCache,
    opts: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    timing: &mut ExecuteTimings,
    snapshot_controller: Option<&SnapshotController>,
) -> result::Result<(u64, usize), BlockstoreProcessorError> {
    let migration_status = bank_forks.read().unwrap().migration_status();
    let blockstore_max_root = blockstore.max_root();
    let mut root = bank_forks.read().unwrap().root();
    let max_root = std::cmp::max(root, blockstore_max_root);
    info!(
        "load_frozen_forks() bank forks root: {root}, latest root from blockstore: \
         {blockstore_max_root}, max_root: {max_root}",
    );

    // The total number of slots processed
    let mut total_slots_processed = 0;
    // The total number of newly identified root slots
    let mut total_rooted_slots = 0;

    let mut pending_slots = vec![];
    process_next_slots(
        &bank_forks
            .read()
            .unwrap()
            .get(start_slot_meta.slot)
            .unwrap(),
        start_slot_meta,
        blockstore,
        leader_schedule_cache,
        &mut pending_slots,
        opts,
        transaction_status_sender,
        &migration_status,
    )?;

    if Some(bank_forks.read().unwrap().root()) != opts.halt_at_slot {
        let mut all_banks = HashMap::new();

        const STATUS_REPORT_INTERVAL: Duration = Duration::from_secs(2);
        let mut last_status_report = Instant::now();
        let mut slots_processed = 0;
        let mut txs = 0;
        let mut set_root_us = 0;
        let mut root_retain_us = 0;
        let mut process_single_slot_us = 0;
        let mut voting_us = 0;

        let mut async_verification = None;
        while !pending_slots.is_empty() {
            timing.details.per_program_timings.clear();
            let (meta, bank, last_entry_hash) = pending_slots.pop().unwrap();
            let slot = bank.slot();
            if last_status_report.elapsed() > STATUS_REPORT_INTERVAL {
                let secs = last_status_report.elapsed().as_secs() as f32;
                let slots_per_sec = slots_processed as f32 / secs;
                let txs_per_sec = txs as f32 / secs;
                info!(
                    "processing ledger: slot={slot}, root_slot={root} slots={slots_processed}, \
                     slots/s={slots_per_sec}, txs/s={txs_per_sec}"
                );
                debug!(
                    "processing ledger timing: set_root_us={set_root_us}, \
                     root_retain_us={root_retain_us}, \
                     process_single_slot_us:{process_single_slot_us}, voting_us: {voting_us}"
                );

                last_status_report = Instant::now();
                slots_processed = 0;
                txs = 0;
                set_root_us = 0;
                root_retain_us = 0;
                process_single_slot_us = 0;
                voting_us = 0;
            }

            let mut progress = ConfirmationProgress::new_with_async_verification(
                last_entry_hash,
                async_verification.take(),
            );
            // Live replay restarts UpdateParent slots from the marker's FEC set.
            // Startup replay must use the same offset or a restarted validator can
            // execute the obsolete optimistic-parent prefix.
            if bank.feature_set.snapshot().alpenglow_fast_leader_handover
                && migration_status.should_allow_block_markers(slot)
                && leader_slot_index(slot) == 0
                && meta.has_update_parent()
            {
                progress.num_shreds = u64::from(meta.replay_fec_set_index);
            }
            let mut m = Measure::start("process_single_slot");
            let bank = bank_forks.write().unwrap().insert(bank);
            // Announce the bank only once it is taken up for replay and in bank_forks:
            // pending banks can be pruned by a new root or rebuilt for Alpenglow
            // without replay.
            if let Some(new_bank_callback) = &opts.new_bank_callback {
                new_bank_callback(&bank);
            }
            if let Err(error) = process_single_slot(
                blockstore,
                &bank,
                shred_version,
                replay_verification_worker_pool,
                opts,
                &mut progress,
                transaction_status_sender,
                entry_notification_sender,
                timing,
                &migration_status,
            ) {
                // Match steady state replay's clear_slots() before removing the failed bank.
                let _ = progress.wait_for_all_verification_results(&mut 0, &mut 0);
                bank.quiesce_transaction_execution();
                let _ = bank.wait_for_completed_scheduler();

                handle_failed_startup_slot(
                    &bank,
                    error,
                    bank_forks,
                    blockstore,
                    leader_schedule_cache,
                    &mut pending_slots,
                    opts,
                    transaction_status_sender,
                    &migration_status,
                )?;
                continue;
            }
            async_verification = progress.take_async_verification();
            txs += progress.num_txs;

            // Block must be frozen by this point; otherwise,
            // process_single_slot() would have errored above.
            assert!(bank.is_frozen());
            all_banks.insert(bank.slot(), bank.clone_with_scheduler());
            m.stop();
            process_single_slot_us += m.as_us();

            let mut m = Measure::start("voting");
            // If we've reached the last known root in blockstore, start looking
            // for newer cluster confirmed roots
            let new_root_bank = {
                if bank_forks.read().unwrap().root() >= max_root {
                    supermajority_root_from_vote_accounts(
                        bank.total_epoch_stake(),
                        &bank.vote_accounts(),
                        &migration_status,
                    ).and_then(|supermajority_root| {
                        if supermajority_root > root {
                            // If there's a cluster confirmed root greater than our last
                            // replayed root, then because the cluster confirmed root should
                            // be descended from our last root, it must exist in `all_banks`
                            let cluster_root_bank = all_banks.get(&supermajority_root).unwrap();

                            // cluster root must be a descendant of our root, otherwise something
                            // is drastically wrong
                            assert!(cluster_root_bank.ancestors.contains_key(&root));
                            info!(
                                "blockstore processor found new cluster confirmed root: {}, observed in bank: {}",
                                cluster_root_bank.slot(), bank.slot()
                            );

                            // Ensure cluster-confirmed root and parents are set as root in blockstore
                            let mut rooted_slots = vec![];
                            let mut new_root_bank = cluster_root_bank.clone_without_scheduler();
                            loop {
                                if new_root_bank.slot() == root { break; } // Found the last root in the chain, yay!
                                assert!(new_root_bank.slot() > root);

                                rooted_slots.push((new_root_bank.slot(), Some(new_root_bank.hash())));
                                // As noted, the cluster confirmed root should be descended from
                                // our last root; therefore parent should be set
                                new_root_bank = new_root_bank.parent().unwrap();
                            }
                            total_rooted_slots += rooted_slots.len();
                            if blockstore.is_primary_access() {
                                blockstore
                                    .mark_slots_as_if_rooted_normally_at_startup(rooted_slots, true)
                                    .expect("Blockstore::mark_slots_as_if_rooted_normally_at_startup() should succeed");
                            }
                            Some(cluster_root_bank)
                        } else {
                            None
                        }
                    })
                } else if blockstore.is_root(slot) {
                    Some(&bank)
                } else {
                    None
                }
            }.filter(|new_root_bank| {
                // In the case that we've restarted while the migrationary period is going on but before alpenglow
                // is enabled, don't root blocks past the migration slot
                migration_status.should_root_during_startup(new_root_bank.slot())
            });
            m.stop();
            voting_us += m.as_us();

            if let Some(new_root_bank) = new_root_bank {
                let mut m = Measure::start("set_root");
                root = new_root_bank.slot();

                leader_schedule_cache.set_root(new_root_bank);
                new_root_bank.root_program_cache(&bank_forks.read().unwrap());
                let _ = bank_forks
                    .write()
                    .unwrap()
                    .set_root(root, snapshot_controller, None);
                m.stop();
                set_root_us += m.as_us();

                // Filter out all non descendants of the new root
                let mut m = Measure::start("filter pending slots");
                pending_slots
                    .retain(|(_, pending_bank, _)| pending_bank.ancestors.contains_key(&root));
                all_banks.retain(|_, bank| bank.ancestors.contains_key(&root));
                m.stop();
                root_retain_us += m.as_us();

                // If this root bank activated the feature flag, update migration status
                if migration_status.is_pre_feature_activation()
                    && let Some(slot) = bank_forks
                        .read()
                        .unwrap()
                        .root_bank()
                        .feature_set
                        .activated_slot(&agave_feature_set::alpenglow::id())
                {
                    migration_status.record_feature_activation(slot);
                }
            }

            slots_processed += 1;
            total_slots_processed += 1;

            trace!(
                "Bank for {}slot {} is complete",
                if root == slot { "root " } else { "" },
                slot,
            );

            let done_processing = opts
                .halt_at_slot
                .map(|halt_at_slot| slot >= halt_at_slot)
                .unwrap_or(false);
            if done_processing {
                if opts.run_final_accounts_hash_calc {
                    bank.run_final_hash_calc();
                }
                break;
            }

            process_next_slots(
                &bank,
                &meta,
                blockstore,
                leader_schedule_cache,
                &mut pending_slots,
                opts,
                transaction_status_sender,
                &migration_status,
            )?;
        }
    } else if opts.run_final_accounts_hash_calc {
        bank_forks.read().unwrap().root_bank().run_final_hash_calc();
    }

    Ok((total_slots_processed, total_rooted_slots))
}

// `roots` is sorted largest to smallest by root slot
fn supermajority_root(roots: &[(Slot, u64)], total_epoch_stake: u64) -> Option<Slot> {
    if roots.is_empty() {
        return None;
    }

    // Find latest root
    let mut total = 0;
    let mut prev_root = roots[0].0;
    for (root, stake) in roots.iter() {
        assert!(*root <= prev_root);
        total += stake;
        if total as f64 / total_epoch_stake as f64 > VOTE_THRESHOLD_SIZE {
            return Some(*root);
        }
        prev_root = *root;
    }

    None
}

fn supermajority_root_from_vote_accounts(
    total_epoch_stake: u64,
    vote_accounts: &VoteAccountsHashMap,
    migration_status: &MigrationStatus,
) -> Option<Slot> {
    let mut roots_stakes: Vec<(Slot, u64)> = vote_accounts
        .values()
        .filter_map(|(stake, account)| {
            if *stake == 0 {
                return None;
            }

            Some((account.vote_state_view().root_slot()?, *stake))
        })
        .collect();

    // Sort from greatest to smallest slot
    roots_stakes.sort_unstable_by_key(|a| cmp::Reverse(a.0));

    // Vote state identifies a root by slot only, so it can only be used to infer TowerBFT roots.
    // In particular, reject the migration slot itself before the caller performs any rooting side
    // effects.
    supermajority_root(&roots_stakes, total_epoch_stake)
        .filter(|slot| migration_status.should_report_commitment_or_root(*slot))
}

/// Validates the chained block ID for a child slot against its parent.
pub fn check_chained_block_id(
    blockstore: &Blockstore,
    bank: &Bank,
    migration_status: &MigrationStatus,
) -> ChainedBlockIdCheck {
    let slot = bank.slot();
    if migration_status.should_use_double_merkle_block_id(slot) {
        return ChainedBlockIdCheck::Inactive;
    }

    let parent_slot = bank.parent_slot();

    let Ok(expected_parent_block_id) = blockstore.get_parent_chained_block_id(slot) else {
        return ChainedBlockIdCheck::Unavailable;
    };

    match blockstore
        .get_last_shred_merkle_root(parent_slot)
        .expect("Blockstore operations must succeed")
    {
        Some(parent_block_id) => {
            if expected_parent_block_id != parent_block_id {
                warn!(
                    "Chained merkle root mismatch for slot {slot} (parent {parent_slot}): child \
                     chains to {expected_parent_block_id}, but parent block ID is \
                     {parent_block_id}"
                );
                ChainedBlockIdCheck::Mismatch
            } else {
                ChainedBlockIdCheck::Pass
            }
        }
        None => {
            warn!(
                "{parent_slot} is missing from our blockstore, likely the snapshot slot. Skipping \
                 chained block id verification",
            );
            ChainedBlockIdCheck::Pass
        }
    }
}

fn mark_dead_if_primary_access(blockstore: &Blockstore, slot: Slot) {
    if blockstore.is_primary_access() {
        blockstore
            .set_dead_slot(slot)
            .expect("Failed to mark slot as dead in blockstore");
    } else {
        info!("Failed slot {slot} won't be marked dead due to being read-only blockstore access");
    }
}

fn reset_dead_if_primary_access(blockstore: &Blockstore, slot: Slot) {
    if !blockstore.is_dead(slot) {
        return;
    }
    if blockstore.is_primary_access() {
        blockstore.remove_dead_slot(slot).unwrap();
    } else {
        info!("slot {slot} won't be cleared from dead due to being read-only blockstore access");
    }
}

// Processes and replays the contents of a single slot, returns Error
// if failed to play the slot.
//
// For use during startup replay, enforces any pre and post replay checks
// that occur in ReplayStage.
#[allow(clippy::too_many_arguments)]
pub fn process_single_slot(
    blockstore: &Blockstore,
    bank: &BankWithScheduler,
    shred_version: u16,
    replay_verification_worker_pool: &ReplayVerificationWorkerPool,
    opts: &ProcessOptions,
    progress: &mut ConfirmationProgress,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    timing: &mut ExecuteTimings,
    migration_status: &MigrationStatus,
) -> result::Result<(), BlockstoreProcessorError> {
    let slot = bank.slot();

    if !opts.skip_inter_slot_verification {
        match check_chained_block_id(blockstore, bank, migration_status) {
            ChainedBlockIdCheck::Inactive | ChainedBlockIdCheck::Pass => (),
            ChainedBlockIdCheck::Unavailable => {
                // no shreds to replay
                return Ok(());
            }
            ChainedBlockIdCheck::Mismatch => {
                // Mismatch, mark dead
                mark_dead_if_primary_access(blockstore, slot);
                return Err(BlockstoreProcessorError::ChainedBlockIdFailure(
                    slot,
                    bank.parent_slot(),
                ));
            }
        }
    }

    // Mark corrupt slots as dead so validators don't replay this slot and
    // see AlreadyProcessed errors later in ReplayStage
    confirm_full_slot(
        blockstore,
        bank,
        shred_version,
        replay_verification_worker_pool,
        opts,
        progress,
        entry_notification_sender,
        timing,
        migration_status,
    )
    .map_err(|err| {
        if err.is_alpenglow_migration_transition() {
            info!("slot {slot} replay interrupted to enable Alpenglow");
        } else {
            warn!("slot {slot} failed to verify: {err}");
            mark_dead_if_primary_access(blockstore, slot);
        }
        err
    })?;

    let block_id = BlockId::from(
        blockstore
            .get_block_id(slot, migration_status)
            .expect("Blockstore operations must succeed")
            .expect("Full block must have block id"),
    );
    bank.set_block_id(Some(block_id));
    let verify_result = bank.freeze_and_verify_bank_hash(); // all banks handled by this routine are created from complete slots

    if let Err((expected_hash, computed_hash)) = verify_result {
        warn!(
            "slot {slot} failed to freeze, bank hash mismatch expected {expected_hash} computed \
             {computed_hash}"
        );
        mark_dead_if_primary_access(blockstore, slot);
        return Err(BlockstoreProcessorError::BankHashMismatch(
            slot,
            expected_hash,
            computed_hash,
        ));
    }

    if blockstore.is_primary_access() {
        blockstore.insert_bank_hash(bank.slot(), bank.hash(), false);
    }

    if let Some(transaction_status_sender) = transaction_status_sender {
        transaction_status_sender.send_transaction_status_freeze_message(bank);
    }

    // After the freeze message, in the order live replay sends block metadata.
    if let Some(slot_callback) = &opts.slot_callback {
        slot_callback(bank, progress.num_entries as u64);
    }

    Ok(())
}

// used for tests only
pub fn fill_blockstore_slot_with_ticks(
    blockstore: &Blockstore,
    ticks_per_slot: u64,
    slot: u64,
    parent_slot: u64,
    last_entry_hash: Hash,
) -> Hash {
    // Only slot 0 can be equal to the parent_slot
    assert!(slot.saturating_sub(1) >= parent_slot);
    let num_slots = (slot - parent_slot).max(1);
    let entries = create_ticks(num_slots * ticks_per_slot, 0, last_entry_hash);
    let last_entry_hash = entries.last().unwrap().hash;

    blockstore
        .write_entries(
            slot,
            0,
            0,
            ticks_per_slot,
            Some(parent_slot),
            true,
            &Arc::new(Keypair::new()),
            entries,
            0,
        )
        .unwrap();

    last_entry_hash
}

#[cfg(test)]
pub mod tests {
    use {
        super::*,
        crate::{
            blockstore_options::{AccessType, BlockstoreOptions},
            genesis_utils::{
                GenesisConfigInfo, bootstrap_validator_stake_lamports, create_genesis_config,
                create_genesis_config_with_leader,
            },
            shred::{ProcessShredsStats, Shred, Shredder},
        },
        agave_transaction_view::transaction_view::SanitizedTransactionView,
        agave_votor_messages::{
            certificate::{CertSignature, GenesisCert},
            consensus_message::{Block, BlockId},
        },
        crossbeam_channel::bounded,
        rand::{Rng, rng},
        solana_account::{AccountSharedData, WritableAccount, state_traits::StateMutWincode as _},
        solana_bls_signatures::{BLS_SIGNATURE_AFFINE_SIZE, Signature as BLSSignature},
        solana_entry::{
            block_component::{
                BlockComponent, BlockFooterV1, BlockHeaderV1, VersionedBlockFooter,
                VersionedBlockMarker,
            },
            entry::{create_ticks, next_entry, next_entry_mut},
        },
        solana_epoch_schedule::EpochSchedule,
        solana_hash::Hash,
        solana_instruction::Instruction,
        solana_instruction_error::InstructionError,
        solana_keypair::Keypair,
        solana_leader_schedule::SlotLeader,
        solana_loader_v3_interface::state::UpgradeableLoaderState,
        solana_message::Message,
        solana_native_token::LAMPORTS_PER_SOL,
        solana_program_runtime::{
            declare_process_instruction, solana_sbpf::program::BuiltinFunctionDefinition,
        },
        solana_pubkey::Pubkey,
        solana_runtime::{
            bank::bank_hash_details::SlotDetails,
            genesis_utils::create_genesis_config_with_tower_leader,
            installed_scheduler_pool::{
                InstalledSchedulerPool, MockInstalledScheduler, MockUninstalledScheduler,
                SchedulerAborted, SchedulingContext,
            },
            loader_utils::deploy_transaction,
            program_cache_utils::{
                EntryType as CacheEntryType, ExpectedEntry, assert_cache_contents, current_env,
            },
            transaction_execution::TransactionStatusMessage,
        },
        solana_runtime_transaction::runtime_transaction::RuntimeTransaction,
        solana_sdk_ids::bpf_loader_upgradeable,
        solana_signer::Signer,
        solana_system_interface::error::SystemError,
        solana_system_transaction as system_transaction,
        solana_transaction::{Transaction, sanitized::MessageHash},
        solana_transaction_error::TransactionError,
        solana_unified_scheduler_pool::DefaultSchedulerPool,
        solana_vote::vote_account::VoteAccount,
        solana_vote_program::{
            self,
            vote_state::{VoteStateV4, VoteStateVersions},
        },
        std::{
            assert_matches,
            collections::BTreeSet,
            sync::{Arc, Barrier, Mutex, RwLock},
            thread,
        },
        test_case::test_case,
        trees::tr,
    };

    fn create_tower_genesis_config(mint_lamports: u64) -> GenesisConfigInfo {
        create_genesis_config_with_tower_leader(
            mint_lamports,
            &Pubkey::new_unique(),
            bootstrap_validator_stake_lamports(),
        )
    }

    /// Generate a dummy alpenglow genesis certificate
    fn genesis_certificate(block: Block) -> Arc<GenesisCert> {
        Arc::new(GenesisCert {
            block,
            signature: CertSignature {
                signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
                bitmap: vec![],
            },
        })
    }

    /// Generate a dummy `MigrationStatus` in the `ReadyToEnable` phase
    fn ready_to_enable_migration_status(genesis_block: Block) -> MigrationStatus {
        let migration_status = MigrationStatus::default();
        let migration_slot = migration_status.record_feature_activation(0);
        assert!(genesis_block.slot < migration_slot);
        migration_status.set_genesis_block(genesis_block);
        migration_status.set_genesis_certificate(genesis_certificate(genesis_block));
        assert!(migration_status.is_ready_to_enable());
        migration_status
    }

    #[test]
    fn test_startup_replay_enable_notifies_migration_waiters() {
        let genesis_block = Block {
            slot: 1,
            block_id: BlockId::new_unique(),
        };
        let migration_status = Arc::new(ready_to_enable_migration_status(genesis_block));
        let waiter = {
            let migration_status = Arc::clone(&migration_status);
            thread::spawn(move || {
                migration_status.wait_for_migration_or_exit(&AtomicBool::new(false))
            })
        };

        assert_eq!(
            migration_status.enable_alpenglow_during_startup(),
            genesis_block.slot
        );
        assert_eq!(waiter.join().unwrap(), Some(genesis_block));
        assert!(migration_status.is_alpenglow_enabled());
    }

    fn test_process_blockstore(
        genesis_config: &GenesisConfig,
        blockstore: &Blockstore,
        opts: &ProcessOptions,
    ) -> (Arc<RwLock<BankForks>>, LeaderScheduleCache) {
        let exit = Arc::default();
        let (bank_forks, _) = crate::bank_forks_utils::load_bank_forks_from_genesis(
            genesis_config,
            blockstore,
            Vec::new(),
            opts,
            None,
            None,
            None,
            exit,
        )
        .unwrap();
        bank_forks.write().unwrap().install_scheduler_pool(
            DefaultSchedulerPool::new_for_verification(None, None, None, None),
        );

        let leader_schedule_cache =
            LeaderScheduleCache::new_from_bank(&bank_forks.read().unwrap().root_bank());

        process_blockstore_from_root(
            blockstore,
            &bank_forks,
            compute_shred_version(&genesis_config.hash(), None),
            &leader_schedule_cache,
            opts,
            None,
            None,
            None, // snapshots are disabled
        )
        .unwrap();

        (bank_forks, leader_schedule_cache)
    }

    // Convenience wrapper to optionally process blockstore with ReadOnly access.
    //
    // Setting up the ledger for a test requires Primary access as items will need to be inserted.
    // However, once a ReadOnly access has been opened, it won't automatically see updates made by
    // the Primary access. So, open (and close) the ReadOnly access within this function to ensure
    // that "stale" ReadOnly accesses don't propagate.
    fn test_process_blockstore_with_custom_options(
        genesis_config: &GenesisConfig,
        blockstore: &Blockstore,
        opts: &ProcessOptions,
        access_type: AccessType,
    ) -> (Arc<RwLock<BankForks>>, LeaderScheduleCache) {
        match access_type {
            AccessType::Primary | AccessType::PrimaryForMaintenance => {
                // Attempting to open a second Primary access would fail, so
                // just pass the original session if it is a Primary variant
                test_process_blockstore(genesis_config, blockstore, opts)
            }
            AccessType::ReadOnly => {
                let read_only_blockstore = Blockstore::open_with_options(
                    blockstore.ledger_path(),
                    BlockstoreOptions {
                        access_type,
                        ..BlockstoreOptions::default()
                    },
                )
                .expect("Unable to open access to blockstore");
                test_process_blockstore(genesis_config, &read_only_blockstore, opts)
            }
        }
    }

    fn take_bank_with_scheduler_for_tests(
        pool: &Arc<DefaultSchedulerPool>,
        bank: Arc<Bank>,
    ) -> BankWithScheduler {
        let context = SchedulingContext::new(bank.clone());
        let scheduler = pool.take_scheduler(context).unwrap();
        BankWithScheduler::new(bank, Some(scheduler))
    }

    fn process_entries_with_pool_for_tests(
        pool: &Arc<DefaultSchedulerPool>,
        bank: &Arc<Bank>,
        entries: Vec<Entry>,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let bank = take_bank_with_scheduler_for_tests(pool, bank.clone());
        process_entries_for_tests(&bank, entries)
    }

    fn process_entries_for_tests_with_scheduler(
        bank: &Arc<Bank>,
        entries: Vec<Entry>,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let pool = DefaultSchedulerPool::new_for_verification(None, None, None, None);
        process_entries_with_pool_for_tests(&pool, bank, entries)
    }

    #[test]
    fn test_process_blockstore_with_missing_hashes() {
        do_test_process_blockstore_with_missing_hashes(AccessType::Primary);
    }

    #[test]
    fn test_process_blockstore_with_missing_hashes_read_only_access() {
        do_test_process_blockstore_with_missing_hashes(AccessType::ReadOnly);
    }

    // Intentionally make slot 1 faulty and ensure that processing sees it as dead
    fn do_test_process_blockstore_with_missing_hashes(blockstore_access_type: AccessType) {
        agave_logger::setup();

        let hashes_per_tick = 4;
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_genesis_config(10_000);
        genesis_config.poh_config.hashes_per_tick = Some(hashes_per_tick);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let parent_slot = 0;
        let slot = 1;
        let entries = create_ticks(ticks_per_slot, 1, blockhash);
        assert_matches!(
            blockstore.write_entries(
                slot,
                0,
                0,
                ticks_per_slot,
                Some(parent_slot),
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            ),
            Ok(_)
        );

        let (bank_forks, ..) = test_process_blockstore_with_custom_options(
            &genesis_config,
            &blockstore,
            &ProcessOptions {
                run_verification: true,
                ..ProcessOptions::default()
            },
            blockstore_access_type.clone(),
        );
        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0]);

        let root_bank = bank_forks.read().unwrap().root_bank();
        let replacement_key = Pubkey::new_unique();
        let replacement_bank = Bank::new_from_parent(root_bank, SlotLeader::default(), slot);
        replacement_bank.store_account(
            &replacement_key,
            &AccountSharedData::empty(1, &Pubkey::new_unique()),
        );
        assert_eq!(replacement_bank.get_balance(&replacement_key), 1);
        let replacement_bank = bank_forks.write().unwrap().insert(replacement_bank);
        let (result, _) = replacement_bank.wait_for_completed_scheduler().unwrap();
        result.unwrap();
        assert_eq!(replacement_bank.get_balance(&replacement_key), 1);

        let dead_slots: Vec<Slot> = blockstore.dead_slots_iterator(0).unwrap().collect();
        match blockstore_access_type {
            // In ReadOnly access even though a dead slot
            // will be identified, it won't actually be marked dead.
            AccessType::ReadOnly => {
                assert_eq!(dead_slots.len(), 0);
            }
            AccessType::Primary | AccessType::PrimaryForMaintenance => {
                assert_eq!(&dead_slots, &[1]);
            }
        }
    }

    #[test]
    fn test_process_blockstore_with_invalid_slot_tick_count() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        // Create a new ledger with slot 0 full of ticks
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Write slot 1 with one tick missing
        let parent_slot = 0;
        let slot = 1;
        let entries = create_ticks(ticks_per_slot - 1, 0, blockhash);
        assert_matches!(
            blockstore.write_entries(
                slot,
                0,
                0,
                ticks_per_slot,
                Some(parent_slot),
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            ),
            Ok(_)
        );

        // Should return slot 0, the last slot on the fork that is valid
        let (bank_forks, ..) = test_process_blockstore(
            &genesis_config,
            &blockstore,
            &ProcessOptions {
                run_verification: true,
                ..ProcessOptions::default()
            },
        );
        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0]);

        // Write slot 2 fully
        let _last_slot2_entry_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 0, blockhash);

        let (bank_forks, ..) = test_process_blockstore(
            &genesis_config,
            &blockstore,
            &ProcessOptions {
                run_verification: true,
                ..ProcessOptions::default()
            },
        );

        // One valid fork, one bad fork.  process_blockstore() should only return the valid fork
        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0, 2]);
        assert_eq!(bank_forks.read().unwrap().working_bank().slot(), 2);
        assert_eq!(bank_forks.read().unwrap().root(), 0);
    }

    #[test]
    fn test_process_blockstore_with_slot_with_trailing_entry() {
        agave_logger::setup();

        let GenesisConfigInfo {
            mint_keypair,
            genesis_config,
            ..
        } = create_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let mut entries = create_ticks(ticks_per_slot, 0, blockhash);
        let trailing_entry = {
            let keypair = Keypair::new();
            let tx = system_transaction::transfer(&mint_keypair, &keypair.pubkey(), 1, blockhash);
            next_entry(&blockhash, 1, vec![tx])
        };
        entries.push(trailing_entry);

        // Tricks blockstore into writing the trailing entry by lying that there is one more tick
        // per slot.
        let parent_slot = 0;
        let slot = 1;
        assert_matches!(
            blockstore.write_entries(
                slot,
                0,
                0,
                ticks_per_slot + 1,
                Some(parent_slot),
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            ),
            Ok(_)
        );

        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0]);
    }

    #[test]
    fn test_process_blockstore_with_incomplete_slot() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        /*
          Build a blockstore in the ledger with the following fork structure:

               slot 0 (all ticks)
                 |
               slot 1 (all ticks but one)
                 |
               slot 2 (all ticks)

           where slot 1 is incomplete (missing 1 tick at the end)
        */

        // Create a new ledger with slot 0 full of ticks
        let (ledger_path, mut blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");

        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Write slot 1
        // slot 1, points at slot 0.  Missing one tick
        {
            let parent_slot = 0;
            let slot = 1;
            let mut entries = create_ticks(ticks_per_slot, 0, blockhash);
            blockhash = entries.last().unwrap().hash;

            // throw away last one
            entries.pop();

            assert_matches!(
                blockstore.write_entries(
                    slot,
                    0,
                    0,
                    ticks_per_slot,
                    Some(parent_slot),
                    false,
                    &Arc::new(Keypair::new()),
                    entries,
                    0,
                ),
                Ok(_)
            );
        }

        // slot 2, points at slot 1
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 1, blockhash);

        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);

        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0]); // slot 1 isn't "full", we stop at slot zero

        /* Add a complete slot such that the store looks like:

                                 slot 0 (all ticks)
                               /                  \
               slot 1 (all ticks but one)        slot 3 (all ticks)
                      |
               slot 2 (all ticks)
        */
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 0, blockhash);
        // Slot 0 should not show up in the ending bank_forks_info
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);

        // slot 1 isn't "full", we stop at slot zero
        assert_eq!(frozen_bank_slots(&bank_forks.read().unwrap()), vec![0, 3]);
    }

    #[test]
    fn test_process_blockstore_with_two_forks_and_squash() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        // Create a new ledger with slot 0 full of ticks
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");
        let mut last_entry_hash = blockhash;

        /*
            Build a blockstore in the ledger with the following fork structure:

                 slot 0
                   |
                 slot 1
                 /   \
            slot 2   |
               /     |
            slot 3   |
                     |
                   slot 4 <-- set_root(true)

        */
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Fork 1, ending at slot 3
        let last_slot1_entry_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, last_entry_hash);
        last_entry_hash = fill_blockstore_slot_with_ticks(
            &blockstore,
            ticks_per_slot,
            2,
            1,
            last_slot1_entry_hash,
        );
        let last_fork1_entry_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 2, last_entry_hash);

        // Fork 2, ending at slot 4
        let last_fork2_entry_hash = fill_blockstore_slot_with_ticks(
            &blockstore,
            ticks_per_slot,
            4,
            1,
            last_slot1_entry_hash,
        );

        info!("last_fork1_entry.hash: {last_fork1_entry_hash:?}");
        info!("last_fork2_entry.hash: {last_fork2_entry_hash:?}");

        blockstore.set_roots([0, 1, 4].iter()).unwrap();

        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        // One fork, other one is ignored b/c not a descendant of the root
        assert_eq!(frozen_bank_slots(&bank_forks), vec![4]);

        assert!(
            &bank_forks[4]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .next()
                .is_none()
        );

        // Ensure bank_forks holds the right banks
        verify_fork_infos(&bank_forks);

        assert_eq!(bank_forks.root(), 4);
    }

    #[test]
    fn test_process_blockstore_with_two_forks() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        // Create a new ledger with slot 0 full of ticks
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");
        let mut last_entry_hash = blockhash;

        /*
            Build a blockstore in the ledger with the following fork structure:

                 slot 0
                   |
                 slot 1  <-- set_root(true)
                 /   \
            slot 2   |
               /     |
            slot 3   |
                     |
                   slot 4

        */
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Fork 1, ending at slot 3
        let last_slot1_entry_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, last_entry_hash);
        last_entry_hash = fill_blockstore_slot_with_ticks(
            &blockstore,
            ticks_per_slot,
            2,
            1,
            last_slot1_entry_hash,
        );
        let last_fork1_entry_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 2, last_entry_hash);

        // Fork 2, ending at slot 4
        let last_fork2_entry_hash = fill_blockstore_slot_with_ticks(
            &blockstore,
            ticks_per_slot,
            4,
            1,
            last_slot1_entry_hash,
        );

        info!("last_fork1_entry.hash: {last_fork1_entry_hash:?}");
        info!("last_fork2_entry.hash: {last_fork2_entry_hash:?}");

        blockstore.set_roots([0, 1].iter()).unwrap();

        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(frozen_bank_slots(&bank_forks), vec![1, 2, 3, 4]);
        assert_eq!(bank_forks.working_bank().slot(), 4);
        assert_eq!(bank_forks.root(), 1);

        assert_eq!(
            &bank_forks[3]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[2, 1]
        );
        assert_eq!(
            &bank_forks[4]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[1]
        );

        assert_eq!(bank_forks.root(), 1);

        // Ensure bank_forks holds the right banks
        verify_fork_infos(&bank_forks);
    }

    #[test]
    fn test_process_blockstore_with_dead_slot() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");

        /*
                   slot 0
                     |
                   slot 1
                  /     \
                 /       \
           slot 2 (dead)  \
                           \
                        slot 3
        */
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot1_blockhash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, blockhash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 1, slot1_blockhash);
        blockstore.set_dead_slot(2).unwrap();
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 1, slot1_blockhash);

        let (bank_forks, ..) =
            test_process_blockstore(&genesis_config, &blockstore, &ProcessOptions::default());
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(frozen_bank_slots(&bank_forks), vec![0, 1, 3]);
        assert_eq!(bank_forks.working_bank().slot(), 3);
        assert_eq!(
            &bank_forks[3]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[1, 0]
        );
        verify_fork_infos(&bank_forks);
    }

    #[test]
    fn test_process_blockstore_with_dead_child() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");

        /*
                   slot 0
                     |
                   slot 1
                  /     \
                 /       \
              slot 2      \
               /           \
           slot 4 (dead)   slot 3
        */
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot1_blockhash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, blockhash);
        let slot2_blockhash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 1, slot1_blockhash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 4, 2, slot2_blockhash);
        blockstore.set_dead_slot(4).unwrap();
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 1, slot1_blockhash);

        let (bank_forks, ..) =
            test_process_blockstore(&genesis_config, &blockstore, &ProcessOptions::default());
        let bank_forks = bank_forks.read().unwrap();

        // Should see the parent of the dead child
        assert_eq!(frozen_bank_slots(&bank_forks), vec![0, 1, 2, 3]);
        assert_eq!(bank_forks.working_bank().slot(), 3);

        assert_eq!(
            &bank_forks[3]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[1, 0]
        );
        assert_eq!(
            &bank_forks[2]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[1, 0]
        );
        assert_eq!(bank_forks.working_bank().slot(), 3);
        verify_fork_infos(&bank_forks);
    }

    #[test]
    fn test_root_with_all_dead_children() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");

        /*
                   slot 0
                 /        \
                /          \
           slot 1 (dead)  slot 2 (dead)
        */
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, blockhash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 0, blockhash);
        blockstore.set_dead_slot(1).unwrap();
        blockstore.set_dead_slot(2).unwrap();
        let (bank_forks, ..) =
            test_process_blockstore(&genesis_config, &blockstore, &ProcessOptions::default());
        let bank_forks = bank_forks.read().unwrap();

        // Should see only the parent of the dead children
        assert_eq!(frozen_bank_slots(&bank_forks), vec![0]);
        verify_fork_infos(&bank_forks);
    }

    #[test]
    fn test_process_blockstore_epoch_boundary_root() {
        agave_logger::setup();

        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;

        // Create a new ledger with slot 0 full of ticks
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let mut last_entry_hash = blockhash;

        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Let `last_slot` be the number of slots in the first two epochs
        let epoch_schedule = get_epoch_schedule(&genesis_config);
        let last_slot = epoch_schedule.get_last_slot_in_epoch(1);

        // Create a single chain of slots with all indexes in the range [0, v + 1]
        for i in 1..=last_slot + 1 {
            last_entry_hash = fill_blockstore_slot_with_ticks(
                &blockstore,
                ticks_per_slot,
                i,
                i - 1,
                last_entry_hash,
            );
        }

        // Set a root on the last slot of the last confirmed epoch
        let rooted_slots: Vec<Slot> = (0..=last_slot).collect();
        blockstore.set_roots(rooted_slots.iter()).unwrap();

        // Set a root on the next slot of the confirmed epoch
        blockstore
            .set_roots(std::iter::once(&(last_slot + 1)))
            .unwrap();

        // Check that we can properly restart the ledger / leader scheduler doesn't fail
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        // There is one fork, head is last_slot + 1
        assert_eq!(frozen_bank_slots(&bank_forks), vec![last_slot + 1]);

        // The latest root should have purged all its parents
        assert!(
            &bank_forks[last_slot + 1]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .next()
                .is_none()
        );
    }

    #[test]
    fn test_process_empty_entry_is_registered() {
        agave_logger::setup();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(2);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let keypair = Keypair::new();
        let slot_entries = create_ticks(genesis_config.ticks_per_slot, 1, genesis_config.hash());
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair.pubkey(),
            1,
            slot_entries.last().unwrap().hash,
        );

        // First, ensure the TX is rejected because of the unregistered last ID
        assert_eq!(
            bank.process_transaction(&tx),
            Err(TransactionError::BlockhashNotFound)
        );

        // Now ensure the TX is accepted despite pointing to the ID of an empty entry.
        process_entries_for_tests_with_scheduler(&bank, slot_entries).unwrap();
        assert_eq!(bank.process_transaction(&tx), Ok(()));
    }

    #[test]
    fn test_process_ledger_simple() {
        agave_logger::setup();
        let leader_pubkey = solana_pubkey::new_rand();
        let mint = 100_000;
        let hashes_per_tick_genesis = 12;
        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_tower_leader(mint, &leader_pubkey, 50);
        genesis_config.poh_config.hashes_per_tick = Some(hashes_per_tick_genesis);
        let (ledger_path, mut last_entry_hash) =
            create_new_tmp_ledger_auto_delete!(&genesis_config);
        debug!("ledger_path: {ledger_path:?}");

        let deducted_from_mint = 3;
        let invalid_transfer_amount = mint + 1;
        let mut entries = vec![];
        let blockhash = genesis_config.hash();
        for _ in 0..deducted_from_mint {
            // Transfer one token from the mint to a random account
            let keypair = Keypair::new();
            let tx = system_transaction::transfer(&mint_keypair, &keypair.pubkey(), 1, blockhash);
            let entry = next_entry_mut(&mut last_entry_hash, 1, vec![tx]);
            entries.push(entry);

            // Add a second Transaction that will produce a
            // InstructionError<0, ResultWithNegativeLamports> error when processed
            let keypair2 = Keypair::new();
            let tx = system_transaction::transfer(
                &mint_keypair,
                &keypair2.pubkey(),
                invalid_transfer_amount,
                blockhash,
            );
            let entry = next_entry_mut(&mut last_entry_hash, 1, vec![tx]);
            entries.push(entry);
        }

        let hashes_per_tick = genesis_config.poh_config.hashes_per_tick.unwrap_or(0);
        let remaining_hashes = hashes_per_tick - entries.len() as u64;
        let tick_entry = next_entry_mut(&mut last_entry_hash, remaining_hashes, vec![]);
        entries.push(tick_entry);

        // Fill up the rest of slot 1 with ticks
        entries.extend(create_ticks(
            genesis_config.ticks_per_slot - 1,
            hashes_per_tick,
            last_entry_hash,
        ));
        let last_blockhash = entries.last().unwrap().hash;

        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        blockstore
            .write_entries(
                1,
                0,
                0,
                genesis_config.ticks_per_slot,
                None,
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            )
            .unwrap();
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(frozen_bank_slots(&bank_forks), vec![0, 1]);
        assert_eq!(bank_forks.root(), 0);
        assert_eq!(bank_forks.working_bank().slot(), 1);

        let bank = bank_forks[1].clone();
        let tx_fee = bank.fee_structure().lamports_per_signature;
        assert_eq!(
            bank.get_balance(&mint_keypair.pubkey()),
            mint - deducted_from_mint - 2 * deducted_from_mint * tx_fee
        );
        assert_eq!(bank.tick_height(), 2 * genesis_config.ticks_per_slot);
        assert_eq!(bank.last_blockhash(), last_blockhash);
    }

    #[test]
    fn test_process_ledger_with_one_tick_per_slot() {
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_genesis_config(123);
        genesis_config.ticks_per_slot = 1;
        let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);

        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(frozen_bank_slots(&bank_forks), vec![0]);
        let bank = bank_forks[0].clone();
        assert_eq!(bank.tick_height(), 1);
    }

    #[test]
    fn test_process_entries_tick() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(1000);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));

        // ensure bank can process a tick
        assert_eq!(bank.tick_height(), 0);
        let tick = next_entry(&genesis_config.hash(), 1, vec![]);
        process_entries_for_tests_with_scheduler(&bank, vec![tick]).unwrap();
        assert_eq!(bank.tick_height(), 1);
    }

    #[test]
    fn test_process_entries_2_entries_collision() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();

        let blockhash = bank.last_blockhash();

        // ensure bank can process 2 entries that have a common account and no tick is registered
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair1.pubkey(),
            2,
            bank.last_blockhash(),
        );
        let entry_1 = next_entry(&blockhash, 1, vec![tx]);
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair2.pubkey(),
            2,
            bank.last_blockhash(),
        );
        let entry_2 = next_entry(&entry_1.hash, 1, vec![tx]);
        process_entries_for_tests_with_scheduler(&bank, vec![entry_1, entry_2]).unwrap();
        assert_eq!(bank.get_balance(&keypair1.pubkey()), 2);
        assert_eq!(bank.get_balance(&keypair2.pubkey()), 2);
        assert_eq!(bank.last_blockhash(), blockhash);
    }

    #[test]
    fn test_process_entries_2_txes_collision() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();

        // fund: put 4 in each of 1 and 2
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair1.pubkey()), Ok(_));
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair2.pubkey()), Ok(_));

        // construct an Entry whose 2nd transaction would cause a lock conflict with previous entry
        let entry_1_to_mint = next_entry(
            &bank.last_blockhash(),
            1,
            vec![system_transaction::transfer(
                &keypair1,
                &mint_keypair.pubkey(),
                1,
                bank.last_blockhash(),
            )],
        );

        let entry_2_to_3_mint_to_1 = next_entry(
            &entry_1_to_mint.hash,
            1,
            vec![
                system_transaction::transfer(
                    &keypair2,
                    &keypair3.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // should be fine
                system_transaction::transfer(
                    &keypair1,
                    &mint_keypair.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // will collide
            ],
        );

        process_entries_for_tests_with_scheduler(
            &bank,
            vec![entry_1_to_mint, entry_2_to_3_mint_to_1],
        )
        .unwrap();

        assert_eq!(bank.get_balance(&keypair1.pubkey()), 1);
        assert_eq!(bank.get_balance(&keypair2.pubkey()), 2);
        assert_eq!(bank.get_balance(&keypair3.pubkey()), 2);
    }

    #[test]
    fn test_process_entries_2_txes_collision_and_error() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();

        // fund: put 4 in each of 1 and 2
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair1.pubkey()), Ok(_));
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair2.pubkey()), Ok(_));
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair4.pubkey()), Ok(_));

        let good_tx = system_transaction::transfer(
            &keypair1,
            &mint_keypair.pubkey(),
            1,
            bank.last_blockhash(),
        );

        // construct an Entry whose 2nd transaction would cause a lock conflict with previous entry
        let entry_1_to_mint = next_entry(
            &bank.last_blockhash(),
            1,
            vec![
                good_tx,
                system_transaction::transfer(
                    &keypair4,
                    &keypair4.pubkey(),
                    1,
                    Hash::default(), // Should cause a transaction failure with BlockhashNotFound
                ),
            ],
        );

        let entry_2_to_3_mint_to_1 = next_entry(
            &entry_1_to_mint.hash,
            1,
            vec![
                system_transaction::transfer(
                    &keypair2,
                    &keypair3.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // should be fine
                system_transaction::transfer(
                    &keypair1,
                    &mint_keypair.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // will collide
            ],
        );

        assert_matches!(
            process_entries_for_tests_with_scheduler(
                &bank,
                vec![entry_1_to_mint.clone(), entry_2_to_3_mint_to_1.clone()],
            ),
            Err(BlockstoreProcessorError::InvalidTransaction(
                TransactionError::BlockhashNotFound
            ))
        );

        // The scheduler commits each transaction individually and aborts asynchronously,
        // so the other transactions may or may not have been committed by now; only the failing
        // transaction is guaranteed not to have landed. In production such a block is marked
        // dead and its bank discarded, so any partial commit is never visible.
        assert_eq!(bank.get_balance(&keypair4.pubkey()), 4);

        // Check all accounts are unlocked
        let txs1 = entry_1_to_mint.transactions;
        let txs2 = entry_2_to_3_mint_to_1.transactions;
        let batch1 = bank.prepare_entry_batch(txs1).unwrap();
        for result in batch1.lock_results() {
            assert!(result.is_ok());
        }
        // txs1 and txs2 have accounts that conflict, so we must drop txs1 first
        drop(batch1);
        let batch2 = bank.prepare_entry_batch(txs2).unwrap();
        for result in batch2.lock_results() {
            assert!(result.is_ok());
        }
        drop(batch2);

        // ensure the bank still processes new entries after the aborted scheduler; keypair4's
        // only prior transaction was the one guaranteed to have failed, so this outcome is
        // deterministic
        let pubkey5 = Pubkey::new_unique();
        let entry_3 = next_entry(
            &entry_2_to_3_mint_to_1.hash,
            1,
            vec![system_transaction::transfer(
                &keypair4,
                &pubkey5,
                1,
                bank.last_blockhash(),
            )],
        );
        assert_matches!(
            process_entries_for_tests_with_scheduler(&bank, vec![entry_3]),
            Ok(())
        );
        assert_eq!(bank.get_balance(&keypair4.pubkey()), 3);
        assert_eq!(bank.get_balance(&pubkey5), 1);
    }

    #[test]
    fn test_transaction_result_does_not_affect_bankhash() {
        agave_logger::setup();
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);

        fn get_instruction_errors() -> Vec<InstructionError> {
            vec![
                InstructionError::GenericError,
                InstructionError::InvalidArgument,
                InstructionError::InvalidInstructionData,
                InstructionError::InvalidAccountData,
                InstructionError::AccountDataTooSmall,
                InstructionError::InsufficientFunds,
                InstructionError::IncorrectProgramId,
                InstructionError::MissingRequiredSignature,
                InstructionError::AccountAlreadyInitialized,
                InstructionError::UninitializedAccount,
                InstructionError::UnbalancedInstruction,
                InstructionError::ModifiedProgramId,
                InstructionError::ExternalAccountLamportSpend,
                InstructionError::ExternalAccountDataModified,
                InstructionError::ReadonlyLamportChange,
                InstructionError::ReadonlyDataModified,
                InstructionError::DuplicateAccountIndex,
                InstructionError::ExecutableModified,
                InstructionError::RentEpochModified,
                #[allow(deprecated)]
                InstructionError::NotEnoughAccountKeys,
                InstructionError::AccountDataSizeChanged,
                InstructionError::AccountNotExecutable,
                InstructionError::AccountBorrowFailed,
                InstructionError::AccountBorrowOutstanding,
                InstructionError::DuplicateAccountOutOfSync,
                InstructionError::Custom(0),
                InstructionError::InvalidError,
                InstructionError::ExecutableDataModified,
                InstructionError::ExecutableLamportChange,
                InstructionError::ExecutableAccountNotRentExempt,
                InstructionError::UnsupportedProgramId,
                InstructionError::CallDepth,
                InstructionError::MissingAccount,
                InstructionError::ReentrancyNotAllowed,
                InstructionError::MaxSeedLengthExceeded,
                InstructionError::InvalidSeeds,
                InstructionError::InvalidRealloc,
                InstructionError::ComputationalBudgetExceeded,
                InstructionError::PrivilegeEscalation,
                InstructionError::ProgramEnvironmentSetupFailure,
                InstructionError::ProgramFailedToComplete,
                InstructionError::ProgramFailedToCompile,
                InstructionError::Immutable,
                InstructionError::IncorrectAuthority,
                InstructionError::BorshIoError,
                InstructionError::AccountNotRentExempt,
                InstructionError::InvalidAccountOwner,
                InstructionError::ArithmeticOverflow,
                InstructionError::UnsupportedSysvar,
                InstructionError::IllegalOwner,
                InstructionError::MaxAccountsDataAllocationsExceeded,
                InstructionError::MaxAccountsExceeded,
                InstructionError::MaxInstructionTraceLengthExceeded,
                InstructionError::BuiltinProgramsMustConsumeComputeUnits,
            ]
        }

        declare_process_instruction!(MockBuiltinOk, 1, |_invoke_context| {
            // Always succeeds
            Ok(())
        });

        let mock_program_id = Pubkey::new_unique();

        let (bank, _bank_forks) = Bank::new_with_mockup_builtin_for_tests(
            &genesis_config,
            mock_program_id,
            MockBuiltinOk::register,
        );

        let tx = Transaction::new_signed_with_payer(
            &[Instruction::new_with_wincode(
                mock_program_id,
                &10,
                Vec::new(),
            )],
            Some(&mint_keypair.pubkey()),
            &[&mint_keypair],
            bank.last_blockhash(),
        );

        let entry = next_entry(&bank.last_blockhash(), 1, vec![tx]);
        let result = process_entries_for_tests_with_scheduler(&bank, vec![entry]);
        bank.freeze();
        let ok_bank_details = SlotDetails::new_from_bank(&bank, true).unwrap();
        assert!(result.is_ok());

        declare_process_instruction!(MockBuiltinErr, 1, |invoke_context| {
            let instruction_errors = get_instruction_errors();

            let instruction_context = invoke_context
                .transaction_context
                .get_current_instruction_context()
                .expect("Failed to get instruction context");
            let err = instruction_context
                .get_instruction_data()
                .first()
                .expect("Failed to get instruction data");
            Err(instruction_errors
                .get(*err as usize)
                .expect("Invalid error index")
                .clone())
        });

        // Store details to compare against subsequent iterations
        let mut err_bank_details = None;

        (0..get_instruction_errors().len()).for_each(|err| {
            let (bank, _bank_forks) = Bank::new_with_mockup_builtin_for_tests(
                &genesis_config,
                mock_program_id,
                MockBuiltinErr::register,
            );

            let tx = Transaction::new_signed_with_payer(
                &[Instruction::new_with_wincode(
                    mock_program_id,
                    &(err as u8),
                    Vec::new(),
                )],
                Some(&mint_keypair.pubkey()),
                &[&mint_keypair],
                bank.last_blockhash(),
            );

            let entry = next_entry(&bank.last_blockhash(), 1, vec![tx]);
            let bank = Arc::new(bank);
            let result = process_entries_for_tests_with_scheduler(&bank, vec![entry]);
            assert!(result.is_ok()); // No failing transaction error - only instruction errors
            bank.freeze();
            let bank_details = SlotDetails::new_from_bank(&bank, true).unwrap();

            // Transaction success/failure should not affect block hash ...
            assert_eq!(
                ok_bank_details
                    .bank_hash_components
                    .as_ref()
                    .unwrap()
                    .last_blockhash,
                bank_details
                    .bank_hash_components
                    .as_ref()
                    .unwrap()
                    .last_blockhash
            );
            assert_eq!(ok_bank_details, bank_details);
            // Different types of transaction failure should not affect bank hash
            if let Some(prev_bank_details) = &err_bank_details {
                assert_eq!(
                    *prev_bank_details,
                    bank_details,
                    "bank hash mismatched for tx error: {:?}",
                    get_instruction_errors()[err]
                );
            } else {
                err_bank_details = Some(bank_details);
            }
        });
    }

    #[test]
    fn test_process_entries_2nd_entry_collision_with_self_and_error() {
        agave_logger::setup();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let bank = Bank::new_for_tests(&genesis_config);
        let (bank, _bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();

        // fund: put some money in each of 1 and 2
        assert_matches!(bank.transfer(5, &mint_keypair, &keypair1.pubkey()), Ok(_));
        assert_matches!(bank.transfer(4, &mint_keypair, &keypair2.pubkey()), Ok(_));

        // 3 entries: first has a transfer, 2nd has a conflict with 1st, 3rd has a conflict with itself
        let entry_1_to_mint = next_entry(
            &bank.last_blockhash(),
            1,
            vec![system_transaction::transfer(
                &keypair1,
                &mint_keypair.pubkey(),
                1,
                bank.last_blockhash(),
            )],
        );
        // should now be:
        // keypair1=4
        // keypair2=4
        // keypair3=0

        let entry_2_to_3_and_1_to_mint = next_entry(
            &entry_1_to_mint.hash,
            1,
            vec![
                system_transaction::transfer(
                    &keypair2,
                    &keypair3.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // should be fine
                system_transaction::transfer(
                    &keypair1,
                    &mint_keypair.pubkey(),
                    2,
                    bank.last_blockhash(),
                ), // will collide with preceding entry
            ],
        );
        // should now be:
        // keypair1=2
        // keypair2=2
        // keypair3=2

        let entry_conflict_itself = next_entry(
            &entry_2_to_3_and_1_to_mint.hash,
            1,
            vec![
                system_transaction::transfer(
                    &keypair1,
                    &keypair3.pubkey(),
                    1,
                    bank.last_blockhash(),
                ),
                system_transaction::transfer(
                    &keypair1,
                    &keypair2.pubkey(),
                    1,
                    bank.last_blockhash(),
                ), // will collide with preceding transaction
            ],
        );
        // if successful, becomes:
        // keypair1=0
        // keypair2=3
        // keypair3=3

        // transactions within an entry may read/write and write/write the same accounts, so the
        // colliding entry is valid and the scheduler orders the conflicts itself
        let result = process_entries_for_tests_with_scheduler(
            &bank,
            vec![
                entry_1_to_mint,
                entry_2_to_3_and_1_to_mint,
                entry_conflict_itself,
            ],
        );

        let balances = [
            bank.get_balance(&keypair1.pubkey()),
            bank.get_balance(&keypair2.pubkey()),
            bank.get_balance(&keypair3.pubkey()),
        ];

        assert!(result.is_ok());
        assert_eq!(balances, [0, 3, 3]);
    }

    #[test]
    fn test_process_entry_duplicate_transaction() {
        agave_logger::setup();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let bank = Bank::new_for_tests(&genesis_config);
        let (bank, _bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();

        // fund: put some money in each of 1 and 2
        assert_matches!(bank.transfer(5, &mint_keypair, &keypair1.pubkey()), Ok(_));
        assert_matches!(bank.transfer(5, &mint_keypair, &keypair2.pubkey()), Ok(_));

        // The scheduler executes identical transactions sequentially. The first transfer commits,
        // then the status cache rejects the second as already processed.

        let entry_1_to_2_twice = next_entry(
            &bank.last_blockhash(),
            1,
            vec![
                system_transaction::transfer(
                    &keypair1,
                    &keypair2.pubkey(),
                    1,
                    bank.last_blockhash(),
                ),
                system_transaction::transfer(
                    &keypair1,
                    &keypair2.pubkey(),
                    1,
                    bank.last_blockhash(),
                ),
            ],
        );

        let result = process_entries_for_tests_with_scheduler(&bank, vec![entry_1_to_2_twice]);

        assert_matches!(
            result,
            Err(BlockstoreProcessorError::InvalidTransaction(
                TransactionError::AlreadyProcessed
            ))
        );
    }

    #[test]
    fn test_process_entries_2_entries_par() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();

        //load accounts
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair1.pubkey(),
            1,
            bank.last_blockhash(),
        );
        assert_eq!(bank.process_transaction(&tx), Ok(()));
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair2.pubkey(),
            1,
            bank.last_blockhash(),
        );
        assert_eq!(bank.process_transaction(&tx), Ok(()));

        // ensure bank can process 2 entries that do not have a common account and no tick is registered
        let blockhash = bank.last_blockhash();
        let tx =
            system_transaction::transfer(&keypair1, &keypair3.pubkey(), 1, bank.last_blockhash());
        let entry_1 = next_entry(&blockhash, 1, vec![tx]);
        let tx =
            system_transaction::transfer(&keypair2, &keypair4.pubkey(), 1, bank.last_blockhash());
        let entry_2 = next_entry(&entry_1.hash, 1, vec![tx]);
        process_entries_for_tests_with_scheduler(&bank, vec![entry_1, entry_2]).unwrap();
        assert_eq!(bank.get_balance(&keypair3.pubkey()), 1);
        assert_eq!(bank.get_balance(&keypair4.pubkey()), 1);
        assert_eq!(bank.last_blockhash(), blockhash);
    }

    #[test]
    fn test_process_entry_tx_random_execution_with_error() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1_000_000_000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        const NUM_TRANSFERS_PER_ENTRY: usize = 8;
        const NUM_TRANSFERS: usize = NUM_TRANSFERS_PER_ENTRY * 32;
        // large enough to scramble locks and results

        let keypairs: Vec<_> = (0..NUM_TRANSFERS * 2).map(|_| Keypair::new()).collect();

        // give everybody one lamport
        for keypair in &keypairs {
            bank.transfer(1, &mint_keypair, &keypair.pubkey())
                .expect("funding failed");
        }
        let mut hash = bank.last_blockhash();

        let present_account_key = Keypair::new();
        let present_account = AccountSharedData::new_with_data(1, vec![0; 10], &Pubkey::default());
        bank.store_account(&present_account_key.pubkey(), &present_account);

        let entries: Vec<_> = (0..NUM_TRANSFERS)
            .step_by(NUM_TRANSFERS_PER_ENTRY)
            .map(|i| {
                let mut transactions = (0..NUM_TRANSFERS_PER_ENTRY)
                    .map(|j| {
                        system_transaction::transfer(
                            &keypairs[i + j],
                            &keypairs[i + j + NUM_TRANSFERS].pubkey(),
                            1,
                            bank.last_blockhash(),
                        )
                    })
                    .collect::<Vec<_>>();

                transactions.push(system_transaction::create_account(
                    &mint_keypair,
                    &present_account_key, // puts a TX error in results
                    bank.last_blockhash(),
                    1,
                    0,
                    &solana_pubkey::new_rand(),
                ));

                next_entry_mut(&mut hash, 0, transactions)
            })
            .collect();
        process_entries_for_tests_with_scheduler(&bank, entries).unwrap();
    }

    #[test]
    fn test_process_entry_tx_random_execution_no_error() {
        // entropy multiplier should be big enough to provide sufficient entropy
        // but small enough to not take too much time while executing the test.
        let entropy_multiplier: usize = 25;
        let initial_lamports = 100;

        // number of accounts need to be in multiple of 4 for correct
        // execution of the test.
        let num_accounts = entropy_multiplier * 4;
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config((num_accounts + 1) as u64 * initial_lamports);

        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let mut keypairs: Vec<Keypair> = vec![];

        for _ in 0..num_accounts {
            let keypair = Keypair::new();
            let create_account_tx = system_transaction::transfer(
                &mint_keypair,
                &keypair.pubkey(),
                0,
                bank.last_blockhash(),
            );
            assert_eq!(bank.process_transaction(&create_account_tx), Ok(()));
            assert_matches!(
                bank.transfer(initial_lamports, &mint_keypair, &keypair.pubkey()),
                Ok(_)
            );
            keypairs.push(keypair);
        }

        let mut tx_vector: Vec<Transaction> = vec![];

        for i in (0..num_accounts).step_by(4) {
            tx_vector.append(&mut vec![
                system_transaction::transfer(
                    &keypairs[i + 1],
                    &keypairs[i].pubkey(),
                    initial_lamports,
                    bank.last_blockhash(),
                ),
                system_transaction::transfer(
                    &keypairs[i + 3],
                    &keypairs[i + 2].pubkey(),
                    initial_lamports,
                    bank.last_blockhash(),
                ),
            ]);
        }

        // Transfer lamports to each other
        let entry = next_entry(&bank.last_blockhash(), 1, tx_vector);
        process_entries_for_tests_with_scheduler(&bank, vec![entry]).unwrap();
        bank.squash();

        // Even number keypair should have balance of 2 * initial_lamports and
        // odd number keypair should have balance of 0, which proves
        // that even in case of random order of execution, overall state remains
        // consistent.
        for (i, keypair) in keypairs.iter().enumerate() {
            if i % 2 == 0 {
                assert_eq!(bank.get_balance(&keypair.pubkey()), 2 * initial_lamports);
            } else {
                assert_eq!(bank.get_balance(&keypair.pubkey()), 0);
            }
        }
    }

    #[test_case(false; "strict_fee_payer")]
    #[test_case(true; "relaxed_fee_payer")]
    fn test_process_entries_2_entries_tick(relax_fee_payer_constraint: bool) {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1000);
        let mut bank = Bank::new_for_tests(&genesis_config);
        if !relax_fee_payer_constraint {
            bank.deactivate_feature(&agave_feature_set::relax_fee_payer_constraint::id());
        }
        let (bank, _bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();

        //load accounts
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair1.pubkey(),
            1,
            bank.last_blockhash(),
        );
        assert_eq!(bank.process_transaction(&tx), Ok(()));
        let tx = system_transaction::transfer(
            &mint_keypair,
            &keypair2.pubkey(),
            1,
            bank.last_blockhash(),
        );
        assert_eq!(bank.process_transaction(&tx), Ok(()));

        let blockhash = bank.last_blockhash();
        while blockhash == bank.last_blockhash() {
            bank.register_default_tick_for_test();
        }

        // ensure bank can process 2 entries that do not have a common account and tick is registered
        let tx = system_transaction::transfer(&keypair2, &keypair3.pubkey(), 1, blockhash);
        let entry_1 = next_entry(&blockhash, 1, vec![tx]);
        let tick = next_entry(&entry_1.hash, 1, vec![]);
        let tx =
            system_transaction::transfer(&keypair1, &keypair4.pubkey(), 1, bank.last_blockhash());
        let entry_2 = next_entry(&tick.hash, 1, vec![tx]);
        process_entries_for_tests_with_scheduler(&bank, vec![entry_1, tick, entry_2.clone()])
            .unwrap();
        assert_eq!(bank.get_balance(&keypair3.pubkey()), 1);
        assert_eq!(bank.get_balance(&keypair4.pubkey()), 1);

        // an error is returned for an empty fee-payer unless `relax_fee_payer_constraint` is enabled
        let tx =
            system_transaction::transfer(&keypair2, &keypair3.pubkey(), 1, bank.last_blockhash());
        let entry_3 = next_entry(&entry_2.hash, 1, vec![tx]);
        let res = process_entries_for_tests_with_scheduler(&bank, vec![entry_3]);
        if relax_fee_payer_constraint {
            res.unwrap();
        } else {
            assert_matches!(
                res,
                Err(BlockstoreProcessorError::InvalidTransaction(
                    TransactionError::InvalidAccountForFee
                ))
            );
        }
    }

    #[test]
    fn test_update_transaction_statuses() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(11_000);
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        // Make sure instruction errors still update the signature cache
        let pubkey = solana_pubkey::new_rand();
        bank.transfer(1_000, &mint_keypair, &pubkey).unwrap();
        assert_eq!(bank.transaction_count(), 1);
        assert_eq!(bank.get_balance(&pubkey), 1_000);
        assert_eq!(
            bank.transfer(10_001, &mint_keypair, &pubkey),
            Err(TransactionError::InstructionError(
                0,
                SystemError::ResultWithNegativeLamports.into(),
            ))
        );
        assert_eq!(
            bank.transfer(10_001, &mint_keypair, &pubkey),
            Err(TransactionError::AlreadyProcessed)
        );

        // Make sure fees-only transactions still update the signature cache
        let missing_program_id = Pubkey::new_unique();
        let tx = Transaction::new_signed_with_payer(
            &[Instruction::new_with_wincode(
                missing_program_id,
                &10,
                Vec::new(),
            )],
            Some(&mint_keypair.pubkey()),
            &[&mint_keypair],
            bank.last_blockhash(),
        );
        // First process attempt will fail but still update status cache
        assert_eq!(
            bank.process_transaction(&tx),
            Err(TransactionError::ProgramAccountNotFound)
        );
        // Second attempt will be rejected since tx was already in status cache
        assert_eq!(
            bank.process_transaction(&tx),
            Err(TransactionError::AlreadyProcessed)
        );

        // Make sure other errors don't update the signature cache
        let tx = system_transaction::transfer(&mint_keypair, &pubkey, 1000, Hash::default());
        let signature = tx.signatures[0];

        // Should fail with blockhash not found
        assert_eq!(
            bank.process_transaction(&tx).map(|_| signature),
            Err(TransactionError::BlockhashNotFound)
        );

        // Should fail again with blockhash not found
        assert_eq!(
            bank.process_transaction(&tx).map(|_| signature),
            Err(TransactionError::BlockhashNotFound)
        );
    }

    #[test]
    fn test_update_transaction_statuses_fail() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(11_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let (bank, _bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let success_tx = system_transaction::transfer(
            &mint_keypair,
            &keypair1.pubkey(),
            1,
            bank.last_blockhash(),
        );
        let test_tx = system_transaction::transfer(
            &mint_keypair,
            &keypair2.pubkey(),
            2,
            bank.last_blockhash(),
        );

        let entry_1_to_mint = next_entry(
            &bank.last_blockhash(),
            1,
            vec![
                success_tx,
                test_tx.clone(), // will collide
            ],
        );

        process_entries_for_tests_with_scheduler(&bank, vec![entry_1_to_mint]).unwrap();

        assert_eq!(
            bank.process_transaction(&test_tx),
            Err(TransactionError::AlreadyProcessed)
        );
    }

    #[test]
    fn test_halt_at_slot_starting_snapshot_root() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(123);

        // Create roots at slots 0, 1
        let forks = tr(0) / tr(1);
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        blockstore.add_tree(
            forks,
            false,
            true,
            genesis_config.ticks_per_slot,
            genesis_config.hash(),
        );
        blockstore.set_roots([0, 1].iter()).unwrap();

        // Specify halting at slot 0
        let opts = ProcessOptions {
            run_verification: true,
            halt_at_slot: Some(0),
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        // Should be able to fetch slot 0 because we specified halting at slot 0, even
        // if there is a greater root at slot 1.
        assert!(bank_forks.get(0).is_some());
    }

    #[test]
    fn test_process_blockstore_from_root() {
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_tower_genesis_config(123);

        let ticks_per_slot = 1;
        genesis_config.ticks_per_slot = ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        /*
          Build a blockstore in the ledger with the following fork structure:

               slot 0 (all ticks)
                 |
               slot 1 (all ticks)
                 |
               slot 2 (all ticks)
                 |
               slot 3 (all ticks) -> root
                 |
               slot 4 (all ticks)
                 |
               slot 5 (all ticks) -> root
                 |
               slot 6 (all ticks)
        */

        let mut last_hash = blockhash;
        for i in 0..6 {
            last_hash =
                fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, i + 1, i, last_hash);
        }
        blockstore.set_roots([3, 5].iter()).unwrap();

        // Set up bank1
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get_with_scheduler(0).unwrap();
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(NonZeroUsize::MIN);
        process_bank_0(
            &bank0,
            compute_shred_version(&genesis_config.hash(), None),
            &blockstore,
            &replay_verification_worker_pool,
            &opts,
            None,
            None,
            &MigrationStatus::default(),
        )
        .unwrap();
        let bank0_last_blockhash = bank0.last_blockhash();
        let bank1_child =
            Bank::new_from_parent(bank0.clone_without_scheduler(), SlotLeader::default(), 1);
        let bank1 = bank_forks.write().unwrap().insert(bank1_child);
        confirm_full_slot(
            &blockstore,
            &bank1,
            compute_shred_version(&genesis_config.hash(), None),
            &replay_verification_worker_pool,
            &opts,
            &mut ConfirmationProgress::new(bank0_last_blockhash),
            None,
            &mut ExecuteTimings::default(),
            &MigrationStatus::default(),
        )
        .unwrap();
        bank_forks.write().unwrap().set_root(1, None, None);

        let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&bank1);

        // Test process_blockstore_from_root() from slot 1 onwards
        process_blockstore_from_root(
            &blockstore,
            &bank_forks,
            compute_shred_version(&genesis_config.hash(), None),
            &leader_schedule_cache,
            &opts,
            None,
            None,
            None, // snapshot_controller
        )
        .unwrap();

        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(frozen_bank_slots(&bank_forks), vec![5, 6]);
        assert_eq!(bank_forks.working_bank().slot(), 6);
        assert_eq!(bank_forks.root(), 5);

        // Verify the parents of the head of the fork
        assert_eq!(
            &bank_forks[6]
                .parents()
                .iter()
                .map(|bank| bank.slot())
                .collect::<Vec<_>>(),
            &[5]
        );

        // Check that bank forks has the correct banks
        verify_fork_infos(&bank_forks);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum StartupReplayEvent {
        Created {
            slot: Slot,
            parent: Slot,
            bank_id: solana_runtime::bank::BankId,
        },
        Frozen {
            slot: Slot,
            bank_id: solana_runtime::bank::BankId,
            entry_count: u64,
            executed_transaction_count: u64,
        },
        Dead {
            slot: Slot,
            bank_id: solana_runtime::bank::BankId,
        },
    }

    // Records the startup replay callbacks a geyser host would turn into
    // CreatedBank and block metadata notifications.
    fn record_startup_replay_events(
        opts: &mut ProcessOptions,
    ) -> Arc<Mutex<Vec<StartupReplayEvent>>> {
        let events = Arc::<Mutex<Vec<StartupReplayEvent>>>::default();
        opts.new_bank_callback = Some(Arc::new({
            let events = events.clone();
            move |bank: &Bank| {
                assert!(!bank.is_frozen());
                events.lock().unwrap().push(StartupReplayEvent::Created {
                    slot: bank.slot(),
                    parent: bank.parent_slot(),
                    bank_id: bank.bank_id(),
                });
            }
        }));
        opts.slot_callback = Some(Arc::new({
            let events = events.clone();
            move |bank: &Bank, entry_count: u64| {
                assert!(bank.is_frozen());
                events.lock().unwrap().push(StartupReplayEvent::Frozen {
                    slot: bank.slot(),
                    bank_id: bank.bank_id(),
                    entry_count,
                    executed_transaction_count: bank.executed_transaction_count(),
                });
            }
        }));
        opts.dead_bank_callback = Some(Arc::new({
            let events = events.clone();
            // A bank hash mismatch is found after freezing: the bank may be frozen.
            move |bank: &Bank, _: &BlockstoreProcessorError| {
                events.lock().unwrap().push(StartupReplayEvent::Dead {
                    slot: bank.slot(),
                    bank_id: bank.bank_id(),
                });
            }
        }));
        events
    }

    fn startup_replay_slots(events: &[StartupReplayEvent], created: bool) -> Vec<Slot> {
        let mut slots: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StartupReplayEvent::Created { slot, .. } if created => Some(*slot),
                StartupReplayEvent::Frozen { slot, .. } if !created => Some(*slot),
                _ => None,
            })
            .collect();
        slots.sort_unstable();
        slots
    }

    // Every frozen bank was announced as created first, under the same bank id,
    // and its entry count is the number of entries stored for its slot.
    fn assert_frozen_after_created(events: &[StartupReplayEvent], blockstore: &Blockstore) {
        for (i, event) in events.iter().enumerate() {
            let StartupReplayEvent::Frozen {
                slot,
                bank_id,
                entry_count,
                ..
            } = event
            else {
                continue;
            };
            assert!(
                events[..i].iter().any(|created| matches!(
                    created,
                    StartupReplayEvent::Created { slot: s, bank_id: b, .. }
                        if s == slot && b == bank_id
                )),
                "slot {slot} frozen before it was created: {events:?}"
            );
            assert_eq!(
                *entry_count,
                blockstore.get_slot_entries(*slot, 0).unwrap().len() as u64
            );
        }
    }

    #[test]
    fn test_startup_replay_bank_callbacks() {
        agave_logger::setup();
        /*
          slot 0
            |    \
          slot 1  slot 3 (one tick missing: fails verification)
          (txs)
            |
          slot 2 (ticks only: zero transactions)
        */
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());

        let txs = vec![
            system_transaction::transfer(&mint_keypair, &Keypair::new().pubkey(), 1, blockhash),
            system_transaction::transfer(&mint_keypair, &Keypair::new().pubkey(), 1, blockhash),
        ];
        let tx_entry = next_entry(&blockhash, 1, txs);
        let mut entries = vec![tx_entry.clone()];
        entries.extend(create_ticks(ticks_per_slot, 0, tx_entry.hash));
        let slot1_last_hash = entries.last().unwrap().hash;
        blockstore
            .write_entries(
                1,
                0,
                0,
                ticks_per_slot,
                Some(0),
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            )
            .unwrap();
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 1, slot1_last_hash);
        blockstore
            .write_entries(
                3,
                0,
                0,
                ticks_per_slot,
                Some(0),
                true,
                &Arc::new(Keypair::new()),
                create_ticks(ticks_per_slot - 1, 0, blockhash),
                0,
            )
            .unwrap();

        let mut opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let events = record_startup_replay_events(&mut opts);

        // Nothing drains the transaction status channel while the blockstore is
        // processed, so transaction notifications lag the bank callbacks the way
        // a slow TransactionStatusService would: the callbacks must not wait.
        let (transaction_status_sender, transaction_status_receiver) =
            crossbeam_channel::unbounded();
        let transaction_status_sender = TransactionStatusSender {
            sender: transaction_status_sender,
            dependency_tracker: None,
        };

        // Block metadata goes out in live replay's order: after the bank hash is
        // stored and the bank's freeze message is queued for the transaction
        // status service. Inspect the undrained channel without blocking: a
        // blocking receive would hang replay if the order regressed.
        let freezes_seen_before_metadata = Arc::new(AtomicUsize::new(0));
        let record_frozen = opts.slot_callback.take().unwrap();
        opts.slot_callback = Some(Arc::new({
            let blockstore = blockstore.clone();
            let transaction_status_receiver = transaction_status_receiver.clone();
            let freezes_seen_before_metadata = freezes_seen_before_metadata.clone();
            move |bank: &Bank, entry_count: u64| {
                assert_eq!(blockstore.get_bank_hash(bank.slot()), Some(bank.hash()));
                let mut freeze_queued = false;
                for message in transaction_status_receiver.try_iter() {
                    match message {
                        TransactionStatusMessage::Freeze(frozen) => {
                            freeze_queued |=
                                frozen.slot() == bank.slot() && frozen.bank_id() == bank.bank_id();
                        }
                        TransactionStatusMessage::PurgeTransactionHistory {
                            done_sender: Some(done_sender),
                            ..
                        } => {
                            let _ = done_sender.send(());
                        }
                        _ => (),
                    }
                }
                assert!(
                    freeze_queued,
                    "slot {} metadata before its freeze",
                    bank.slot()
                );
                freezes_seen_before_metadata.fetch_add(1, Ordering::Relaxed);
                record_frozen(bank, entry_count);
            }
        }));

        let exit = Arc::default();
        let (bank_forks, _) = crate::bank_forks_utils::load_bank_forks_from_genesis(
            &genesis_config,
            &blockstore,
            Vec::new(),
            &opts,
            Some(&transaction_status_sender),
            None,
            None,
            exit,
        )
        .unwrap();
        bank_forks.write().unwrap().install_scheduler_pool(
            DefaultSchedulerPool::new_for_verification(
                None,
                None,
                Some(transaction_status_sender.clone()),
                None,
            ),
        );
        let leader_schedule_cache =
            LeaderScheduleCache::new_from_bank(&bank_forks.read().unwrap().root_bank());
        process_blockstore_from_root(
            &blockstore,
            &bank_forks,
            compute_shred_version(&genesis_config.hash(), None),
            &leader_schedule_cache,
            &opts,
            Some(&transaction_status_sender),
            None,
            None,
        )
        .unwrap();
        // Slots 1 and 2 found their freeze message still queued.
        assert_eq!(freezes_seen_before_metadata.load(Ordering::Relaxed), 2);
        assert_eq!(
            frozen_bank_slots(&bank_forks.read().unwrap()),
            vec![0, 1, 2]
        );

        let events = events.lock().unwrap();
        // Bank 0 is built from genesis, not replayed: never announced. Slot 3 was
        // created but failed verification: announced dead under the same bank
        // id, never frozen.
        assert_eq!(startup_replay_slots(&events, true), vec![1, 2, 3]);
        assert_eq!(startup_replay_slots(&events, false), vec![1, 2]);
        let created_3 = events
            .iter()
            .position(|event| matches!(event, StartupReplayEvent::Created { slot: 3, .. }));
        let dead: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| match event {
                StartupReplayEvent::Dead { slot, bank_id } => Some((i, *slot, *bank_id)),
                _ => None,
            })
            .collect();
        assert_eq!(dead.len(), 1, "{events:?}");
        let (dead_index, dead_slot, dead_bank_id) = dead[0];
        assert_eq!(dead_slot, 3);
        let created_3 = created_3.unwrap();
        assert!(created_3 < dead_index);
        assert_matches!(
            events[created_3],
            StartupReplayEvent::Created { bank_id, .. } if bank_id == dead_bank_id
        );
        assert_frozen_after_created(&events, &blockstore);
        let bank_forks = bank_forks.read().unwrap();
        for event in events.iter() {
            match event {
                StartupReplayEvent::Created { slot, parent, .. } => {
                    assert_eq!(*parent, if *slot == 2 { 1 } else { 0 });
                }
                StartupReplayEvent::Frozen {
                    slot,
                    bank_id,
                    executed_transaction_count,
                    ..
                } => {
                    assert_eq!(*bank_id, bank_forks[*slot].bank_id());
                    assert_eq!(*executed_transaction_count, if *slot == 1 { 2 } else { 0 });
                }
                StartupReplayEvent::Dead { .. } => (),
            }
        }
    }

    #[test]
    fn test_startup_replay_bank_callbacks_exclude_root() {
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_tower_genesis_config(123);
        let ticks_per_slot = 1;
        genesis_config.ticks_per_slot = ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let mut last_hash = blockhash;
        for i in 0..4 {
            last_hash =
                fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, i + 1, i, last_hash);
        }

        // Start from a root at slot 2, the way a validator starts from a
        // snapshot: slots 0 to 2 are not replayed and must not be announced.
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let mut opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(NonZeroUsize::MIN);
        let mut parent = bank_forks.read().unwrap().get_with_scheduler(0).unwrap();
        process_bank_0(
            &parent,
            compute_shred_version(&genesis_config.hash(), None),
            &blockstore,
            &replay_verification_worker_pool,
            &opts,
            None,
            None,
            &MigrationStatus::default(),
        )
        .unwrap();
        for slot in 1..=2 {
            let last_blockhash = parent.last_blockhash();
            let child = Bank::new_from_parent(
                parent.clone_without_scheduler(),
                SlotLeader::default(),
                slot,
            );
            let bank = bank_forks.write().unwrap().insert(child);
            confirm_full_slot(
                &blockstore,
                &bank,
                compute_shred_version(&genesis_config.hash(), None),
                &replay_verification_worker_pool,
                &opts,
                &mut ConfirmationProgress::new(last_blockhash),
                None,
                &mut ExecuteTimings::default(),
                &MigrationStatus::default(),
            )
            .unwrap();
            bank.freeze();
            parent = bank;
        }
        bank_forks.write().unwrap().set_root(2, None, None);

        let events = record_startup_replay_events(&mut opts);
        let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&parent);
        process_blockstore_from_root(
            &blockstore,
            &bank_forks,
            compute_shred_version(&genesis_config.hash(), None),
            &leader_schedule_cache,
            &opts,
            None,
            None,
            None, // snapshot_controller
        )
        .unwrap();

        let events = events.lock().unwrap();
        assert_eq!(startup_replay_slots(&events, true), vec![3, 4]);
        assert_eq!(startup_replay_slots(&events, false), vec![3, 4]);
        assert_frozen_after_created(&events, &blockstore);
    }

    #[test]
    fn test_startup_replay_pruned_pending_bank_not_announced() {
        /*
                 slot 0
                   |
                 slot 1 (root)
               /   |    \
          slot 2   |   slot 5 (still queued when root 4 prunes it)
             |     |
          slot 3 slot 4 (root)
        */
        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let ticks_per_slot = genesis_config.ticks_per_slot;
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot1_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 1, 0, blockhash);
        let slot2_hash =
            fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 2, 1, slot1_hash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 3, 2, slot2_hash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 4, 1, slot1_hash);
        fill_blockstore_slot_with_ticks(&blockstore, ticks_per_slot, 5, 1, slot1_hash);
        blockstore.set_roots([0, 1, 4].iter()).unwrap();

        let mut opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let events = record_startup_replay_events(&mut opts);
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        assert_eq!(bank_forks.read().unwrap().root(), 4);

        // Slots 2 and 3 are replayed before root 4 prunes them; slot 5 was queued
        // behind slot 4 and is dropped without replay, so it is never announced.
        let events = events.lock().unwrap();
        assert_eq!(startup_replay_slots(&events, true), vec![1, 2, 3, 4]);
        assert_eq!(startup_replay_slots(&events, false), vec![1, 2, 3, 4]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StartupReplayEvent::Dead { .. })),
            "{events:?}"
        );
        assert_frozen_after_created(&events, &blockstore);
    }

    #[test]
    fn test_startup_replay_bank_hash_mismatch_sends_no_metadata() {
        let GenesisConfigInfo { genesis_config, .. } = create_tower_genesis_config(10_000);
        let (ledger_path, blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        // Two forks off slot 0: slot 1 fails its bank hash check, slot 2 does not.
        for slot in [1, 2] {
            fill_blockstore_slot_with_ticks(
                &blockstore,
                genesis_config.ticks_per_slot,
                slot,
                0,
                blockhash,
            );
        }

        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get_with_scheduler(0).unwrap();
        let mut opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(NonZeroUsize::MIN);
        let shred_version = compute_shred_version(&genesis_config.hash(), None);
        process_bank_0(
            &bank0,
            shred_version,
            &blockstore,
            &replay_verification_worker_pool,
            &opts,
            None,
            None,
            &MigrationStatus::default(),
        )
        .unwrap();
        let events = record_startup_replay_events(&mut opts);

        for (slot, expected_hash) in [(1, Some(Hash::new_unique())), (2, None)] {
            let bank =
                Bank::new_from_parent(bank0.clone_without_scheduler(), SlotLeader::default(), slot);
            if let Some(expected_hash) = expected_hash {
                bank.set_expected_bank_hash(expected_hash);
            }
            let bank = BankWithScheduler::new_without_scheduler(Arc::new(bank));
            let result = process_single_slot(
                &blockstore,
                &bank,
                shred_version,
                &replay_verification_worker_pool,
                &opts,
                &mut ConfirmationProgress::new(bank0.last_blockhash()),
                None,
                None,
                &mut ExecuteTimings::default(),
                &MigrationStatus::default(),
            );
            if expected_hash.is_some() {
                assert_matches!(
                    result,
                    Err(BlockstoreProcessorError::BankHashMismatch(1, ..))
                );
                assert!(events.lock().unwrap().is_empty());
            } else {
                result.unwrap();
            }
        }
        assert_eq!(
            startup_replay_slots(&events.lock().unwrap(), false),
            vec![2]
        );
    }

    #[test]
    #[ignore]
    fn test_process_entries_stress() {
        // this test throws lots of rayon threads at process_entries()
        //  finds bugs in very low-layer stuff
        agave_logger::setup();
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(1_000_000_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let (mut bank, _bank_forks) = bank.wrap_with_bank_forks_for_tests();

        const NUM_TRANSFERS_PER_ENTRY: usize = 8;
        const NUM_TRANSFERS: usize = NUM_TRANSFERS_PER_ENTRY * 32;

        let keypairs: Vec<_> = (0..NUM_TRANSFERS * 2).map(|_| Keypair::new()).collect();

        // give everybody one lamport
        for keypair in &keypairs {
            bank.transfer(1, &mint_keypair, &keypair.pubkey())
                .expect("funding failed");
        }

        let present_account_key = Keypair::new();
        let present_account = AccountSharedData::new_with_data(1, vec![0; 10], &Pubkey::default());
        bank.store_account(&present_account_key.pubkey(), &present_account);

        let mut i = 0;
        let mut hash = bank.last_blockhash();
        let mut root: Option<Arc<Bank>> = None;
        loop {
            let entries: Vec<_> = (0..NUM_TRANSFERS)
                .step_by(NUM_TRANSFERS_PER_ENTRY)
                .map(|i| {
                    next_entry_mut(&mut hash, 0, {
                        let mut transactions = (i..i + NUM_TRANSFERS_PER_ENTRY)
                            .map(|i| {
                                system_transaction::transfer(
                                    &keypairs[i],
                                    &keypairs[i + NUM_TRANSFERS].pubkey(),
                                    1,
                                    bank.last_blockhash(),
                                )
                            })
                            .collect::<Vec<_>>();

                        transactions.push(system_transaction::create_account(
                            &mint_keypair,
                            &present_account_key, // puts a TX error in results
                            bank.last_blockhash(),
                            100,
                            100,
                            &solana_pubkey::new_rand(),
                        ));
                        transactions
                    })
                })
                .collect();
            info!("paying iteration {i}");
            process_entries_for_tests_with_scheduler(&bank, entries).expect("paying failed");

            let entries: Vec<_> = (0..NUM_TRANSFERS)
                .step_by(NUM_TRANSFERS_PER_ENTRY)
                .map(|i| {
                    next_entry_mut(
                        &mut hash,
                        0,
                        (i..i + NUM_TRANSFERS_PER_ENTRY)
                            .map(|i| {
                                system_transaction::transfer(
                                    &keypairs[i + NUM_TRANSFERS],
                                    &keypairs[i].pubkey(),
                                    1,
                                    bank.last_blockhash(),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();

            info!("refunding iteration {i}");
            process_entries_for_tests_with_scheduler(&bank, entries).expect("refunding failed");

            // advance to next block
            process_entries_for_tests_with_scheduler(
                &bank,
                (0..bank.ticks_per_slot())
                    .map(|_| next_entry_mut(&mut hash, 1, vec![]))
                    .collect::<Vec<_>>(),
            )
            .expect("process ticks failed");

            if i % 16 == 0 {
                if let Some(old_root) = root {
                    old_root.squash();
                }
                root = Some(bank.clone());
            }
            i += 1;

            let slot = bank.slot() + rng().random_range(1..3);
            bank = Arc::new(Bank::new_from_parent(bank, SlotLeader::default(), slot));
        }
    }

    fn get_epoch_schedule(genesis_config: &GenesisConfig) -> EpochSchedule {
        let bank = Bank::new_for_tests(genesis_config);
        bank.epoch_schedule().clone()
    }

    fn frozen_bank_slots(bank_forks: &BankForks) -> Vec<Slot> {
        let mut slots: Vec<_> = bank_forks
            .frozen_banks()
            .map(|(slot, _bank)| slot)
            .collect();
        slots.sort_unstable();
        slots
    }

    // Check that `bank_forks` contains all the ancestors and banks for each fork identified in
    // `bank_forks_info`
    fn verify_fork_infos(bank_forks: &BankForks) {
        for slot in frozen_bank_slots(bank_forks) {
            let head_bank = &bank_forks[slot];
            let mut parents = head_bank.parents();
            parents.push(head_bank.clone());

            // Ensure the tip of each fork and all its parents are in the given bank_forks
            for parent in parents {
                let parent_bank = &bank_forks[parent.slot()];
                assert_eq!(parent_bank.slot(), parent.slot());
                assert!(parent_bank.is_frozen());
            }
        }
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_supermajority_root_from_vote_accounts() {
        let convert_to_vote_accounts = |roots_stakes: Vec<(Slot, u64)>| -> VoteAccountsHashMap {
            roots_stakes
                .into_iter()
                .map(|(root, stake)| {
                    let mut vote_state = VoteStateV4::default();
                    vote_state.root_slot = Some(root);
                    let mut vote_account = AccountSharedData::new_with_data(
                        1,
                        vec![0; VoteStateV4::size_of()],
                        &solana_vote_program::id(),
                    );
                    let versioned = VoteStateVersions::new_v4(vote_state);
                    VoteStateV4::serialize(&versioned, vote_account.data_as_mut_slice()).unwrap();
                    (
                        solana_pubkey::new_rand(),
                        (stake, VoteAccount::try_from(vote_account).unwrap()),
                    )
                })
                .collect()
        };

        let total_stake = 10;

        // Supermajority root should be None
        let migration_status = MigrationStatus::default();
        assert!(
            supermajority_root_from_vote_accounts(
                total_stake,
                &HashMap::default(),
                &migration_status,
            )
            .is_none()
        );

        // Supermajority root should be None
        let roots_stakes = vec![(8, 1), (3, 1), (4, 1), (8, 1)];
        let accounts = convert_to_vote_accounts(roots_stakes);
        assert!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .is_none()
        );

        // Supermajority root should be 4, has 7/10 of the stake
        let roots_stakes = vec![(8, 1), (3, 1), (4, 1), (8, 5)];
        let accounts = convert_to_vote_accounts(roots_stakes);
        assert_eq!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .unwrap(),
            4
        );

        // Supermajority root should be 8, it has 7/10 of the stake
        let roots_stakes = vec![(8, 1), (3, 1), (4, 1), (8, 6)];
        let accounts = convert_to_vote_accounts(roots_stakes);
        assert_eq!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .unwrap(),
            8
        );

        // Vote-state roots do not identify an Alpenglow block. Once migration starts, only
        // pre-migration roots may be inferred from vote accounts.
        let migration_slot = migration_status.record_feature_activation(0);
        let accounts = convert_to_vote_accounts(vec![(migration_slot - 1, total_stake)]);
        assert_eq!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status),
            Some(migration_slot - 1),
        );
        let accounts = convert_to_vote_accounts(vec![(migration_slot, total_stake)]);
        assert!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .is_none()
        );

        // After the migrationary phase, no vote-account root may be inferred, including a root
        // whose slot predates migration.
        let genesis_block = Block::new_unique(migration_slot - 1);
        migration_status.set_genesis_block(genesis_block);
        migration_status.set_genesis_certificate(genesis_certificate(genesis_block));
        assert!(migration_status.is_ready_to_enable());
        let accounts = convert_to_vote_accounts(vec![(migration_slot - 1, total_stake)]);
        assert!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .is_none()
        );

        migration_status.enable_alpenglow_during_startup();
        assert!(migration_status.is_alpenglow_enabled());
        assert!(
            supermajority_root_from_vote_accounts(total_stake, &accounts, &migration_status)
                .is_none()
        );
    }

    fn confirm_slot_entries_with_pool_for_tests(
        pool: &Arc<DefaultSchedulerPool>,
        bank: &Arc<Bank>,
        slot_entries: Vec<Entry>,
        slot_full: bool,
        progress: &mut ConfirmationProgress,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(NonZeroUsize::MIN);
        let bank = take_bank_with_scheduler_for_tests(pool, bank.clone());
        let result = confirm_slot_entries(
            &bank,
            &replay_verification_worker_pool,
            (entry_views_for_tests(slot_entries), 0, slot_full),
            &mut ConfirmationTiming::default(),
            progress,
            false,
            None,
            &MigrationStatus::default(),
        );
        let (wait_result, _timings) = bank.wait_for_completed_scheduler().unwrap();
        result?;
        progress.wait_for_all_verification_results(&mut 0, &mut 0)?;
        wait_result?;
        finish_slot_replay(&bank, progress)
    }

    fn confirm_slot_entries_for_tests(
        bank: &Arc<Bank>,
        slot_entries: Vec<Entry>,
        slot_full: bool,
        prev_entry_hash: Hash,
    ) -> result::Result<(), BlockstoreProcessorError> {
        let pool = DefaultSchedulerPool::new_for_verification(None, None, None, None);
        let mut progress = ConfirmationProgress::new(prev_entry_hash);
        let result = confirm_slot_entries_with_pool_for_tests(
            &pool,
            bank,
            slot_entries,
            slot_full,
            &mut progress,
        );
        // Shut the pool down so its schedulers release `bank`
        pool.uninstalled_from_bank_forks();
        result
    }

    fn create_test_transactions(
        mint_keypair: &Keypair,
        genesis_hash: &Hash,
    ) -> Vec<ReplayTransaction> {
        let pubkey = solana_pubkey::new_rand();
        let keypair2 = Keypair::new();
        let pubkey2 = solana_pubkey::new_rand();
        let keypair3 = Keypair::new();
        let pubkey3 = solana_pubkey::new_rand();

        vec![
            ReplayTransaction::from(system_transaction::transfer(
                mint_keypair,
                &pubkey,
                1,
                *genesis_hash,
            )),
            ReplayTransaction::from(system_transaction::transfer(
                &keypair2,
                &pubkey2,
                1,
                *genesis_hash,
            )),
            ReplayTransaction::from(system_transaction::transfer(
                &keypair3,
                &pubkey3,
                1,
                *genesis_hash,
            )),
        ]
    }

    #[test]
    fn test_confirm_slot_entries_progress_num_txs_indexes() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100 * LAMPORTS_PER_SOL);
        let genesis_hash = genesis_config.hash();
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let (transaction_status_sender, transaction_status_receiver) = bounded(1024);
        let transaction_status_sender = TransactionStatusSender {
            sender: transaction_status_sender,
            dependency_tracker: None,
        };
        let pool = DefaultSchedulerPool::new_for_verification(
            None,
            None,
            Some(transaction_status_sender),
            None,
        );
        let mut progress = ConfirmationProgress::new(genesis_hash);
        let amount = genesis_config.rent.minimum_balance(0);
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();
        bank.transfer(LAMPORTS_PER_SOL, &mint_keypair, &keypair1.pubkey())
            .unwrap();
        bank.transfer(LAMPORTS_PER_SOL, &mint_keypair, &keypair2.pubkey())
            .unwrap();

        let blockhash = bank.last_blockhash();
        let tx1 = system_transaction::transfer(
            &keypair1,
            &keypair3.pubkey(),
            amount,
            bank.last_blockhash(),
        );
        let tx2 = system_transaction::transfer(
            &keypair2,
            &keypair4.pubkey(),
            amount,
            bank.last_blockhash(),
        );
        let entry = next_entry(&blockhash, 1, vec![tx1, tx2]);
        let new_hash = entry.hash;

        confirm_slot_entries_with_pool_for_tests(&pool, &bank, vec![entry], false, &mut progress)
            .unwrap();
        assert_eq!(progress.num_txs, 2);
        // The unified scheduler executes each transaction as its own task, so statuses arrive
        // as multiple batches in no particular order.
        let indexes = receive_transaction_indexes(&transaction_status_receiver);
        assert_eq!(indexes, [0, 1]);

        let tx1 = system_transaction::transfer(
            &keypair1,
            &keypair3.pubkey(),
            amount + 1,
            bank.last_blockhash(),
        );
        let tx2 = system_transaction::transfer(
            &keypair2,
            &keypair4.pubkey(),
            amount + 1,
            bank.last_blockhash(),
        );
        let tx3 = system_transaction::transfer(
            &mint_keypair,
            &Pubkey::new_unique(),
            amount,
            bank.last_blockhash(),
        );
        let entry = next_entry(&new_hash, 1, vec![tx1, tx2, tx3]);

        confirm_slot_entries_with_pool_for_tests(&pool, &bank, vec![entry], false, &mut progress)
            .unwrap();
        assert_eq!(progress.num_txs, 5);
        let indexes = receive_transaction_indexes(&transaction_status_receiver);
        assert_eq!(indexes, [2, 3, 4]);
    }

    fn receive_transaction_indexes(
        receiver: &crossbeam_channel::Receiver<TransactionStatusMessage>,
    ) -> Vec<usize> {
        let mut indexes = vec![];
        while let Ok(message) = receiver.try_recv() {
            match message {
                TransactionStatusMessage::Batch((batch, _sequence)) => {
                    assert_eq!(batch.transactions.len(), batch.transaction_indexes.len());
                    indexes.extend_from_slice(&batch.transaction_indexes);
                }
                TransactionStatusMessage::Freeze(_) => {}
                TransactionStatusMessage::Rooted { .. }
                | TransactionStatusMessage::PurgeTransactionHistory { .. } => unreachable!(),
            }
        }
        indexes.sort();
        indexes
    }

    #[test]
    fn test_confirm_slot_entries_async_sigverify_fail() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100 * LAMPORTS_PER_SOL);
        let genesis_hash = genesis_config.hash();
        let (bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

        let mut tx =
            system_transaction::transfer(&mint_keypair, &Pubkey::new_unique(), 1, genesis_hash);
        tx.signatures[0] = solana_signature::Signature::default();
        let entry = Entry::new(&genesis_hash, 1, vec![tx]);

        assert_matches!(
            confirm_slot_entries_for_tests(&bank, vec![entry], false, genesis_hash),
            Err(BlockstoreProcessorError::InvalidTransaction(
                TransactionError::SignatureFailure
            ))
        );
    }

    #[test]
    fn test_verification_workers_small_capacity() {
        let num_workers = 2;
        let channel_capacity = 1;
        let worker_pool = ReplayVerificationWorkerPool::with_capacity(
            NonZeroUsize::new(num_workers).unwrap(),
            channel_capacity,
        );
        let mut progress = AsyncVerificationProgress::new(channel_capacity);
        let start_hash = Hash::new_unique();
        let verification_entries = entry::entries_to_verification_data(&create_ticks(
            (num_workers + 1) as u64,
            1,
            start_hash,
        ));

        for _ in 0..10 {
            progress
                .spawn_poh_verification(&worker_pool, verification_entries.clone(), start_hash, 0)
                .unwrap();
            assert_eq!(progress.pending_jobs, channel_capacity);
        }

        progress.wait_for_all_results().unwrap();
        assert_eq!(progress.pending_jobs, 0);
    }

    #[test]
    fn test_verification_workers_max_results() {
        let num_workers = 4;
        // ideally we'd use MAX_FEC_SETS_PER_SLOT here, but CI is too slow to be true
        let fake_max_fec_sets_per_slot = 10usize;
        let job_capacity = fake_max_fec_sets_per_slot
            // poh + signature verification
            .checked_mul(2)
            .unwrap()
            // each poh/signature batch can be split into multiple jobs, at most 1 for each worker
            .checked_mul(num_workers)
            .expect("verification job queue capacity overflow");
        let worker_pool = ReplayVerificationWorkerPool::with_capacity(
            NonZeroUsize::new(num_workers).unwrap(),
            job_capacity,
        );

        // make sure that each batch generates work for each worker
        let num_items = num_workers + 1;

        let start_hash = Hash::new_unique();
        let verification_entries =
            entry::entries_to_verification_data(&create_ticks(num_items as u64, 1, start_hash));
        let transaction = system_transaction::transfer(
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            Hash::new_unique(),
        );
        let entry = Entry::new(&Hash::new_unique(), 1, vec![transaction; num_items]);

        // Simulate two parallel banks. This tests that we make progress even when the number of
        // jobs exceeds the capacity of the pool.
        let result_channel_capacity = worker_pool.job_capacity;
        let mut progresses = [
            AsyncVerificationProgress::new(result_channel_capacity),
            AsyncVerificationProgress::new(result_channel_capacity),
        ];

        // simulate full slots
        for _ in 0..fake_max_fec_sets_per_slot {
            for (slot, progress) in progresses.iter_mut().enumerate() {
                let slot = slot as Slot;
                progress
                    .spawn_poh_verification(
                        &worker_pool,
                        verification_entries.clone(),
                        start_hash,
                        slot,
                    )
                    .unwrap();
                let unverified_signatures = entry::validate_and_hash_transactions(
                    entry_views_for_tests(vec![entry.clone()]),
                    num_items,
                    transaction_hash_verify_thread_pool(),
                    |unsanitized: UnsanitizedTransactionView<Bytes>| {
                        let sanitized = unsanitized
                            .sanitize()
                            .map_err(|_| TransactionError::SanitizeFailure)?;
                        let statically_loaded = RuntimeTransaction::<
                            SanitizedTransactionView<Bytes>,
                        >::try_new(
                            sanitized, MessageHash::Compute
                        )?;
                        ReplayTransaction::try_new(
                            statically_loaded,
                            None,
                            &agave_reserved_account_keys::ReservedAccountKeys::empty_key_set(),
                        )
                    },
                )
                .unwrap()
                .unverified_signatures;
                progress
                    .spawn_signature_verification(&worker_pool, unverified_signatures, slot)
                    .unwrap();
            }
        }

        let expected_results = result_channel_capacity;
        for progress in &progresses {
            assert_eq!(progress.pending_jobs, expected_results);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while progresses
            .iter()
            .any(|progress| progress.receiver.len() < expected_results)
            && Instant::now() < deadline
        {
            thread::yield_now();
        }
        let result_counts = progresses
            .each_ref()
            .map(|progress| progress.receiver.len());

        for progress in &mut progresses {
            progress.wait_for_all_results().unwrap();
        }
        assert_eq!(
            result_counts, [expected_results; 2],
            "verification workers did not send all results before the timeout"
        );
    }

    #[test]
    fn test_async_verification_progress_drop() {
        struct BlockingVerificationJob {
            job: VerificationJob,
            barrier: Arc<Barrier>,
        }

        impl BlockingVerificationJob {
            fn run(self) {
                self.barrier.wait();
                self.job.run();
            }
        }

        let config = WorkerPoolConfig::new("solReplayTest", NonZeroUsize::MIN);
        let pool = WorkerPool::spawn(config, |_worker_id| BlockingVerificationJob::run).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let progress = AsyncVerificationProgress::new(1);
        let entries = Arc::new(VerificationBatch {
            data: Vec::new(),
            started: Instant::now(),
            remaining_jobs: AtomicUsize::new(1),
        });
        let result_sender = progress.sender.clone();
        pool.send(BlockingVerificationJob {
            job: VerificationJob::Poh(PohVerificationJob {
                entries,
                range: 0..0,
                start_hash: Hash::default(),
                slot: 0,
                result_sender,
            }),
            barrier: Arc::clone(&barrier),
        });
        // this tests that dropping the progress while a job is running does not panic. Can happen
        // when a slot is dumped.
        drop(progress);
        barrier.wait();
        // this will join the pool
        drop(pool);
    }

    #[test]
    fn test_process_entries_tick_only_requires_no_scheduler() {
        // A tick-only slot (e.g. slot 0, replayed before the scheduler pool is
        // installed) has no transaction entries, so it must process without one.
        let genesis_config = create_genesis_config(100).genesis_config;
        let bank = BankWithScheduler::new_without_scheduler(Arc::new(Bank::new_for_tests(
            &genesis_config,
        )));
        let tick = next_entry(&genesis_config.hash(), 1, vec![]);
        process_entries_for_tests(&bank, vec![tick]).unwrap();
    }

    #[test]
    #[should_panic(expected = "no scheduler installed for bank of slot 0")]
    fn test_process_entries_asserts_installed_scheduler() {
        // Given: a bank with no scheduler installed and a single transaction entry
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = BankWithScheduler::new_without_scheduler(Arc::new(Bank::new_for_tests(
            &genesis_config,
        )));
        let tx = system_transaction::transfer(
            &mint_keypair,
            &Pubkey::new_unique(),
            1,
            genesis_config.hash(),
        );
        let entry = next_entry(&genesis_config.hash(), 1, vec![tx]);

        // When: processing the entry
        // Then: unreachable; the missing-scheduler assert must have fired
        let _ = process_entries_for_tests(&bank, vec![entry]);
    }

    fn do_test_process_entries(should_succeed: bool) {
        agave_logger::setup();
        let dummy_leader_pubkey = solana_pubkey::new_rand();
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(500, &dummy_leader_pubkey, 100);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let context = SchedulingContext::new(bank.clone());

        let txs = create_test_transactions(&mint_keypair, &genesis_config.hash());

        let mut mocked_scheduler = MockInstalledScheduler::new();
        let seq = Arc::new(Mutex::new(mockall::Sequence::new()));
        let seq_cloned = seq.clone();
        mocked_scheduler
            .expect_context()
            .times(1)
            .in_sequence(&mut seq.lock().unwrap())
            .return_const(context);
        if should_succeed {
            mocked_scheduler
                .expect_schedule_execution()
                .times(txs.len())
                .returning(|_, _| Ok(()));
        } else {
            // mocked_scheduler isn't async; so short-circuiting behavior is quite visible in that
            // .times(1) is called instead of .times(txs.len()), not like the succeeding case
            mocked_scheduler
                .expect_schedule_execution()
                .times(1)
                .returning(|_, _| Err(SchedulerAborted));
            mocked_scheduler
                .expect_recover_error_after_abort()
                .times(1)
                .returning(|| TransactionError::InsufficientFundsForFee);
        }
        mocked_scheduler
            .expect_wait_for_termination()
            .with(mockall::predicate::eq(true))
            .times(1)
            .in_sequence(&mut seq.lock().unwrap())
            .returning(move |_| {
                let mut mocked_uninstalled_scheduler = MockUninstalledScheduler::new();
                mocked_uninstalled_scheduler
                    .expect_return_to_pool()
                    .times(1)
                    .in_sequence(&mut seq_cloned.lock().unwrap())
                    .returning(|| ());
                (
                    (Ok(()), ExecuteTimings::default()),
                    Box::new(mocked_uninstalled_scheduler),
                )
            });
        let bank = BankWithScheduler::new(bank, Some(Box::new(mocked_scheduler)));

        let replay_entry = ReplayEntry {
            entry: EntryType::Transactions(txs),
            starting_index: 0,
        };

        let result = schedule_entries(&bank, std::iter::once(Ok(replay_entry)));
        if should_succeed {
            assert_matches!(result, Ok(None));
        } else {
            assert_matches!(
                result,
                Err(BlockstoreProcessorError::InvalidTransaction(
                    TransactionError::InsufficientFundsForFee
                ))
            );
        }
    }

    #[test]
    fn test_process_entries_success() {
        do_test_process_entries(true);
    }

    #[test]
    fn test_process_entries_failure() {
        do_test_process_entries(false);
    }

    #[test]
    fn test_confirm_slot_entries_with_fix() {
        const HASHES_PER_TICK: u64 = 10;
        const TICKS_PER_SLOT: u64 = 2;

        let leader = SlotLeader::new_unique();

        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(10_000);
        genesis_config.poh_config.hashes_per_tick = Some(HASHES_PER_TICK);
        genesis_config.ticks_per_slot = TICKS_PER_SLOT;
        let genesis_hash = genesis_config.hash();

        let (slot_0_bank, _bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let hashes_per_tick = slot_0_bank.hashes_per_tick().unwrap();
        assert_eq!(slot_0_bank.slot(), 0);
        assert_eq!(slot_0_bank.tick_height(), 0);
        assert_eq!(slot_0_bank.max_tick_height(), 2);
        assert_eq!(slot_0_bank.last_blockhash(), genesis_hash);
        assert_eq!(slot_0_bank.get_hash_age(&genesis_hash), Some(0));

        let slot_0_entries = entry::create_ticks(TICKS_PER_SLOT, hashes_per_tick, genesis_hash);
        let slot_0_hash = slot_0_entries.last().unwrap().hash;
        confirm_slot_entries_for_tests(&slot_0_bank, slot_0_entries, true, genesis_hash).unwrap();
        assert_eq!(slot_0_bank.tick_height(), slot_0_bank.max_tick_height());
        assert_eq!(slot_0_bank.last_blockhash(), slot_0_hash);
        assert_eq!(slot_0_bank.get_hash_age(&genesis_hash), Some(1));
        assert_eq!(slot_0_bank.get_hash_age(&slot_0_hash), Some(0));

        let slot_1_entries = entry::create_ticks(TICKS_PER_SLOT, hashes_per_tick, slot_0_hash);
        let slot_1_hash = slot_1_entries.last().unwrap().hash;

        struct TestCase {
            recent_blockhash: Hash,
            expected_result: result::Result<(), BlockstoreProcessorError>,
        }

        let test_cases = [
            TestCase {
                recent_blockhash: slot_1_hash,
                expected_result: Err(BlockstoreProcessorError::InvalidTransaction(
                    TransactionError::BlockhashNotFound,
                )),
            },
            TestCase {
                recent_blockhash: slot_0_hash,
                expected_result: Ok(()),
            },
        ];

        // Check that slot 2 transactions can only use hashes for completed blocks. The unified
        // scheduler surfaces transaction errors only when waiting for its completion, after the
        // slot's ticks have already been registered on the bank, so use a fresh bank per test
        // case to keep a failing case from tainting the following one.
        for TestCase {
            recent_blockhash,
            expected_result,
        } in test_cases
        {
            let slot_2_bank = Arc::new(Bank::new_from_parent(slot_0_bank.clone(), leader, 2));
            assert_eq!(slot_2_bank.slot(), 2);
            assert_eq!(slot_2_bank.tick_height(), 2);
            assert_eq!(slot_2_bank.max_tick_height(), 6);
            assert_eq!(slot_2_bank.last_blockhash(), slot_0_hash);

            let slot_1_entries = entry::create_ticks(TICKS_PER_SLOT, hashes_per_tick, slot_0_hash);
            assert_eq!(slot_1_entries.last().unwrap().hash, slot_1_hash);
            confirm_slot_entries_for_tests(&slot_2_bank, slot_1_entries, false, slot_0_hash)
                .unwrap();
            assert_eq!(slot_2_bank.tick_height(), 4);
            assert_eq!(slot_2_bank.last_blockhash(), slot_0_hash);
            assert_eq!(slot_2_bank.get_hash_age(&genesis_hash), Some(1));
            assert_eq!(slot_2_bank.get_hash_age(&slot_0_hash), Some(0));

            let slot_2_entries = {
                let to_pubkey = Pubkey::new_unique();
                let mut prev_entry_hash = slot_1_hash;
                let mut remaining_entry_hashes = hashes_per_tick;

                let tx =
                    system_transaction::transfer(&mint_keypair, &to_pubkey, 1, recent_blockhash);
                remaining_entry_hashes = remaining_entry_hashes.checked_sub(1).unwrap();
                let mut entries = vec![next_entry_mut(&mut prev_entry_hash, 1, vec![tx])];

                entries.push(next_entry_mut(
                    &mut prev_entry_hash,
                    remaining_entry_hashes,
                    vec![],
                ));
                entries.push(next_entry_mut(
                    &mut prev_entry_hash,
                    hashes_per_tick,
                    vec![],
                ));

                entries
            };

            let slot_2_hash = slot_2_entries.last().unwrap().hash;
            let result =
                confirm_slot_entries_for_tests(&slot_2_bank, slot_2_entries, true, slot_1_hash);
            match (result, expected_result) {
                (Ok(()), Ok(())) => {
                    assert_eq!(slot_2_bank.tick_height(), slot_2_bank.max_tick_height());
                    assert_eq!(slot_2_bank.last_blockhash(), slot_2_hash);
                    assert_eq!(slot_2_bank.get_hash_age(&genesis_hash), Some(2));
                    assert_eq!(slot_2_bank.get_hash_age(&slot_0_hash), Some(1));
                    assert_eq!(slot_2_bank.get_hash_age(&slot_2_hash), Some(0));
                }
                (
                    Err(BlockstoreProcessorError::InvalidTransaction(err)),
                    Err(BlockstoreProcessorError::InvalidTransaction(expected_err)),
                ) => {
                    assert_eq!(err, expected_err);
                }
                (result, expected_result) => {
                    panic!("actual result {result:?} != expected result {expected_result:?}");
                }
            }
        }
    }

    fn confirm_slot_with_block_markers_common(
        footer_before_alpentick: bool,
        mut genesis_config: GenesisConfig,
    ) -> (
        Blockstore,
        GenesisConfig,
        tempfile::TempDir,
        ReplayVerificationWorkerPool,
    ) {
        let ticks_per_slot = 1;
        genesis_config.ticks_per_slot = ticks_per_slot;

        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let keypair = Arc::new(Keypair::new());

        let header = VersionedBlockMarker::from_block_header(BlockHeaderV1 {
            parent_slot: 0,
            parent_block_id: BlockId::default(),
        });
        let header_component = BlockComponent::new_block_marker(header);

        let block_producer_time_nanos = u64::try_from(
            genesis_config
                .creation_time
                .saturating_mul(1_000_000_000)
                .saturating_add(1),
        )
        .unwrap();
        let footer = VersionedBlockMarker::from_block_footer(BlockFooterV1 {
            bank_hash: Hash::new_from_array([42; 32]),
            block_producer_time_nanos,
            block_user_agent: b"test".to_vec(),
            block_final_cert: None,
            skip_reward_cert: None,
            notar_reward_cert: None,
        });
        let footer_component = BlockComponent::new_block_marker(footer);

        let shredder = Shredder::new(1, 0, 0, 0).unwrap();
        let mut next_shred_index = 0u32;

        let header_shreds: Vec<Shred> = shredder
            .make_merkle_shreds_from_component(
                &keypair,
                &header_component,
                false,
                Hash::default(),
                next_shred_index,
                next_shred_index, // next_code_index
                &mut ProcessShredsStats::default(),
            )
            .into_iter()
            .filter(Shred::is_data)
            .collect();
        next_shred_index = header_shreds.last().unwrap().index() + 1;

        let mut all_shreds = header_shreds;
        let entries = vec![next_entry(&genesis_config.hash(), 1, vec![])];
        if footer_before_alpentick {
            let footer_shreds: Vec<Shred> = shredder
                .make_merkle_shreds_from_component(
                    &keypair,
                    &footer_component,
                    false,
                    Hash::default(),
                    next_shred_index,
                    next_shred_index, // next_code_index
                    &mut ProcessShredsStats::default(),
                )
                .into_iter()
                .filter(Shred::is_data)
                .collect();
            next_shred_index = footer_shreds.last().unwrap().index() + 1;

            let entry_shreds: Vec<Shred> = shredder
                .make_merkle_shreds_from_entries(
                    &keypair,
                    &entries,
                    true, // last in slot
                    Hash::default(),
                    next_shred_index,
                    next_shred_index, // next_code_index
                    &mut ProcessShredsStats::default(),
                )
                .into_iter()
                .filter(Shred::is_data)
                .collect();

            all_shreds.extend(footer_shreds);
            all_shreds.extend(entry_shreds);
        } else {
            let entry_shreds: Vec<Shred> = shredder
                .make_merkle_shreds_from_entries(
                    &keypair,
                    &entries,
                    false,
                    Hash::default(),
                    next_shred_index,
                    next_shred_index, // next_code_index
                    &mut ProcessShredsStats::default(),
                )
                .into_iter()
                .filter(Shred::is_data)
                .collect();
            next_shred_index = entry_shreds.last().unwrap().index() + 1;

            let footer_shreds: Vec<Shred> = shredder
                .make_merkle_shreds_from_component(
                    &keypair,
                    &footer_component,
                    true, // last in slot
                    Hash::default(),
                    next_shred_index,
                    next_shred_index, // next_code_index
                    &mut ProcessShredsStats::default(),
                )
                .into_iter()
                .filter(Shred::is_data)
                .collect();

            all_shreds.extend(entry_shreds);
            all_shreds.extend(footer_shreds);
        }
        blockstore.insert_shreds(all_shreds, true).unwrap();

        let replay_verification_worker_pool = ReplayVerificationWorkerPool::new(NonZeroUsize::MIN);

        (
            blockstore,
            genesis_config,
            ledger_path,
            replay_verification_worker_pool,
        )
    }

    #[test]
    fn test_confirm_slot_block_with_markers_fails_without_alpenglow() {
        let genesis_config = create_tower_genesis_config(100 * LAMPORTS_PER_SOL).genesis_config;
        let (blockstore, genesis_config, _ledger_path, replay_verification_worker_pool) =
            confirm_slot_with_block_markers_common(true, genesis_config);

        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        assert!(
            !bank1
                .feature_set
                .is_active(&agave_feature_set::alpenglow::id())
        );
        let bank1 = bank_forks.write().unwrap().insert(bank1);

        confirm_slot(
            &blockstore,
            &bank1,
            compute_shred_version(&genesis_config.hash(), None),
            &replay_verification_worker_pool,
            &mut ConfirmationTiming::default(),
            &mut ConfirmationProgress::new(bank0.last_blockhash()),
            false,
            None,
            None,
            false,
            &MigrationStatus::default(),
        )
        .unwrap_err();
    }

    #[test]
    fn test_confirm_slot_block_with_markers_succeeds_with_alpenglow() {
        let genesis_config = create_genesis_config(100 * LAMPORTS_PER_SOL).genesis_config;
        let (blockstore, genesis_config, _ledger_path, replay_verification_worker_pool) =
            confirm_slot_with_block_markers_common(true, genesis_config);

        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        // Complete bank0, so that the alpentick is bank1's final tick
        bank0.register_default_tick_for_test();
        bank0.freeze();
        let mut bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        bank1.activate_feature(&agave_feature_set::alpenglow::id());
        assert_eq!(bank1.tick_height() + 1, bank1.max_tick_height());
        assert!(
            bank1
                .feature_set
                .is_active(&agave_feature_set::alpenglow::id())
        );
        let bank1 = bank_forks.write().unwrap().insert(bank1);
        let (entry_notification_sender, entry_notification_receiver) =
            bounded::<EntryNotification>(2);
        let mut progress = ConfirmationProgress::new(bank0.last_blockhash());

        confirm_slot(
            &blockstore,
            &bank1,
            compute_shred_version(&genesis_config.hash(), None),
            &replay_verification_worker_pool,
            &mut ConfirmationTiming::default(),
            &mut progress,
            true,
            Some(&entry_notification_sender),
            None,
            false,
            &MigrationStatus::post_migration_status(),
        )
        .unwrap();

        // The footer and the final tick are only applied once execution completes
        assert!(progress.is_pending_finish());
        assert!(!bank1.is_complete());
        assert_eq!(bank1.expected_bank_hash(), None);

        assert!(bank1.poll_scheduler_session_ending().is_ready());
        finish_slot_replay(&bank1, &mut progress).unwrap();
        assert!(!progress.is_pending_finish());
        assert!(bank1.is_complete());
        assert_eq!(
            bank1.expected_bank_hash(),
            Some(Hash::new_from_array([42; 32]))
        );

        let EntryNotification::BlockFooter {
            slot,
            bank_id,
            block_footer,
        } = entry_notification_receiver.try_recv().unwrap()
        else {
            panic!("expected block footer notification before the alpentick entry");
        };
        assert_eq!(slot, bank1.slot());
        assert_eq!(bank_id, bank1.bank_id());
        let VersionedBlockFooter::V1(block_footer) = *block_footer;
        assert_eq!(block_footer.bank_hash, Hash::new_from_array([42; 32]));
        assert_eq!(
            block_footer.block_producer_time_nanos,
            u64::try_from(
                genesis_config
                    .creation_time
                    .saturating_mul(1_000_000_000)
                    .saturating_add(1),
            )
            .unwrap()
        );
        assert_eq!(block_footer.block_user_agent, b"test");
        assert!(block_footer.block_final_cert.is_none());
        assert!(block_footer.skip_reward_cert.is_none());
        assert!(block_footer.notar_reward_cert.is_none());

        let EntryNotification::Entry {
            slot,
            bank_id,
            index,
            entry,
            starting_transaction_index,
        } = entry_notification_receiver.try_recv().unwrap()
        else {
            panic!("expected alpentick entry notification after the block footer");
        };
        assert_eq!(slot, bank1.slot());
        assert_eq!(bank_id, bank1.bank_id());
        assert_eq!(index, 0);
        assert_eq!(entry.num_transactions, 0);
        assert_eq!(starting_transaction_index, 0);
        assert!(entry_notification_receiver.try_recv().is_err());
    }

    #[test]
    fn test_confirm_slot_rejects_alpentick_before_footer() {
        let genesis_config = create_genesis_config(100 * LAMPORTS_PER_SOL).genesis_config;
        let (blockstore, genesis_config, _ledger_path, replay_verification_worker_pool) =
            confirm_slot_with_block_markers_common(false, genesis_config);

        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let mut bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        bank1.activate_feature(&agave_feature_set::alpenglow::id());
        let bank1 = bank_forks.write().unwrap().insert(bank1);

        let result = confirm_slot(
            &blockstore,
            &bank1,
            compute_shred_version(&genesis_config.hash(), None),
            &replay_verification_worker_pool,
            &mut ConfirmationTiming::default(),
            &mut ConfirmationProgress::new(bank0.last_blockhash()),
            true,
            None,
            None,
            false,
            &MigrationStatus::post_migration_status(),
        );
        assert_matches!(
            result,
            Err(BlockstoreProcessorError::BlockComponentProcessor(
                BlockComponentProcessorError::InvalidAlpentickPosition
            ))
        );
    }

    #[test]
    fn test_check_chained_block_id() {
        use crate::shred::{ProcessShredsStats, Shred, Shredder};

        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(
            Blockstore::open(ledger_path.path())
                .expect("Expected to be able to open database ledger"),
        );

        // Helper to create and insert data shreds for a slot with a specific
        // chained merkle root.
        let insert_shreds_with_chained_merkle_root =
            |slot: Slot, parent: Slot, chained_merkle_root: Hash| {
                let entries = create_ticks(8, 1, Hash::new_unique());
                let shreds: Vec<Shred> = Shredder::new(slot, parent, 0, 0)
                    .unwrap()
                    .make_merkle_shreds_from_entries(
                        &Keypair::new(),
                        &entries,
                        true,
                        chained_merkle_root,
                        0,
                        0,
                        &mut ProcessShredsStats::default(),
                    )
                    .into_iter()
                    .filter(Shred::is_data)
                    .collect();
                blockstore.insert_shreds(shreds, true).unwrap();
            };

        // Create a genesis bank (slot 0) with all features active.
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let (parent_bank, _bank_forks) =
            Bank::new_for_tests(&genesis_config).wrap_with_bank_forks_for_tests();

        // Insert parent shreds at slot 0 so get_block_merkle_root returns the
        // parent's block ID.
        insert_shreds_with_chained_merkle_root(0, 0, Hash::new_unique());
        let parent_block_id = blockstore
            .get_last_shred_merkle_root(0)
            .unwrap()
            .expect("parent should have a merkle root");

        // Case 1: No shreds for child slot — should return Unavailable
        let child_bank = Bank::new_from_parent(parent_bank.clone(), SlotLeader::default(), 10);
        assert!(matches!(
            check_chained_block_id(&blockstore, &child_bank, &MigrationStatus::default()),
            ChainedBlockIdCheck::Unavailable
        ));

        // Case 2: Chained merkle root matches parent block ID — should return
        // Pass
        insert_shreds_with_chained_merkle_root(11, 0, parent_block_id);
        let child_bank = Bank::new_from_parent(parent_bank.clone(), SlotLeader::default(), 11);
        assert!(matches!(
            check_chained_block_id(&blockstore, &child_bank, &MigrationStatus::default()),
            ChainedBlockIdCheck::Pass
        ));

        // Case 3: Chained merkle root does NOT match parent block ID — should
        // return Mismatch
        insert_shreds_with_chained_merkle_root(12, 0, Hash::new_unique());
        let child_bank = Bank::new_from_parent(parent_bank.clone(), SlotLeader::default(), 12);
        assert!(matches!(
            check_chained_block_id(&blockstore, &child_bank, &MigrationStatus::default()),
            ChainedBlockIdCheck::Mismatch
        ));

        // Case 4: UpdateParent metadata does not bypass Tower validation.
        insert_shreds_with_chained_merkle_root(16, 0, Hash::new_unique());
        let mut meta = blockstore.meta(16).unwrap().unwrap();
        meta.replay_fec_set_index = 32;
        blockstore.put_meta(16, &meta).unwrap();
        let child_bank = Bank::new_from_parent(parent_bank.clone(), SlotLeader::default(), 16);
        assert!(matches!(
            check_chained_block_id(&blockstore, &child_bank, &MigrationStatus::default()),
            ChainedBlockIdCheck::Mismatch
        ));

        // Case 5: When alpenglow is active, SIMD-0340 is skipped
        assert!(matches!(
            check_chained_block_id(
                &blockstore,
                &child_bank,
                &MigrationStatus::post_migration_status()
            ),
            ChainedBlockIdCheck::Inactive
        ));

        // Case 6: Parent has no shreds (get_block_merkle_root returns Err) —
        // should return Pass regardless of chained merkle root.
        let no_shreds_parent_bank = Arc::new(Bank::new_from_parent(
            parent_bank,
            SlotLeader::default(),
            20,
        ));
        insert_shreds_with_chained_merkle_root(21, 20, Hash::new_unique());
        let child_bank = Bank::new_from_parent(no_shreds_parent_bank, SlotLeader::default(), 21);
        assert!(matches!(
            check_chained_block_id(&blockstore, &child_bank, &MigrationStatus::default()),
            ChainedBlockIdCheck::Pass
        ));
    }

    #[test]
    fn test_cleanup_alpenglow_genesis_cleans_pending_slots() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&bank0);

        let mut genesis_meta = SlotMeta::new(0, None);
        genesis_meta.next_slots = smallvec::smallvec![1, 2];
        blockstore.put_meta(0, &genesis_meta).unwrap();

        for slot in [1, 2] {
            let mut meta = SlotMeta::new(slot, Some(0));
            meta.consumed = 1;
            meta.received = 1;
            meta.last_index = Some(0);
            blockstore.put_meta(slot, &meta).unwrap();
            blockstore.set_dead_slot(slot).unwrap();
        }

        let owner = Pubkey::new_unique();
        let first_alpenglow_key = Pubkey::new_unique();
        let pending_key = Pubkey::new_unique();

        let first_alpenglow_bank = Arc::new(Bank::new_from_parent(
            bank0.clone(),
            SlotLeader::default(),
            1,
        ));
        first_alpenglow_bank
            .store_account(&first_alpenglow_key, &AccountSharedData::empty(1, &owner));
        assert!(
            first_alpenglow_bank
                .get_account(&first_alpenglow_key)
                .is_some()
        );
        let first_alpenglow_bank =
            BankWithScheduler::new_without_scheduler(first_alpenglow_bank.clone());

        let pending_bank = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 2);
        pending_bank.store_account(&pending_key, &AccountSharedData::empty(1, &owner));
        assert!(pending_bank.get_account(&pending_key).is_some());

        let pending_meta = blockstore.meta(2).unwrap().unwrap();
        let mut pending_slots = vec![(pending_meta, pending_bank, bank0.last_blockhash())];

        cleanup_and_populate_pending_from_alpenglow_genesis(
            &first_alpenglow_bank,
            0,
            &bank_forks,
            &blockstore,
            &leader_schedule_cache,
            &mut pending_slots,
            &ProcessOptions::default(),
            None,
            &MigrationStatus::post_migration_status(),
        )
        .unwrap();

        assert!(!blockstore.is_dead(1));
        assert!(!blockstore.is_dead(2));

        let queued_slots: BTreeSet<_> = pending_slots
            .iter()
            .map(|(_, bank, _)| bank.slot())
            .collect();
        assert_eq!(queued_slots, BTreeSet::from([1, 2]));
        for (_, bank, _) in &pending_slots {
            assert!(bank.get_account(&first_alpenglow_key).is_none());
            assert!(bank.get_account(&pending_key).is_none());
        }
    }

    #[test]
    fn test_failed_startup_slot_announced_dead() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);

        let mut genesis_meta = SlotMeta::new(0, None);
        genesis_meta.next_slots = smallvec::smallvec![1, 2];
        blockstore.put_meta(0, &genesis_meta).unwrap();
        for slot in [1, 2] {
            let mut meta = SlotMeta::new(slot, Some(0));
            meta.consumed = 1;
            meta.received = 1;
            meta.last_index = Some(0);
            blockstore.put_meta(slot, &meta).unwrap();
        }

        let new_bank = |bank_forks: &RwLock<BankForks>, slot| {
            let bank0 = bank_forks.read().unwrap().get(0).unwrap();
            Bank::new_from_parent(bank0, SlotLeader::default(), slot)
        };
        let dead = |events: &[StartupReplayEvent]| -> Vec<(Slot, solana_runtime::bank::BankId)> {
            events
                .iter()
                .map(|event| match event {
                    StartupReplayEvent::Dead { slot, bank_id } => (*slot, *bank_id),
                    _ => panic!("unexpected {event:?}"),
                })
                .collect()
        };

        // Interrupted for the Alpenglow transition: the TowerBFT bank is announced
        // dead, then its slot is queued again under a new bank id, without marking
        // it dead in the blockstore. Replay continues despite abort_on_invalid_block.
        {
            let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
            let bank0 = bank_forks.read().unwrap().get(0).unwrap();
            let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&bank0);
            let migration_status = ready_to_enable_migration_status(Block {
                slot: 0,
                block_id: BlockId::new_unique(),
            });
            let mut opts = ProcessOptions {
                abort_on_invalid_block: true,
                ..ProcessOptions::default()
            };
            let events = record_startup_replay_events(&mut opts);
            // Build the bank before taking the write lock: new_bank reads bank_forks.
            let tower_bank = new_bank(&bank_forks, 1);
            let tower_bank = bank_forks.write().unwrap().insert(tower_bank);
            let mut pending_slots = vec![(
                blockstore.meta(2).unwrap().unwrap(),
                new_bank(&bank_forks, 2),
                bank0.last_blockhash(),
            )];

            handle_failed_startup_slot(
                &tower_bank,
                BlockstoreProcessorError::BlockComponentProcessor(
                    BlockComponentProcessorError::AlpenglowMigrationTransition,
                ),
                &bank_forks,
                &blockstore,
                &leader_schedule_cache,
                &mut pending_slots,
                &opts,
                None,
                &migration_status,
            )
            .unwrap();

            assert_eq!(
                dead(&events.lock().unwrap()),
                vec![(1, tower_bank.bank_id())]
            );
            assert!(migration_status.is_alpenglow_enabled());
            assert!(bank_forks.read().unwrap().get(1).is_none());
            assert!(!blockstore.is_dead(1));
            let requeued: Vec<_> = pending_slots
                .iter()
                .map(|(_, bank, _)| bank)
                .filter(|bank| bank.slot() == 1)
                .collect();
            assert_eq!(requeued.len(), 1);
            assert_ne!(requeued[0].bank_id(), tower_bank.bank_id());
        }

        // An invalid block is announced dead and removed, and with
        // abort_on_invalid_block replay stops with its error.
        {
            let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
            let bank0 = bank_forks.read().unwrap().get(0).unwrap();
            let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&bank0);
            let mut opts = ProcessOptions {
                abort_on_invalid_block: true,
                ..ProcessOptions::default()
            };
            let events = record_startup_replay_events(&mut opts);
            let bank = new_bank(&bank_forks, 1);
            let bank = bank_forks.write().unwrap().insert(bank);

            assert_matches!(
                handle_failed_startup_slot(
                    &bank,
                    BlockstoreProcessorError::InvalidBlock(BlockError::InvalidEntryHash),
                    &bank_forks,
                    &blockstore,
                    &leader_schedule_cache,
                    &mut vec![],
                    &opts,
                    None,
                    &MigrationStatus::default(),
                ),
                Err(BlockstoreProcessorError::InvalidBlock(
                    BlockError::InvalidEntryHash
                ))
            );
            assert_eq!(dead(&events.lock().unwrap()), vec![(1, bank.bank_id())]);
            assert!(bank_forks.read().unwrap().get(1).is_none());
        }
    }

    #[test]
    fn test_process_next_slots_purges_partial_update_parent_slot() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&bank0);

        let slot = 1;
        let mut parent_meta = SlotMeta::new(0, None);
        parent_meta.next_slots = smallvec::smallvec![slot];
        let mut meta = SlotMeta::new(slot, Some(0));
        meta.replay_fec_set_index = 32;
        assert!(!meta.is_full());
        blockstore.put_meta(slot, &meta).unwrap();

        let (sender, receiver) = bounded(1);
        let transaction_status_sender = TransactionStatusSender {
            sender,
            dependency_tracker: None,
        };
        let purge_responder = thread::spawn(move || {
            let TransactionStatusMessage::PurgeTransactionHistory {
                slot: purged_slot,
                source,
                purge_input,
                done_sender,
                ..
            } = receiver.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected transaction-history purge");
            };
            assert_eq!(purged_slot, slot);
            assert_eq!(source, TransactionHistoryPurgeSource::StartupReplay);
            assert!(matches!(
                purge_input,
                TransactionHistoryPurgeInput::ReplayStage
            ));
            done_sender.unwrap().send(()).unwrap();
        });

        let mut pending_slots = Vec::new();
        process_next_slots(
            &bank0,
            &parent_meta,
            &blockstore,
            &leader_schedule_cache,
            &mut pending_slots,
            &ProcessOptions::default(),
            Some(&transaction_status_sender),
            &MigrationStatus::post_migration_status(),
        )
        .unwrap();

        purge_responder.join().unwrap();
        assert!(pending_slots.is_empty());
    }

    #[test]
    fn test_startup_parent_id_check() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let parent_bank = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let parent_block_id = BlockId::new_unique();
        parent_bank.set_block_id(Some(parent_block_id));

        let leader_schedule_cache = LeaderScheduleCache::new_from_bank(&parent_bank);
        let mut parent_meta = SlotMeta::new(1, Some(0));
        parent_meta.next_slots = smallvec::smallvec![2, 3];

        for (slot, block_id) in [(2, BlockId::new_unique()), (3, parent_block_id)] {
            let mut meta = SlotMeta::new(slot, Some(1));
            meta.consumed = 1;
            meta.received = 1;
            meta.last_index = Some(0);
            meta.parent_block_id = block_id.to_hash();
            meta.replay_fec_set_index = 32;
            blockstore.put_meta(slot, &meta).unwrap();
        }

        let mut pending_slots = Vec::new();
        process_next_slots(
            &parent_bank,
            &parent_meta,
            &blockstore,
            &leader_schedule_cache,
            &mut pending_slots,
            &ProcessOptions::default(),
            None,
            &MigrationStatus::post_migration_status(),
        )
        .unwrap();

        assert_eq!(pending_slots.len(), 1);
        assert_eq!(pending_slots[0].1.slot(), 3);

        pending_slots.clear();
        process_next_slots(
            &parent_bank,
            &parent_meta,
            &blockstore,
            &leader_schedule_cache,
            &mut pending_slots,
            &ProcessOptions {
                skip_inter_slot_verification: true,
                ..ProcessOptions::default()
            },
            None,
            &MigrationStatus::post_migration_status(),
        )
        .unwrap();

        assert_eq!(
            pending_slots
                .iter()
                .map(|(_, bank, _)| bank.slot())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([2, 3])
        );
    }

    #[test]
    fn test_validate_entry_transactions_ok() {
        let payer = Keypair::new();
        let hash = Hash::new_unique();
        let txs = vec![
            ReplayTransaction::from(system_transaction::transfer(
                &payer,
                &Pubkey::new_unique(),
                1,
                hash,
            )),
            ReplayTransaction::from(system_transaction::transfer(
                &payer,
                &Pubkey::new_unique(),
                1,
                hash,
            )),
        ];
        assert_eq!(
            validate_entry_transactions(
                &txs,
                TransactionAccountLockLimits {
                    legacy: 10,
                    v0: 10,
                    v1: 10
                }
            ),
            Ok(())
        );
    }

    #[test]
    fn test_validate_entry_transactions_too_many_locks() {
        let txs = vec![ReplayTransaction::from(system_transaction::transfer(
            &Keypair::new(),
            &Pubkey::new_unique(),
            1,
            Hash::new_unique(),
        ))];
        // transfer touches >1 account; limit of 1 must reject
        assert_eq!(
            validate_entry_transactions(
                &txs,
                TransactionAccountLockLimits {
                    legacy: 1,
                    v0: 1,
                    v1: 1
                }
            ),
            Err(TransactionError::TooManyAccountLocks)
        );
    }

    fn create_genesis_config_with_buffers(buffers: &[Pubkey]) -> GenesisConfigInfo {
        let elf = include_bytes!("../../programs/bpf_loader/test_elfs/out/sbpfv3_return_ok.so");
        let mut info = create_genesis_config_with_tower_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            50,
        );
        info.genesis_config.rent = GenesisConfig::default().rent;
        let space = UpgradeableLoaderState::size_of_buffer(elf.len());
        for buffer in buffers {
            let mut account = AccountSharedData::new_data_with_space(
                info.genesis_config.rent.minimum_balance(space),
                &UpgradeableLoaderState::Buffer {
                    authority_address: Some(info.mint_keypair.pubkey()),
                },
                space,
                &bpf_loader_upgradeable::id(),
            )
            .unwrap();
            account.data_as_mut_slice()[UpgradeableLoaderState::size_of_buffer_metadata()..]
                .copy_from_slice(elf);
            info.genesis_config.add_account(*buffer, account);
        }
        info
    }

    fn invoke_transaction(payer: &Keypair, program: &Pubkey, blockhash: Hash) -> Transaction {
        let instruction = Instruction::new_with_bytes(*program, &[], vec![]);
        Transaction::new(
            &[payer],
            Message::new(&[instruction], Some(&payer.pubkey())),
            blockhash,
        )
    }

    // Like `fill_blockstore_slot_with_ticks`, but the slot leads with
    // `transactions`.
    fn fill_blockstore_slot_with_transactions(
        blockstore: &Blockstore,
        genesis_config: &GenesisConfig,
        slot: Slot,
        parent_slot: Slot,
        mut last_entry_hash: Hash,
        transactions: Vec<Transaction>,
    ) -> Hash {
        let hashes_per_tick = genesis_config.poh_config.hashes_per_tick.unwrap_or(0);
        let mut entries: Vec<_> = transactions
            .into_iter()
            .map(|tx| next_entry_mut(&mut last_entry_hash, 1, vec![tx]))
            .collect();
        let remaining_hashes = hashes_per_tick.saturating_sub(entries.len() as u64);
        entries.push(next_entry_mut(
            &mut last_entry_hash,
            remaining_hashes,
            vec![],
        ));
        let num_ticks = (slot - parent_slot) * genesis_config.ticks_per_slot;
        entries.extend(create_ticks(
            num_ticks - 1,
            hashes_per_tick,
            last_entry_hash,
        ));
        let last_entry_hash = entries.last().unwrap().hash;
        blockstore
            .write_entries(
                slot,
                0,
                0,
                genesis_config.ticks_per_slot,
                Some(parent_slot),
                true,
                &Arc::new(Keypair::new()),
                entries,
                0,
            )
            .unwrap();
        last_entry_hash
    }

    #[test]
    fn test_startup_replay_retains_rooted_deployment() {
        // Fork graph created for the test
        //
        //     0 - 1 - 2
        //         ^   ^
        //         |   invokes the program
        //         deploys the program
        //
        // The deployment is on the rooted chain, so replaying up to root 2
        // leaves it loaded in the cache.
        agave_logger::setup();

        let buffer = Pubkey::new_unique();
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair: payer,
            ..
        } = create_genesis_config_with_buffers(&[buffer]);
        let (ledger_path, last_entry_hash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let blockhash = genesis_config.hash();

        let program = Keypair::new();
        let last_entry_hash = fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            1,
            0,
            last_entry_hash,
            vec![deploy_transaction(
                &payer,
                &program,
                &buffer,
                &genesis_config.rent,
                blockhash,
            )],
        );
        fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            2,
            1,
            last_entry_hash,
            vec![invoke_transaction(&payer, &program.pubkey(), blockhash)],
        );
        blockstore.set_roots([0, 1, 2].iter()).unwrap();

        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(bank_forks.root(), 2);
        let root_bank = bank_forks.root_bank();
        assert_cache_contents(
            &root_bank,
            &program.pubkey(),
            &[ExpectedEntry {
                entry_type: CacheEntryType::Loaded,
                deployment_slot: 1,
                environment: &current_env(&root_bank),
            }],
        );
    }

    #[test]
    fn test_startup_replay_prunes_abandoned_fork_deployment() {
        // Fork graph created for the test
        //
        //     0 - 1 - 4 - 5    <- rooted
        //          \
        //           2 - 3      <- abandoned
        //
        // Each program is deployed in one slot and invoked in a child slot,
        // which loads it into the cache. `rooted` and `winning` live on the
        // rooted chain, `abandoned` on the fork that loses.
        agave_logger::setup();

        let buffers = [
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        ];
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair: payer,
            ..
        } = create_genesis_config_with_buffers(&buffers);
        let (ledger_path, last_entry_hash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let blockhash = genesis_config.hash();

        let rooted = Keypair::new();
        let abandoned = Keypair::new();
        let winning = Keypair::new();

        // Slot 1: deploy `rooted`.
        let after_1 = fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            1,
            0,
            last_entry_hash,
            vec![deploy_transaction(
                &payer,
                &rooted,
                &buffers[0],
                &genesis_config.rent,
                blockhash,
            )],
        );
        // Slot 2: fork off 1 and deploy `abandoned`.
        let after_2 = fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            2,
            1,
            after_1,
            vec![deploy_transaction(
                &payer,
                &abandoned,
                &buffers[1],
                &genesis_config.rent,
                blockhash,
            )],
        );
        // Slot 3: invoke `abandoned`, loading it at deployment slot 2.
        fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            3,
            2,
            after_2,
            vec![invoke_transaction(&payer, &abandoned.pubkey(), blockhash)],
        );
        // Slot 4: back on 1, invoke `rooted` and deploy `winning`.
        let after_4 = fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            4,
            1,
            after_1,
            vec![
                invoke_transaction(&payer, &rooted.pubkey(), blockhash),
                deploy_transaction(
                    &payer,
                    &winning,
                    &buffers[2],
                    &genesis_config.rent,
                    blockhash,
                ),
            ],
        );
        // Slot 5: invoke `winning`.
        fill_blockstore_slot_with_transactions(
            &blockstore,
            &genesis_config,
            5,
            4,
            after_4,
            vec![invoke_transaction(&payer, &winning.pubkey(), blockhash)],
        );
        blockstore.set_roots([0, 1, 4, 5].iter()).unwrap();

        // Startup replays the lowest pending slot first. After root 1, slots 2
        // and 3 replay before 4, so `abandoned` is loaded into the cache by the
        // time 4 becomes the root. Rooting 4 drops the 2 - 3 fork and prunes
        // its deployment from the cache.
        let opts = ProcessOptions {
            run_verification: true,
            ..ProcessOptions::default()
        };
        let (bank_forks, ..) = test_process_blockstore(&genesis_config, &blockstore, &opts);
        let bank_forks = bank_forks.read().unwrap();

        assert_eq!(bank_forks.root(), 5);
        let root_bank = bank_forks.root_bank();
        let env = current_env(&root_bank);

        // The deployments on the rooted chain are still loaded.
        for (program, deployment_slot) in [(&rooted, 1), (&winning, 4)] {
            assert_cache_contents(
                &root_bank,
                &program.pubkey(),
                &[ExpectedEntry {
                    entry_type: CacheEntryType::Loaded,
                    deployment_slot,
                    environment: &env,
                }],
            );
        }

        // The deployment on the abandoned fork is gone.
        assert_cache_contents(&root_bank, &abandoned.pubkey(), &[]);
    }
}
