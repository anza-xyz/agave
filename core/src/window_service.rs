//! `window_service` handles the data plane incoming shreds, storing them in
//!   blockstore and retransmitting where required
//!

use {
    crate::{
        completed_data_sets_service::CompletedDataSetsSender,
        repair::{
            block_id_repair_service::{BlockIdRepairChannels, BlockIdRepairService},
            repair_service::{
                OutstandingShredRepairs, RepairInfo, RepairService, RepairServiceChannels,
            },
        },
        result::{Error, Result},
    },
    crossbeam_channel::{Receiver, RecvTimeoutError, TrySendError},
    solana_clock::Slot,
    solana_ledger::{
        blockstore::{
            Blockstore, BlockstoreInsertionMetrics, RecoveredShredBatch, ShredRecoveryTask,
        },
        blockstore_db::{DBPinnableSlice, WriteBatch},
        shred::filter::{RetransmitSender, ShredFilterContext, ShredRecoveryContext},
        sigverify_shreds::VerifiedShred,
    },
    solana_measure::measure::Measure,
    solana_net_utils::PinnedXdpSender,
    solana_runtime::bank_forks::SharableBanks,
    solana_streamer::{evicting_sender::EvictingSender, streamer::ChannelSend},
    std::{
        net::UdpSocket,
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, Builder, JoinHandle},
        time::{Duration, Instant},
    },
};

#[derive(Default)]
struct WindowServiceMetrics {
    run_insert_count: u64,
    num_repairs: usize,
    num_shreds_received: usize,
    shred_receiver_elapsed_us: u64,
    num_errors: u64,
    num_errors_blockstore: u64,
    num_errors_cross_beam_recv_timeout: u64,
    num_errors_other: u64,
    num_errors_try_crossbeam_send: u64,
    num_recovery_candidates: usize,
    num_recovery_candidates_dropped: usize,
}

#[derive(Default)]
struct WindowRecoveryMetrics {
    shred_recovery_elapsed_us: u64,
    num_recovery_tasks: usize,
    num_recovered_batches: usize,
    num_recovered_batches_dropped: usize,
    num_recovery_tasks_failed: usize,
    recovery_queue_depth_max: usize,
}

impl WindowServiceMetrics {
    const NAME: &str = "recv-window-insert-shreds";

    fn report_metrics(&self) {
        datapoint_info!(
            Self::NAME,
            ("run_insert_count", self.run_insert_count as i64, i64),
            ("num_repairs", self.num_repairs, i64),
            ("num_shreds_received", self.num_shreds_received, i64),
            (
                "shred_receiver_elapsed_us",
                self.shred_receiver_elapsed_us as i64,
                i64
            ),
            ("num_errors", self.num_errors, i64),
            ("num_errors_blockstore", self.num_errors_blockstore, i64),
            ("num_errors_other", self.num_errors_other, i64),
            (
                "num_errors_try_crossbeam_send",
                self.num_errors_try_crossbeam_send,
                i64
            ),
            (
                "num_errors_cross_beam_recv_timeout",
                self.num_errors_cross_beam_recv_timeout,
                i64
            ),
            ("num_recovery_candidates", self.num_recovery_candidates, i64),
            (
                "num_recovery_candidates_dropped",
                self.num_recovery_candidates_dropped,
                i64
            ),
        );
    }

    fn record_error(&mut self, err: &Error) {
        self.num_errors += 1;
        match err {
            Error::TrySend => self.num_errors_try_crossbeam_send += 1,
            Error::RecvTimeout(_) => self.num_errors_cross_beam_recv_timeout += 1,
            Error::Blockstore(err) => {
                self.num_errors_blockstore += 1;
                error!("blockstore error: {err}");
            }
            _ => self.num_errors_other += 1,
        }
    }
}

impl WindowRecoveryMetrics {
    const NAME: &str = "recv-window-recovery-shreds";

    fn record_task_batch(&mut self, num_tasks: usize, queue_depth: usize) {
        self.num_recovery_tasks += num_tasks;
        self.recovery_queue_depth_max = self.recovery_queue_depth_max.max(queue_depth);
    }

    fn report_metrics(&self) {
        datapoint_info!(
            Self::NAME,
            (
                "shred_recovery_elapsed_us",
                self.shred_recovery_elapsed_us,
                i64
            ),
            ("num_recovery_tasks", self.num_recovery_tasks, i64),
            ("num_recovered_batches", self.num_recovered_batches, i64),
            (
                "num_recovered_batches_dropped",
                self.num_recovered_batches_dropped,
                i64
            ),
            (
                "num_recovery_tasks_failed",
                self.num_recovery_tasks_failed,
                i64
            ),
            (
                "recovery_queue_depth_max",
                self.recovery_queue_depth_max,
                i64
            ),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_insert<'db>(
    verified_receiver: &Receiver<Vec<VerifiedShred>>,
    recovery_sender: &EvictingSender<Vec<ShredRecoveryTask>>,
    retransmit_sender: &RetransmitSender,
    stricter_shred_validation_from: Option<Slot>,
    blockstore: &'db Blockstore,
    pinnable_slice: &mut DBPinnableSlice<'db>,
    write_batch: &mut WriteBatch,
    metrics: &mut BlockstoreInsertionMetrics,
    ws_metrics: &mut WindowServiceMetrics,
    completed_data_sets_sender: Option<&CompletedDataSetsSender>,
) -> Result<()> {
    const RECV_TIMEOUT: Duration = Duration::from_millis(200);
    let mut shred_receiver_elapsed = Measure::start("shred_receiver_elapsed");
    let mut shreds = verified_receiver.recv_timeout(RECV_TIMEOUT)?;
    shreds.extend(verified_receiver.try_iter().flatten());
    shred_receiver_elapsed.stop();
    ws_metrics.shred_receiver_elapsed_us += shred_receiver_elapsed.as_us();
    ws_metrics.run_insert_count += 1;
    ws_metrics.num_repairs += shreds
        .iter()
        .filter(|verified_shred| verified_shred.is_repaired)
        .count();
    ws_metrics.num_shreds_received += shreds.len();
    let (completed_data_sets, recovery_tasks) = blockstore.insert_shreds_with_recovered(
        shreds.into_iter().map(
            |VerifiedShred {
                 shred,
                 is_repaired,
                 location,
                 merkle_root,
             }| (shred, is_repaired, location, Some(merkle_root)),
        ),
        &mut [],
        retransmit_sender,
        stricter_shred_validation_from,
        pinnable_slice,
        write_batch,
        metrics,
    )?;

    ws_metrics.num_recovery_candidates += recovery_tasks.len();
    if !recovery_tasks.is_empty() {
        match recovery_sender.try_send(recovery_tasks) {
            Ok(()) => {}
            Err(TrySendError::Full(candidates)) => {
                ws_metrics.num_recovery_candidates_dropped += candidates.len();
            }
            Err(TrySendError::Disconnected(_)) => return Err(Error::TrySend),
        }
    }

    if let Some(sender) = completed_data_sets_sender {
        sender.try_send(completed_data_sets)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_recovery<'db>(
    recovery_receiver: &Receiver<Vec<ShredRecoveryTask>>,
    retransmit_sender: &RetransmitSender,
    blockstore: &'db Blockstore,
    shred_recovery_context: &mut ShredRecoveryContext,
    recovered_batch_scratch: &mut Vec<RecoveredShredBatch>,
    pinnable_slice: &mut DBPinnableSlice<'db>,
    write_batch: &mut WriteBatch,
    metrics: &mut BlockstoreInsertionMetrics,
    recovery_metrics: &mut WindowRecoveryMetrics,
    completed_data_sets_sender: Option<&CompletedDataSetsSender>,
) -> Result<()> {
    const RECV_TIMEOUT: Duration = Duration::from_millis(200);
    let mut recovery_tasks = recovery_receiver.recv_timeout(RECV_TIMEOUT)?;
    let queue_depth = recovery_receiver.len();
    for tasks in recovery_receiver.try_iter().take(queue_depth) {
        recovery_tasks.extend(tasks);
    }
    recovery_metrics.record_task_batch(recovery_tasks.len(), queue_depth);
    if queue_depth > 0 {
        // Stable sorting after reversing keeps the newest snapshot of each FEC
        // set, including when a block switch replaced its shreds while queued.
        recovery_tasks.reverse();
        recovery_tasks.sort_by_key(ShredRecoveryTask::erasure_set);
        recovery_tasks.dedup_by(|older, newer| {
            if older.erasure_set() != newer.erasure_set() {
                return false;
            }
            newer.merge_check_requirement(older);
            true
        });
    }
    let mut next_recovered_batch = 0;
    let mut recovery_elapsed = Measure::start("Shred recovery");
    for task in recovery_tasks {
        let erasure_set = task.erasure_set();
        if !task.must_check_completed_set()
            && blockstore.is_erasure_set_complete(erasure_set, pinnable_slice)?
        {
            continue;
        }
        // Successful batches occupy a compact prefix of the scratch buffer. A
        // failed recovery leaves the index unchanged, so the next task reuses
        // the same allocation.
        if next_recovered_batch == recovered_batch_scratch.len() {
            recovered_batch_scratch.push(RecoveredShredBatch::new(erasure_set));
        }
        if blockstore.recover_shreds_from_task(
            task,
            shred_recovery_context,
            &mut recovered_batch_scratch[next_recovered_batch],
        ) {
            next_recovered_batch += 1;
            recovery_metrics.num_recovered_batches += 1;
        } else {
            recovery_metrics.num_recovery_tasks_failed += 1;
        }
    }
    recovery_elapsed.stop();
    recovery_metrics.shred_recovery_elapsed_us += recovery_elapsed.as_us();

    let recovered_batches = &mut recovered_batch_scratch[..next_recovered_batch];
    if recovered_batches.is_empty() {
        return Ok(());
    }
    let (completed_data_sets, _) = blockstore.insert_shreds_with_recovered(
        std::iter::empty(),
        recovered_batches,
        retransmit_sender,
        shred_recovery_context.stricter_shred_validation_from(),
        pinnable_slice,
        write_batch,
        metrics,
    )?;
    if !completed_data_sets.is_empty()
        && let Some(sender) = completed_data_sets_sender
    {
        sender.try_send(completed_data_sets)?;
    }
    Ok(())
}

pub struct WindowServiceChannels {
    pub verified_receiver: Receiver<Vec<VerifiedShred>>,
    pub retransmit_sender: RetransmitSender,
    pub completed_data_sets_sender: Option<CompletedDataSetsSender>,
    pub repair_service_channels: RepairServiceChannels,
    pub block_id_repair_channels: BlockIdRepairChannels,
}

impl WindowServiceChannels {
    pub fn new(
        verified_receiver: Receiver<Vec<VerifiedShred>>,
        retransmit_sender: RetransmitSender,
        completed_data_sets_sender: Option<CompletedDataSetsSender>,
        repair_service_channels: RepairServiceChannels,
        block_id_repair_channels: BlockIdRepairChannels,
    ) -> Self {
        Self {
            verified_receiver,
            retransmit_sender,
            completed_data_sets_sender,
            repair_service_channels,
            block_id_repair_channels,
        }
    }
}

pub(crate) struct WindowService {
    t_insert: JoinHandle<()>,
    t_recovery: JoinHandle<()>,
    repair_service: RepairService,
    block_id_repair_service: BlockIdRepairService,
}

impl WindowService {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        blockstore: Arc<Blockstore>,
        repair_socket: Arc<UdpSocket>,
        block_id_repair_socket: Arc<UdpSocket>,
        exit: Arc<AtomicBool>,
        repair_info: RepairInfo,
        window_service_channels: WindowServiceChannels,
        shred_version: u16,
        outstanding_repair_requests: Arc<RwLock<OutstandingShredRepairs>>,
        repair_xdp_sender: Option<PinnedXdpSender>,
    ) -> WindowService {
        let bank_forks = repair_info.bank_forks.clone();

        let WindowServiceChannels {
            verified_receiver,
            retransmit_sender,
            completed_data_sets_sender,
            repair_service_channels,
            block_id_repair_channels,
        } = window_service_channels;

        let repair_service = RepairService::new(
            blockstore.clone(),
            exit.clone(),
            repair_socket.clone(),
            repair_info.clone(),
            outstanding_repair_requests.clone(),
            repair_service_channels,
            repair_xdp_sender,
        );

        let block_id_repair_service = BlockIdRepairService::new(
            exit.clone(),
            blockstore.clone(),
            block_id_repair_socket,
            repair_socket,
            block_id_repair_channels,
            repair_info,
            outstanding_repair_requests,
        );

        const RECOVERY_CHANNEL_CAPACITY: usize = 64;
        let (recovery_sender, recovery_receiver) =
            EvictingSender::new_bounded(RECOVERY_CHANNEL_CAPACITY);
        let sharable_banks = bank_forks.read().unwrap().sharable_banks();
        let t_recovery = Self::start_window_recovery_thread(
            exit.clone(),
            blockstore.clone(),
            sharable_banks.clone(),
            shred_version,
            recovery_receiver,
            completed_data_sets_sender.clone(),
            retransmit_sender.clone(),
        );
        let t_insert = Self::start_window_insert_thread(
            exit,
            blockstore,
            sharable_banks,
            shred_version,
            verified_receiver,
            recovery_sender,
            retransmit_sender,
            completed_data_sets_sender,
        );

        WindowService {
            t_insert,
            t_recovery,
            repair_service,
            block_id_repair_service,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_window_insert_thread(
        exit: Arc<AtomicBool>,
        blockstore: Arc<Blockstore>,
        sharable_banks: SharableBanks,
        shred_version: u16,
        verified_receiver: Receiver<Vec<VerifiedShred>>,
        recovery_sender: EvictingSender<Vec<ShredRecoveryTask>>,
        retransmit_sender: RetransmitSender,
        completed_data_sets_sender: Option<CompletedDataSetsSender>,
    ) -> JoinHandle<()> {
        Builder::new()
            .name("solWinInsert".to_string())
            .spawn(move || {
                const METRICS_REPORTING_INTERVAL: Duration = Duration::from_secs(2);
                let mut metrics = BlockstoreInsertionMetrics::default();
                let mut ws_metrics = WindowServiceMetrics::default();
                let mut last_print = Instant::now();
                let mut pinnable_slice = blockstore.new_pinnable_slice();
                let mut write_batch = blockstore.get_write_batch();
                let mut filter_context =
                    ShredFilterContext::new(sharable_banks.root(), shred_version);

                while !exit.load(Ordering::Relaxed) {
                    filter_context.maybe_update(sharable_banks.root());
                    if let Err(e) = run_insert(
                        &verified_receiver,
                        &recovery_sender,
                        &retransmit_sender,
                        filter_context.stricter_shred_validation_from(),
                        &blockstore,
                        &mut pinnable_slice,
                        &mut write_batch,
                        &mut metrics,
                        &mut ws_metrics,
                        completed_data_sets_sender.as_ref(),
                    ) {
                        ws_metrics.record_error(&e);
                        if Self::should_exit_on_error(e) {
                            break;
                        }
                    }

                    if last_print.elapsed() > METRICS_REPORTING_INTERVAL {
                        metrics.report_metrics();
                        metrics = BlockstoreInsertionMetrics::default();
                        ws_metrics.report_metrics();
                        ws_metrics = WindowServiceMetrics::default();
                        last_print = Instant::now();
                    }
                }
            })
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn start_window_recovery_thread(
        exit: Arc<AtomicBool>,
        blockstore: Arc<Blockstore>,
        sharable_banks: SharableBanks,
        shred_version: u16,
        recovery_receiver: Receiver<Vec<ShredRecoveryTask>>,
        completed_data_sets_sender: Option<CompletedDataSetsSender>,
        retransmit_sender: RetransmitSender,
    ) -> JoinHandle<()> {
        Builder::new()
            .name("solWinRecover".to_string())
            .spawn(move || {
                let mut shred_recovery_context =
                    ShredRecoveryContext::new(sharable_banks.root(), shred_version);
                let mut pinnable_slice = blockstore.new_pinnable_slice();
                let mut write_batch = blockstore.get_write_batch();
                let mut metrics = BlockstoreInsertionMetrics::default();
                let mut recovery_metrics = WindowRecoveryMetrics::default();
                let mut recovered_batch_scratch = Vec::new();
                let mut last_print = Instant::now();
                const METRICS_REPORTING_INTERVAL: Duration = Duration::from_secs(2);

                while !exit.load(Ordering::Relaxed) {
                    shred_recovery_context.maybe_update(sharable_banks.root());
                    let result = run_recovery(
                        &recovery_receiver,
                        &retransmit_sender,
                        &blockstore,
                        &mut shred_recovery_context,
                        &mut recovered_batch_scratch,
                        &mut pinnable_slice,
                        &mut write_batch,
                        &mut metrics,
                        &mut recovery_metrics,
                        completed_data_sets_sender.as_ref(),
                    );
                    for batch in &mut recovered_batch_scratch {
                        batch.clear();
                    }
                    if let Err(e) = result
                        && Self::should_exit_on_error(e)
                    {
                        break;
                    }
                    if last_print.elapsed() > METRICS_REPORTING_INTERVAL {
                        metrics.report_metrics();
                        metrics = BlockstoreInsertionMetrics::default();
                        recovery_metrics.report_metrics();
                        recovery_metrics = WindowRecoveryMetrics::default();
                        last_print = Instant::now();
                    }
                    shred_recovery_context.maybe_submit_stats();
                }
            })
            .unwrap()
    }

    fn should_exit_on_error(e: Error) -> bool {
        match e {
            Error::RecvTimeout(RecvTimeoutError::Disconnected) => true,
            Error::RecvTimeout(RecvTimeoutError::Timeout) => false,
            Error::Send => true,
            _ => {
                let version = solana_version::version!();
                datapoint_error!(
                    "error",
                    ("thread", thread::current().name().unwrap_or("?"), String),
                    ("message", format!("{e}"), String),
                    ("version", version, String)
                );
                error!("thread {:?} error {:?}", thread::current().name(), e);
                false
            }
        }
    }

    pub(crate) fn join(self) -> thread::Result<()> {
        self.t_insert.join()?;
        self.t_recovery.join()?;
        self.repair_service.join()?;
        self.block_id_repair_service.join()
    }
}

#[cfg(test)]
mod test {
    use {
        super::*,
        crossbeam_channel::bounded,
        rand::Rng,
        solana_entry::entry::{Entry, create_ticks},
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_ledger::{
            blockstore::Blockstore,
            blockstore_meta::BlockLocation,
            get_tmp_ledger_path_auto_delete,
            shred::{
                self, ProcessShredsStats, Shred, Shredder,
                filter::{new_dummy_retransmit_sender, new_test_retransmit_sender},
            },
        },
        solana_runtime::{bank::Bank, genesis_utils::create_genesis_config},
    };

    fn local_entries_to_shred(
        entries: &[Entry],
        slot: Slot,
        parent: Slot,
        keypair: &Keypair,
    ) -> Vec<Shred> {
        let shredder = Shredder::new(slot, parent, 0, 0).unwrap();
        let (data_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            keypair,
            entries,
            true, // is_last_in_slot
            // chained_merkle_root
            Hash::new_from_array(rand::rng().random()),
            0, // next_shred_index
            0, // next_code_index
            &mut ProcessShredsStats::default(),
        );
        data_shreds
    }

    #[test]
    fn test_process_shred() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
        let num_entries = 10;
        let original_entries = create_ticks(num_entries, 0, Hash::default());
        let mut shreds = local_entries_to_shred(&original_entries, 0, 0, &Keypair::new());
        shreds.reverse();
        blockstore
            .insert_shreds(shreds, false)
            .expect("Expect successful processing of shred");

        assert_eq!(blockstore.get_slot_entries(0, 0).unwrap(), original_entries);
    }

    #[test_case::test_case(false; "recovery_completes_set")]
    #[test_case::test_case(true; "network_completes_set")]
    fn test_run_recovery_skips_redundant_tasks(network_completes_set: bool) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let mut pinnable_slice = blockstore.new_pinnable_slice();
        let mut write_batch = blockstore.get_write_batch();
        let (mut data, coding) = Shredder::new(1, 0, 0, 0)
            .unwrap()
            .entries_to_merkle_shreds_for_tests(
                &Keypair::new(),
                &create_ticks(1, 0, Hash::default()),
                true,
                Hash::new_unique(),
                0,
                0,
                &mut ProcessShredsStats::default(),
            );
        let missing = data.pop().unwrap();
        let erasure_set = shred::ErasureSetId::new(missing.slot(), missing.fec_set_index());
        blockstore.insert_shreds(data, false).unwrap();
        assert!(
            !blockstore
                .is_erasure_set_complete(erasure_set, &mut pinnable_slice)
                .unwrap()
        );

        // Each coding-shred arrival independently schedules the still-incomplete
        // set. Leave a third snapshot aside to simulate work queued during recovery.
        let mut task_batches = coding.into_iter().take(3).map(|shred| {
            let (_, tasks) = blockstore
                .insert_shreds_with_recovered(
                    [(shred, false, BlockLocation::Original, None)],
                    &mut [],
                    &new_dummy_retransmit_sender(),
                    None,
                    &mut pinnable_slice,
                    &mut write_batch,
                    &mut BlockstoreInsertionMetrics::default(),
                )
                .unwrap();
            assert_eq!(tasks.len(), 1);
            tasks
        });
        let (sender, receiver) = bounded(4);
        sender.send(task_batches.next().unwrap()).unwrap();
        sender.send(task_batches.next().unwrap()).unwrap();
        let delayed_tasks = task_batches.next().unwrap();
        if network_completes_set {
            blockstore.insert_shreds([missing.clone()], false).unwrap();
        }

        let (retransmit_sender, retransmit_receiver) = new_test_retransmit_sender();
        let bank = Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        ));
        let mut context = ShredRecoveryContext::new(bank, 0);
        let mut scratch = Vec::new();
        let mut metrics = BlockstoreInsertionMetrics::default();
        let mut recovery_metrics = WindowRecoveryMetrics::default();
        for tasks in [None, Some(delayed_tasks)] {
            if let Some(tasks) = tasks {
                sender.send(tasks).unwrap();
            }
            run_recovery(
                &receiver,
                &retransmit_sender,
                &blockstore,
                &mut context,
                &mut scratch,
                &mut pinnable_slice,
                &mut write_batch,
                &mut metrics,
                &mut recovery_metrics,
                None,
            )
            .unwrap();
            assert!(receiver.is_empty());
            assert!(
                blockstore
                    .is_erasure_set_complete(erasure_set, &mut pinnable_slice)
                    .unwrap()
            );
        }
        assert_eq!(recovery_metrics.num_recovery_tasks, 3);
        assert_eq!(recovery_metrics.num_recovered_batches, 1);
        assert_eq!(metrics.num_fec_set_checks_passed, 1);
        assert_eq!(recovery_metrics.num_recovery_tasks_failed, 0);
        assert_eq!(
            metrics.num_recovered_exists,
            usize::from(network_completes_set)
        );
        assert_eq!(
            blockstore
                .get_data_shred(missing.slot(), u64::from(missing.index()))
                .unwrap()
                .unwrap(),
            missing.payload().as_ref()
        );
        drop(retransmit_sender);
        assert_eq!(retransmit_receiver.len(), 1);
    }
}
