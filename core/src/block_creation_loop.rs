//! The block creation loop
//! When our leader window is reached, attempts to create our leader blocks
//! within the block timeouts. Responsible for inserting empty banks for
//! banking stage to fill, and clearing banks once the timeout has been reached.
//!
//! Once alpenglow is active, this is the only thread that will touch the [`PohRecorder`].
use {
    crate::{
        banking_channels::BankingPacketSender,
        block_creation_loop::rewards::{
            certs_requestor::CertsRequestor,
            msg_types::{RewardRequestToken, RewardRespSucc},
            reward_certs_service::RewardCertsService,
        },
        record_channels::RecordReceiver,
        replay_stage::{Finalizer, ReplayStage},
    },
    agave_bls_sigverify::rewards::RewardInput,
    agave_votor::{
        common::flh_slot_time_compensation_enabled,
        event::LeaderWindowInfo,
        slot_clock::{AlpenglowSlotInfo, SharedAlpenglowSlotClock},
    },
    agave_votor_messages::{
        consensus_message::{Block, BlockId},
        reward_certificate::{NotarRewardCertificate, SkipRewardCertificate},
    },
    crossbeam_channel::{Receiver, Sender, select_biased},
    solana_clock::Slot,
    solana_entry::block_component::{BlockFooterV1, UpdateParentV1, VersionedBlockMarker},
    solana_gossip::cluster_info::ClusterInfo,
    solana_hash::Hash,
    solana_leader_schedule::NUM_CONSECUTIVE_LEADER_SLOTS,
    solana_ledger::{
        blockstore::Blockstore,
        entry_notifier_interface::EntryUpdateParentInfo,
        entry_notifier_service::{EntryNotification, EntryNotifierSender},
        leader_schedule_cache::LeaderScheduleCache,
    },
    solana_measure::measure::Measure,
    solana_perf::packet::{BytesPacket, Meta, PacketBatch, bytes::Bytes},
    solana_poh::poh_recorder::{PohRecorder, PohRecorderError},
    solana_pubkey::Pubkey,
    solana_rpc::{rpc_subscriptions::RpcSubscriptions, slot_status_notifier::SlotStatusNotifier},
    solana_runtime::{
        bank::Bank,
        bank_forks::{BankForks, SharableBanks},
        bank_forks_controller::{BankForksController, BankForksControllerError},
        block_component_processor::BlockComponentProcessor,
        leader_schedule_utils::last_of_consecutive_leader_slots,
        transaction_execution::{
            TransactionHistoryPurgeInput, TransactionHistoryPurgeSource, TransactionStatusSender,
        },
        validated_block_finalization::ValidatedBlockFinalizationCert,
        validated_reward_certificate::ValidatedRewardCert,
    },
    solana_transaction::versioned::VersionedTransaction,
    solana_version::version,
    stats::{LoopMetrics, SlotMetrics},
    std::{
        sync::{
            Arc, Condvar, LazyLock, Mutex, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, Builder, JoinHandle},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    },
    thiserror::Error,
};

pub(crate) mod rewards;
mod stats;

// Empirically derived value estimating the time to
// - drain and record the final batch of transactions,
// - produce the block footer,
// - produce the 'alpentick',
// - freeze the bank,
// - shred the final batches of the block,
// - broadcast.
// Recording stops this much before the slot timeout so block completion has time to finish before
// the leader window deadline.
const TIME_TO_COMPLETE_BLOCK_BROADCAST: Duration = Duration::from_millis(6);

// Empirically derived value estimating the average turbine transmission time
// over a leader window. Agave will terminate block production early such that
// an external observer views `bank.ns_per_slot()` time between consecutive block
// completions.
const LEGACY_BLOCK_PRODUCTION_BUFFER: Duration = Duration::from_millis(50);

/// Source of a leader-window notification consumed by BCL.
enum ParentSource {
    /// Parent from ParentReady event for this leader window is already known.
    ParentReady(LeaderWindowInfo),
    /// Replay froze the previous leader's last block before ParentReady was emitted.
    OptimisticParent(LeaderWindowInfo),
}

pub struct BlockCreationLoop {
    t_block_creation_loop: JoinHandle<()>,
    reward_certs_service: RewardCertsService,
}

impl BlockCreationLoop {
    pub(crate) fn new(config: BlockCreationLoopConfig) -> (Self, Sender<RewardInput>) {
        let (reward_certs_service, certs_requestor, reward_aggregates_sender) =
            RewardCertsService::new(
                config.cluster_info.clone(),
                config.sharable_banks.clone(),
                config.exit.clone(),
            );
        let t_block_creation_loop = Builder::new()
            .name("solBlkCreatLoop".to_string())
            .spawn(move || {
                info!("BlockCreationLoop has started");
                start_loop(config, certs_requestor);
                info!("BlockCreationLoop has stopped");
            })
            .unwrap();

        (
            Self {
                t_block_creation_loop,
                reward_certs_service,
            },
            reward_aggregates_sender,
        )
    }

    pub fn join(self) -> thread::Result<()> {
        self.t_block_creation_loop.join()?;
        self.reward_certs_service.join()
    }
}

pub struct BlockCreationLoopConfig {
    pub exit: Arc<AtomicBool>,

    // Shared state
    pub bank_forks: Arc<RwLock<BankForks>>,
    pub sharable_banks: SharableBanks,
    pub alpenglow_slot_clock: SharedAlpenglowSlotClock,
    pub bank_forks_controller: Arc<dyn BankForksController>,
    pub blockstore: Arc<Blockstore>,
    pub cluster_info: Arc<ClusterInfo>,
    pub poh_recorder: Arc<RwLock<PohRecorder>>,
    pub leader_schedule_cache: Arc<LeaderScheduleCache>,
    pub rpc_subscriptions: Option<Arc<RpcSubscriptions>>,

    // Notifiers
    pub slot_status_notifier: Option<SlotStatusNotifier>,
    pub entry_notification_sender: Option<EntryNotifierSender>,
    pub transaction_status_sender: Option<TransactionStatusSender>,

    // Receivers / notifications from banking stage / replay / votor
    pub leader_window_info_receiver: Receiver<LeaderWindowInfo>,
    pub highest_parent_ready: Arc<RwLock<(Slot, Block)>>,
    pub replay_highest_frozen: Arc<ReplayHighestFrozen>,
    pub highest_finalized: Arc<RwLock<Option<ValidatedBlockFinalizationCert>>>,
    /// Overrides the user agent written into the footer of each block we produce.
    pub block_user_agent_override: Arc<RwLock<Option<Vec<u8>>>>,

    pub record_receiver: RecordReceiver,
    pub optimistic_parent_receiver: Receiver<LeaderWindowInfo>,

    /// Sender for packets to banking stage (used to re-inject transactions after sad leader handover).
    pub banking_stage_sender: BankingPacketSender,
}

struct LeaderContext {
    exit: Arc<AtomicBool>,
    my_pubkey: Pubkey,
    /// Finalized leader-window notifications from Votor.
    leader_window_info_receiver: Receiver<LeaderWindowInfo>,
    /// ParentReady for a future window observed while producing the current one.
    pending_parent_ready: Option<LeaderWindowInfo>,
    /// Highest ParentReady event observed by Votor, used to abandon stale windows.
    highest_parent_ready: Arc<RwLock<(Slot, Block)>>,
    highest_finalized: Arc<RwLock<Option<ValidatedBlockFinalizationCert>>>,
    block_user_agent_override: Arc<RwLock<Option<Vec<u8>>>>,

    blockstore: Arc<Blockstore>,
    record_receiver: RecordReceiver,
    poh_recorder: Arc<RwLock<PohRecorder>>,
    leader_schedule_cache: Arc<LeaderScheduleCache>,
    bank_forks: Arc<RwLock<BankForks>>,
    sharable_banks: SharableBanks,
    alpenglow_slot_clock: SharedAlpenglowSlotClock,
    bank_forks_controller: Arc<dyn BankForksController>,
    rpc_subscriptions: Option<Arc<RpcSubscriptions>>,
    slot_status_notifier: Option<SlotStatusNotifier>,
    entry_notification_sender: Option<EntryNotifierSender>,
    transaction_status_sender: Option<TransactionStatusSender>,
    replay_highest_frozen: Arc<ReplayHighestFrozen>,
    reward_certs_requestor: CertsRequestor,
    /// Banking-stage ingress used to reschedule transactions after sad handover.
    banking_stage_sender: BankingPacketSender,

    // Metrics
    metrics: LoopMetrics,
}

#[derive(Default)]
pub struct ReplayHighestFrozen {
    /// Highest slot replay has frozen; used by the leader loop to wait for its parent.
    pub highest_frozen_slot: Mutex<Slot>,
    /// Notifies the leader loop when replay advances `highest_frozen_slot`.
    pub freeze_notification: Condvar,
}

#[derive(Debug, Error)]
enum StartLeaderError {
    /// The cached identity can differ from the scheduled leader after set-identity.
    #[error("Identity {identity} is not the scheduled leader {leader} for slot {slot}")]
    LeaderIdentityMismatch {
        slot: Slot,
        identity: Pubkey,
        leader: Pubkey,
    },

    /// Replay has not yet frozen the parent slot
    #[error("Replay is behind for parent slot {0} for leader slot {1}")]
    ReplayIsBehind(/* parent slot */ Slot, /* leader slot */ Slot),

    /// Bank forks already contains bank
    #[error("Already contain bank for leader slot {0}")]
    AlreadyHaveBank(/* leader slot */ Slot),

    /// Cluster has certified blocks after our leader window
    #[error("Cluster has certified blocks before {0} which is after our leader slot {1}")]
    ClusterCertifiedBlocksAfterWindow(
        /* parent ready slot */ Slot,
        /* leader slot */ Slot,
    ),

    /// Failed to apply a serialized `BankForks` update through ReplayStage.
    #[error("Failed to update bank forks: {0}")]
    BankForksController(#[from] BankForksControllerError),

    /// The frozen parent bank does not match the expected block id.
    #[error(
        "Parent block id mismatch for leader slot {leader_slot}: parent slot {parent_slot}, \
         expected {expected}, actual {actual:?}"
    )]
    ParentBlockIdMismatch {
        leader_slot: Slot,
        parent_slot: Slot,
        expected: BlockId,
        actual: Option<BlockId>,
    },

    /// PoH recorder failed while starting or completing a leader block.
    #[error("PoH recorder failed: {0}")]
    PohRecorder(#[from] PohRecorderError),
}

/// The block creation loop.
///
/// The `votor::consensus_pool_service` tracks when it is our leader window, and
/// communicates the skip timer and parent slot for our window. This loop takes the responsibility
/// of creating our `NUM_CONSECUTIVE_LEADER_SLOTS` blocks and finishing them within the required timeout.
fn start_loop(config: BlockCreationLoopConfig, reward_certs_requestor: CertsRequestor) {
    let BlockCreationLoopConfig {
        exit,
        bank_forks,
        bank_forks_controller,
        blockstore,
        cluster_info,
        poh_recorder,
        leader_schedule_cache,
        rpc_subscriptions,
        slot_status_notifier,
        entry_notification_sender,
        transaction_status_sender,
        record_receiver,
        leader_window_info_receiver,
        replay_highest_frozen,
        highest_parent_ready,
        optimistic_parent_receiver,
        highest_finalized,
        block_user_agent_override,
        banking_stage_sender,
        sharable_banks,
        alpenglow_slot_clock,
    } = config;

    // Similar to Votor, if this loop dies kill the validator
    let _exit = Finalizer::new(exit.clone());

    // get latest identity pubkey during startup
    let mut my_pubkey = cluster_info.id();

    info!("{my_pubkey}: Block creation loop initialized");

    let mut ctx = LeaderContext {
        exit,
        my_pubkey,
        highest_parent_ready,
        leader_window_info_receiver,
        pending_parent_ready: None,
        blockstore,
        poh_recorder: poh_recorder.clone(),
        record_receiver,
        leader_schedule_cache,
        bank_forks,
        sharable_banks,
        alpenglow_slot_clock,
        bank_forks_controller,
        rpc_subscriptions,
        slot_status_notifier,
        entry_notification_sender,
        transaction_status_sender,
        replay_highest_frozen,
        reward_certs_requestor,
        banking_stage_sender,
        metrics: LoopMetrics::default(),
        highest_finalized,
        block_user_agent_override,
    };

    reset_poh_recorder(&ctx.bank_forks.read().unwrap().working_bank(), &ctx);

    while !ctx.exit.load(Ordering::Relaxed) {
        // Check if set-identity was called at each leader window start
        if my_pubkey != cluster_info.id() {
            let my_old_pubkey = my_pubkey;
            my_pubkey = cluster_info.id();
            ctx.my_pubkey = my_pubkey;

            warn!(
                "Identity changed from {my_old_pubkey} to {my_pubkey} during block creation loop"
            );

            refresh_next_leader_slot(&ctx);
        }

        // Wait for the first window notification, then drain both sources and pick the newest
        // leader window. This avoids revisiting stale optimistic windows after replay has already
        // advanced to a later parent.
        let window_source = if let Some(info) = ctx.pending_parent_ready.take() {
            Some(ParentSource::ParentReady(info))
        } else {
            select_biased! {
                recv(ctx.leader_window_info_receiver) -> msg => {
                    msg.ok().map(ParentSource::ParentReady)
                },
                recv(optimistic_parent_receiver) -> msg => {
                    msg.ok().map(ParentSource::OptimisticParent)
                },
                default(Duration::from_secs(1)) => continue,
            }
        };

        let (mut latest_parent_ready, mut latest_optimistic_parent) = match window_source {
            Some(ParentSource::ParentReady(first)) => (Some(first), None),
            Some(ParentSource::OptimisticParent(first)) => (None, Some(first)),
            None => {
                info!("{my_pubkey}: channel disconnected");
                return;
            }
        };

        latest_parent_ready = freshest_window_from_iter(
            latest_parent_ready,
            ctx.leader_window_info_receiver.try_iter(),
        );
        latest_optimistic_parent = freshest_window_from_iter(
            latest_optimistic_parent,
            optimistic_parent_receiver.try_iter(),
        );

        let (info, fast_leader_handover) =
            select_freshest_window(latest_parent_ready, latest_optimistic_parent);
        let Some(info) = info else {
            info!("{my_pubkey}: both leader window channels drained");
            continue;
        };

        let LeaderWindowInfo {
            start_slot,
            end_slot,
            parent_block,
            ..
        } = info;

        trace!(
            "{my_pubkey}: window {start_slot}-{end_slot} parent {parent_block:?} \
             flh={fast_leader_handover}"
        );

        if (start_slot..=end_slot).any(|slot| ctx.blockstore.has_existing_shreds_for_slot(slot)) {
            warn!("{my_pubkey}: already have shreds in window {start_slot}-{end_slot}, skipping");
            continue;
        }

        if let Err(e) = produce_window(fast_leader_handover, info, &mut ctx) {
            // Give up on this leader window
            error!(
                "{my_pubkey}: Unable to produce window {start_slot}-{end_slot}, skipping window: \
                 {e:?}"
            );
        }

        ctx.metrics.loop_count += 1;
        ctx.metrics.report(Duration::from_secs(1));
    }

    info!("{my_pubkey}: Block creation loop shutting down");
}

/// Resets poh recorder
fn reset_poh_recorder(bank: &Arc<Bank>, ctx: &LeaderContext) {
    trace!("{}: resetting poh to {}", ctx.my_pubkey, bank.slot());
    assert!(ctx.record_receiver.is_shutdown() && ctx.record_receiver.is_safe_to_restart());
    let next_leader_slot = ctx.leader_schedule_cache.next_leader_slot(
        &ctx.my_pubkey,
        bank.slot(),
        bank,
        Some(ctx.blockstore.as_ref()),
        NUM_CONSECUTIVE_LEADER_SLOTS.get() as u64,
    );

    ctx.poh_recorder
        .write()
        .unwrap()
        .reset(bank.clone(), next_leader_slot);
}

fn refresh_next_leader_slot(ctx: &LeaderContext) {
    let schedule_bank = ctx.bank_forks.read().unwrap().root_bank();

    // next_leader_slot() searches strictly after this slot. Keep the latest
    // observed window eligible unless it has already expired.
    let search_after_slot = ctx
        .alpenglow_slot_clock
        .load()
        .map_or(schedule_bank.slot(), |clock| {
            let window_end = last_of_consecutive_leader_slots(clock.slot);
            if clock.started_at.elapsed() >= clock.window_duration() {
                window_end
            } else {
                clock.slot.saturating_sub(1)
            }
        })
        .max(schedule_bank.slot());

    let next_leader_slot = ctx.leader_schedule_cache.next_leader_slot(
        &ctx.my_pubkey,
        search_after_slot,
        &schedule_bank,
        Some(ctx.blockstore.as_ref()),
        NUM_CONSECUTIVE_LEADER_SLOTS.get() as u64,
    );

    ctx.poh_recorder
        .write()
        .unwrap()
        .update_next_leader_slot(next_leader_slot);
}

/// Recording cutoff relative to the observed start of the window.
fn recording_cutoff(timing: &AlpenglowSlotInfo, slot: Slot) -> Duration {
    let slot_offset = slot.saturating_sub(timing.slot) as u32;
    let legacy_buffer = if timing.compensation_enabled {
        Duration::ZERO
    } else {
        LEGACY_BLOCK_PRODUCTION_BUFFER
    };
    timing
        .duration_for_slots(slot_offset.saturating_add(1))
        .saturating_sub(legacy_buffer)
        .saturating_sub(TIME_TO_COMPLETE_BLOCK_BROADCAST)
}

fn time_left(started_at: Instant, cutoff: Duration) -> Duration {
    cutoff.saturating_sub(started_at.elapsed())
}

/// Select the freshest leader-window notification within one source.
///
/// Equal start slots keep the later notification so coalescing a channel drain
/// has the same semantics as replacing a single queued item.
fn freshest_leader_window(
    current: LeaderWindowInfo,
    candidate: LeaderWindowInfo,
) -> LeaderWindowInfo {
    if current.start_slot > candidate.start_slot {
        current
    } else {
        candidate
    }
}

/// Drain a source of leader-window notifications and keep only the highest
/// start slot, replacing equal start slots with the later notification.
fn freshest_window_from_iter(
    current: Option<LeaderWindowInfo>,
    candidates: impl IntoIterator<Item = LeaderWindowInfo>,
) -> Option<LeaderWindowInfo> {
    candidates.into_iter().fold(current, |current, candidate| {
        Some(match current {
            Some(current) => freshest_leader_window(current, candidate),
            None => candidate,
        })
    })
}

/// Preserve the freshest future ParentReady so the next loop iteration starts
/// from ParentReady state instead of a stale optimistic notification.
fn stash_parent_ready(ctx: &mut LeaderContext, info: LeaderWindowInfo) {
    ctx.pending_parent_ready = Some(match ctx.pending_parent_ready.take() {
        Some(current) => freshest_leader_window(current, info),
        None => info,
    });
}

/// Choose between ParentReady and optimistic leader-window notifications.
///
/// ParentReady wins ties across sources because ParentReady parent information
/// should override an optimistic parent for the same leader window.
fn select_freshest_window(
    latest_parent_ready: Option<LeaderWindowInfo>,
    latest_optimistic_parent: Option<LeaderWindowInfo>,
) -> (Option<LeaderWindowInfo>, bool) {
    match (latest_parent_ready, latest_optimistic_parent) {
        (None, None) => (None, false),
        (Some(parent_ready), None) => (Some(parent_ready), false),
        (None, Some(opt_parent)) => (Some(opt_parent), true),
        (Some(parent_ready), Some(opt_parent)) => {
            if parent_ready.start_slot >= opt_parent.start_slot {
                (Some(parent_ready), false)
            } else {
                (Some(opt_parent), true)
            }
        }
    }
}

/// Clamps the block producer timestamp to ensure that the leader produces a timestamp that conforms
/// to Alpenglow clock bounds.
fn skew_block_producer_time_nanos(
    parent_time_nanos: i64,
    working_bank_time_nanos: i64,
    elapsed_slot_duration_nanos: u128,
) -> i64 {
    let (min_working_bank_time, max_working_bank_time) =
        BlockComponentProcessor::nanosecond_time_bounds(
            parent_time_nanos,
            elapsed_slot_duration_nanos,
        );

    working_bank_time_nanos
        .max(min_working_bank_time)
        .min(max_working_bank_time)
}

static DEFAULT_BLOCK_USER_AGENT: LazyLock<Vec<u8>> =
    LazyLock::new(|| format!("agave/{}", version!()).into_bytes());

/// Produces a block footer with the current timestamp; user agent; reward certs; and finalization cert.
/// The bank_hash field is left as default and will be filled in after the bank freezes.
fn produce_block_footer(
    bank: &Bank,
    block_user_agent: Vec<u8>,
    skip_reward_cert: Option<SkipRewardCertificate>,
    notar_reward_cert: Option<NotarRewardCertificate>,
    highest_finalized: Option<&ValidatedBlockFinalizationCert>,
) -> BlockFooterV1 {
    let mut block_producer_time_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Misconfigured system clock; couldn't measure block producer time.")
        .as_nanos() as i64;

    let slot = bank.slot();

    if let Some(parent_bank) = bank.parent() {
        // Get parent time from alpenglow clock (nanoseconds) or fall back to clock sysvar (seconds -> nanoseconds)
        let parent_time_nanos = parent_bank
            .get_nanosecond_clock()
            .unwrap_or_else(|| bank.clock().unix_timestamp.saturating_mul(1_000_000_000));
        let parent_slot = parent_bank.slot();
        let elapsed_slot_duration_nanos =
            bank.slot_range_duration_nanos(parent_slot.saturating_add(1), slot);

        block_producer_time_nanos = skew_block_producer_time_nanos(
            parent_time_nanos,
            block_producer_time_nanos,
            elapsed_slot_duration_nanos,
        );
    }

    // Convert finalization certs into block marker
    let block_final_cert =
        highest_finalized.map(ValidatedBlockFinalizationCert::to_block_final_cert);

    BlockFooterV1 {
        bank_hash: Hash::default(),
        block_producer_time_nanos: block_producer_time_nanos as u64,
        block_user_agent,
        block_final_cert,
        skip_reward_cert,
        notar_reward_cert,
    }
}

fn produce_first_slot(
    fast_leader_handover: bool,
    timing: &mut AlpenglowSlotInfo,
    parent_block: Block,
    ctx: &mut LeaderContext,
) -> Result<(), StartLeaderError> {
    let slot = timing.slot;
    let mut slot_metrics = SlotMetrics::new(slot, fast_leader_handover);
    let reward_cert_request = request_reward_certs(ctx, &mut slot_metrics, slot)?;
    let res = start_leader_wait_for_parent_replay(
        ctx,
        &mut slot_metrics,
        *timing,
        slot,
        parent_block.slot,
        Some(parent_block.block_id),
        /* entry_bytes_consumed */ 0,
    )
    .and_then(|working_bank| {
        produce_slot(
            ctx,
            &mut slot_metrics,
            timing,
            fast_leader_handover.then_some(parent_block),
            reward_cert_request,
            working_bank,
        )
    });
    slot_metrics.report();
    res
}

fn produce_intra_window_slot(
    timing: &mut AlpenglowSlotInfo,
    slot: Slot,
    ctx: &mut LeaderContext,
) -> Result<(), StartLeaderError> {
    let mut slot_metrics = SlotMetrics::new(slot, false);
    let reward_cert_request = request_reward_certs(ctx, &mut slot_metrics, slot)?;
    let res = start_leader_wait_for_parent_replay(
        ctx,
        &mut slot_metrics,
        *timing,
        slot,
        slot - 1,
        None,
        /* entry_bytes_consumed */ 0,
    )
    .and_then(|working_bank| {
        produce_slot(
            ctx,
            &mut slot_metrics,
            timing,
            None,
            reward_cert_request,
            working_bank,
        )
    });
    slot_metrics.report();
    res
}

/// Asks the rewards service to build the reward certs for `slot`'s footer.
///
/// Call this before waiting for the parent to parallelize waiting for parent with building certs.
fn request_reward_certs(
    ctx: &LeaderContext,
    slot_metrics: &mut SlotMetrics,
    slot: Slot,
) -> Result<Option<RewardRequestToken>, StartLeaderError> {
    ctx.reward_certs_requestor
        .request_reward_certs(slot_metrics, ctx.my_pubkey, slot)
        .map_err(|()| StartLeaderError::PohRecorder(PohRecorderError::ChannelDisconnected))
}

fn produce_slot(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    timing: &mut AlpenglowSlotInfo,
    optimistic_parent: Option<Block>,
    reward_cert_token: Option<RewardRequestToken>,
    working_bank: Arc<Bank>,
) -> Result<(), StartLeaderError> {
    let slot = working_bank.slot();
    timing.slot_duration = Duration::from_nanos_u128(working_bank.ns_per_slot_at_slot(slot));
    let timeout = recording_cutoff(timing, slot);
    trace!(
        "{}: waiting for leader bank {slot} to finish, remaining time: {}ms",
        ctx.my_pubkey,
        time_left(timing.started_at, timeout).as_millis()
    );

    let mut bank_completion_measure = Measure::start("bank_completion");
    if let Err(e) = record_and_complete_block(
        ctx,
        slot_metrics,
        timing,
        &working_bank,
        optimistic_parent,
        reward_cert_token,
        timeout,
    ) {
        if ctx.exit.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !matches!(&e, PohRecorderError::WindowMovedOn(_)) {
            abort_failed_working_bank(ctx, slot)?;
        }
        return Err(StartLeaderError::PohRecorder(e));
    }
    assert!(!ctx.poh_recorder.read().unwrap().has_bank());
    bank_completion_measure.stop();

    ctx.metrics.bank_timeout_completion_count += 1;
    ctx.metrics
        .bank_timeout_completion_elapsed
        .add_sample(bank_completion_measure.as_us());
    Ok(())
}

/// Produces the inclusive leader window `start_slot..=end_slot`, using
/// `parent_block` as the first slot's parent while abiding to the `block_timer`
fn produce_window(
    fast_leader_handover: bool,
    info: LeaderWindowInfo,
    ctx: &mut LeaderContext,
) -> Result<(), StartLeaderError> {
    let LeaderWindowInfo {
        start_slot,
        end_slot,
        parent_block,
        block_timer,
    } = info;
    let root_bank = ctx.sharable_banks.root();
    let mut timing = AlpenglowSlotInfo::new(&root_bank, start_slot, block_timer);
    ctx.alpenglow_slot_clock.update_leader(timing);
    drop(root_bank);
    let mut window_production_start = Measure::start("window_production");

    produce_first_slot(fast_leader_handover, &mut timing, parent_block, ctx)?;
    for slot in (start_slot + 1)..=end_slot {
        if ctx.exit.load(Ordering::Relaxed) {
            break;
        }
        produce_intra_window_slot(&mut timing, slot, ctx)?;
    }
    if !ctx.exit.load(Ordering::Relaxed) {
        trace!(
            "{}: finished leader window {start_slot}-{end_slot}",
            ctx.my_pubkey
        );
    }

    window_production_start.stop();
    ctx.metrics.window_production_elapsed += window_production_start.as_us();
    Ok(())
}

/// Records incoming transactions until we reach the block timeout.
/// Afterwards:
/// - Shutdown the record receiver
/// - Clear any inflight records
/// - Insert the block footer
/// - Insert the alpentick
/// - Clear the working bank
fn record_and_complete_block(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    timing: &mut AlpenglowSlotInfo,
    initial_bank: &Bank,
    mut optimistic_parent: Option<Block>,
    reward_cert_token: Option<RewardRequestToken>,
    mut block_timeout: Duration,
) -> Result<(), PohRecorderError> {
    // A parent switch can replace this bank, but the slot stays the same.
    let bank_slot = initial_bank.slot();
    let mut accumulated_txs = vec![];
    let window_has_moved_on = loop {
        if ctx.exit.load(Ordering::Relaxed) {
            return Err(PohRecorderError::ChannelDisconnected);
        }

        // If our window is skipped return
        if ctx.highest_parent_ready.read().unwrap().0 > bank_slot {
            break true;
        }

        // Don't timeout until we've received ParentReady.
        let block_time_left = time_left(timing.started_at, block_timeout);
        let select_timeout = if block_time_left.is_zero() {
            if optimistic_parent.is_none() {
                // Happy path. We've reached the block timeout and have received
                // ParentReady, so we can proceed to complete the block.
                break false;
            }

            // FLH still needs to wait for ParentReady... stop recording so we
            // don't build a giant block or OOM.
            shutdown_and_drain_record_receiver(
                &ctx.poh_recorder,
                &mut ctx.record_receiver,
                Some(&mut accumulated_txs),
            )?;

            // Poll periodically while waiting for ParentReady so shutdown can
            // be observed without a zero-duration spin.
            Duration::from_millis(100)
        } else {
            block_time_left
        };

        select_biased! {
            recv(ctx.leader_window_info_receiver) -> msg => {
                let info = msg.map_err(|_| PohRecorderError::ChannelDisconnected)?;
                match process_parent_ready(
                    ctx,
                    slot_metrics,
                    timing,
                    info,
                    initial_bank,
                    &mut optimistic_parent,
                    &mut accumulated_txs,
                )? {
                    ParentReadyAction::KeepCutoff => {}
                    ParentReadyAction::SetCutoff(cutoff) => block_timeout = cutoff,
                    ParentReadyAction::AbandonWindow => break true,
                }
            },
            recv(ctx.record_receiver.inner()) -> msg => {
                let record = msg.map_err(|_| PohRecorderError::ChannelDisconnected)?;
                ctx.record_receiver.on_received_record();

                if optimistic_parent.is_some() {
                    accumulated_txs.extend(record.transactions.iter().cloned());
                }

                ctx.poh_recorder.write().unwrap().record(
                    record.bank_id,
                    record.mixin,
                    record.transactions,
                )?;
            },
            default(select_timeout) => {},
        }
    };

    if window_has_moved_on {
        // The cluster has selected a later parent, so this bank will never get a
        // footer. Do not record more transactions into it or wait for reward
        // certs that are only needed for block completion.
        ctx.record_receiver.shutdown();
        for _ in ctx.record_receiver.drain_after_shutdown() {}
        abort_working_bank(ctx, bank_slot)
            .map_err(|_| PohRecorderError::ResetBankError(bank_slot, bank_slot))?;
        return Err(PohRecorderError::WindowMovedOn(bank_slot));
    }

    // Shutdown and clear any inflight records
    shutdown_and_drain_record_receiver(&ctx.poh_recorder, &mut ctx.record_receiver, None)?;

    // By now, we should have received ParentReady and called handle_parent_ready(), unless
    // we're behind and the window has moved on.
    debug_assert!(
        window_has_moved_on || optimistic_parent.is_none(),
        "optimistic_parent should be None after receiving ParentReady"
    );

    // This call can do a blocking receive so do it before grabing the locks below.
    let reward_resp = ctx
        .reward_certs_requestor
        .recv_reward_certs(slot_metrics, ctx.my_pubkey, reward_cert_token)
        .map_err(|()| PohRecorderError::ChannelDisconnected)?;

    // after a blocking call, ensure that the window has not moved on.
    let window_moved_on = ctx.highest_parent_ready.read().unwrap().0 > bank_slot;
    if window_moved_on {
        abort_working_bank(ctx, bank_slot)
            .map_err(|_| PohRecorderError::ResetBankError(bank_slot, bank_slot))?;
        return Err(PohRecorderError::WindowMovedOn(bank_slot));
    }

    let block_user_agent = ctx
        .block_user_agent_override
        .read()
        .unwrap()
        .clone()
        .unwrap_or_else(|| DEFAULT_BLOCK_USER_AGENT.clone());

    // Alpentick, produce the footer, and clear bank
    let mut w_poh_recorder = ctx.poh_recorder.write().unwrap();
    let bank = w_poh_recorder
        .bank()
        .expect("Bank cannot have been cleared as BlockCreationLoop is the only modifier");

    trace!(
        "{}: bank {} has reached block timeout, ticking",
        bank.leader_id(),
        bank.slot()
    );

    // Root advancement can retire and purge this Bank concurrently with block completion. Hold
    // execution token through remaining mutations.
    let Some(_completion_guard) = bank.try_enter_transaction_execution() else {
        // Bank is being retired!
        w_poh_recorder.clear_bank(true);
        return Err(PohRecorderError::WindowMovedOn(bank_slot));
    };

    // Leave room for PohRecorder's final Alpenglow tick to complete the bank.
    bank.set_tick_height(bank.max_tick_height() - 1);

    let footer = {
        let (reward_cert, skip, notar) = match reward_resp {
            Some(RewardRespSucc {
                skip,
                notar,
                validators,
            }) => (
                ValidatedRewardCert::try_new_for_leader(&bank, &skip, &notar, validators)?,
                skip,
                notar,
            ),
            None => (None, None, None),
        };
        let guard = ctx.highest_finalized.read().unwrap();
        let footer = produce_block_footer(&bank, block_user_agent, skip, notar, guard.as_ref());
        let final_cert_input = guard.as_ref().map(|c| c.vote_rewards_input());

        // BankingStage may still be executing batches that were already recorded.
        // Footer processing mutates vote accounts directly, so wait for execution to complete first.
        bank.wait_for_inflight_commits();

        let vote_account_update_stats = BlockComponentProcessor::update_bank_with_footer_fields(
            &bank,
            i64::try_from(footer.block_producer_time_nanos)
                .expect("locally produced block timestamp must fit in i64"),
            None, // Banks we produce do not need the bank hash mismatch check
            reward_cert,
            final_cert_input,
        )?;
        slot_metrics.vote_accounts_update_stats = Some(vote_account_update_stats);
        footer
    };

    // Write the single tick for this slot
    w_poh_recorder.tick_alpenglow(footer)?;
    Ok(())
}

enum ParentReadyAction {
    KeepCutoff,
    SetCutoff(Duration),
    AbandonWindow,
}

/// Apply a ParentReady notification while a leader block is being produced.
fn process_parent_ready(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    timing: &mut AlpenglowSlotInfo,
    info: LeaderWindowInfo,
    initial_bank: &Bank,
    optimistic_parent: &mut Option<Block>,
    accumulated_txs: &mut Vec<VersionedTransaction>,
) -> Result<ParentReadyAction, PohRecorderError> {
    let bank_slot = initial_bank.slot();
    if info.start_slot > bank_slot {
        // Window has moved on; we're behind.
        stash_parent_ready(ctx, info);
        return Ok(ParentReadyAction::AbandonWindow);
    }

    if info.start_slot == bank_slot {
        if let Some(optimistic_parent_block) = optimistic_parent.take() {
            return handle_parent_ready(
                ctx,
                slot_metrics,
                timing,
                info,
                initial_bank,
                optimistic_parent_block,
                std::mem::take(accumulated_txs),
            );
        }
        return Ok(ParentReadyAction::KeepCutoff);
    }

    trace!(
        "{}: ignoring stale ParentReady for window {}-{} while producing slot {bank_slot}",
        ctx.my_pubkey, info.start_slot, info.end_slot
    );
    Ok(ParentReadyAction::KeepCutoff)
}

/// Stop record intake, drain any already-reserved records, and reset PoH after
/// failing to complete the working bank.
fn abort_failed_working_bank(
    ctx: &mut LeaderContext,
    slot: Slot,
) -> Result<(), BankForksControllerError> {
    ctx.record_receiver.shutdown();
    for _ in ctx.record_receiver.drain_after_shutdown() {}
    abort_working_bank(ctx, slot)
}

/// Remove an abandoned leader bank and reset PoH to its parent/root bank.
fn abort_working_bank(ctx: &mut LeaderContext, slot: Slot) -> Result<(), BankForksControllerError> {
    let Some(bank) = ctx.poh_recorder.read().unwrap().bank() else {
        return Ok(());
    };

    let reset_bank = bank
        .parent()
        .unwrap_or_else(|| ctx.bank_forks.read().unwrap().root_bank());
    bank.quiesce_transaction_execution();
    ctx.bank_forks_controller.clear_bank(slot)?;
    reset_poh_recorder(&reset_bank, ctx);
    Ok(())
}

/// Emit an UpdateParent marker into the current leader block.
///
/// Broadcast keeps the original shred-header parent, but this marker updates
/// the replay parent and double-merkle parent leaf for downstream validators.
fn send_update_parent(
    poh_recorder: &RwLock<PohRecorder>,
    new_parent_block: Block,
) -> Result<(), PohRecorderError> {
    let update_parent = UpdateParentV1 {
        new_parent_slot: new_parent_block.slot,
        new_parent_block_id: new_parent_block.block_id,
    };
    let marker = VersionedBlockMarker::from_update_parent(update_parent);
    poh_recorder.write().unwrap().send_marker(marker)?;
    Ok(())
}

/// Handles a parent ready notification when building on an optimistic parent.
///
/// Happy path:
/// - ParentReady matches optimistic parent
/// - with SIMD-0630, start the shortened production budget at ParentReady.
///
/// Sad path:
/// - ParentReady does not match optimistic parent
/// - we send an UpdateParent to switch to the correct parent (i.e., the one from ParentReady).
/// - tell PohRecorder to stop sending us transactions
/// - we clear the bank for the current slot
fn handle_parent_ready(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    timing: &mut AlpenglowSlotInfo,
    leader_window_info: LeaderWindowInfo,
    working_bank: &Bank,
    optimistic_parent_block: Block,
    mut accumulated_txs: Vec<VersionedTransaction>,
) -> Result<ParentReadyAction, PohRecorderError> {
    // The root may have advanced since optimistic production began. Resolve the
    // timing rule at ParentReady and keep it for the rest of the window.
    let optimistic_compensation = timing.compensation_enabled;
    timing.compensation_enabled =
        flh_slot_time_compensation_enabled(&ctx.sharable_banks.root(), timing.slot);

    let slot = working_bank.slot();
    if leader_window_info.parent_block == optimistic_parent_block {
        if !optimistic_compensation && !timing.compensation_enabled {
            return Ok(ParentReadyAction::KeepCutoff);
        }
        if timing.compensation_enabled {
            timing.started_at = leader_window_info.block_timer;
        }
        ctx.alpenglow_slot_clock.update_leader(*timing);
        let cutoff = recording_cutoff(timing, slot);
        // The optimistic timer may have closed intake while waiting for ParentReady.
        if timing.compensation_enabled
            && ctx.record_receiver.is_shutdown()
            && !time_left(timing.started_at, cutoff).is_zero()
        {
            ctx.record_receiver.resume(working_bank.bank_id());
        }
        return Ok(ParentReadyAction::SetCutoff(cutoff));
    }

    // Sad path: need to switch to the correct parent
    trace!(
        "{:?}: Sad leader handover slot optimistic parent = {:?} != {:?} = parent from ParentReady",
        ctx.my_pubkey, optimistic_parent_block, leader_window_info.parent_block
    );
    slot_metrics.leader_handover_sad = true;

    // If the optimistic parent doesn't match the one specified in ParentReady, then
    // this resets the block timer to the new parent's timer.
    timing.started_at = leader_window_info.block_timer;

    // Important: We must shutdown and drain the record receiver BEFORE sending the UpdateParent
    // marker. Otherwise, we could end up sending records for the old bank after the UpdateParent,
    // which causes a divergence between the leader and replayers.
    shutdown_and_drain_record_receiver(
        &ctx.poh_recorder,
        &mut ctx.record_receiver,
        Some(&mut accumulated_txs),
    )?;
    send_update_parent(&ctx.poh_recorder, leader_window_info.parent_block)?;

    let old_parent_slot = optimistic_parent_block.slot;
    let Block {
        slot: new_parent_slot,
        block_id: new_parent_block_id,
    } = leader_window_info.parent_block;

    let cleared_bank_id = working_bank.bank_id();
    working_bank.quiesce_transaction_execution();
    let entry_bytes_consumed = working_bank.entry_bytes_budget().consumed();
    ctx.bank_forks_controller
        .clear_bank(slot)
        .map_err(|_| PohRecorderError::ResetBankError(old_parent_slot, new_parent_slot))?;
    ctx.poh_recorder.write().unwrap().clear_bank(true);
    let accumulated_txs = Arc::new(accumulated_txs);

    if let Some(transaction_status_sender) = &ctx.transaction_status_sender {
        // TSS processes the prefix writes, this purge, and the rescheduled suffix writes in
        // channel order, so the leader does not need to wait for the purge to finish.
        transaction_status_sender
            .send_purge_transaction_history_for_slot(
                slot,
                TransactionHistoryPurgeSource::LeaderWindow,
                TransactionHistoryPurgeInput::Leader(Arc::clone(&accumulated_txs)),
                /*wait_until_finished:*/ false,
            )
            .map_err(|err| PohRecorderError::PurgeTransactionHistory(slot, err))?;
    }

    if let Some(sender) = &ctx.entry_notification_sender
        && let Err(err) = sender.send(EntryNotification::UpdateParent(EntryUpdateParentInfo {
            slot,
            cleared_bank_id,
            parent_slot: new_parent_slot,
            parent_block_id: new_parent_block_id,
        }))
    {
        warn!("UpdateParent entry notification send failed: {err:?}");
    }

    // Create the new bank before re-injecting transactions to avoid racing.
    let new_bank = start_leader_wait_for_parent_replay(
        ctx,
        slot_metrics,
        *timing,
        slot,
        new_parent_slot,
        Some(new_parent_block_id),
        entry_bytes_consumed,
    )
    .map_err(|_| PohRecorderError::ResetBankError(old_parent_slot, new_parent_slot))?;
    timing.slot_duration = Duration::from_nanos_u128(new_bank.ns_per_slot_at_slot(timing.slot));
    ctx.alpenglow_slot_clock.update_leader(*timing);

    // Re-inject accumulated transactions back to banking stage for rescheduling
    let packets: Vec<BytesPacket> = accumulated_txs
        .iter()
        .filter_map(|tx| {
            let serialized = wincode::serialize(tx)
                .inspect_err(|e| {
                    error!(
                        "failed to serialize transaction for rescheduling - this should never \
                         happen: {e:?}"
                    )
                })
                .ok()?;
            let buffer = Bytes::from(serialized);
            let mut meta = Meta::default();
            meta.size = buffer.len();
            Some(BytesPacket::new(buffer, meta))
        })
        .collect();

    if !packets.is_empty() {
        info!(
            "{}: rescheduling {} txs after sad leader handover for slot {slot}",
            ctx.my_pubkey,
            packets.len(),
        );
        let batch: PacketBatch = packets.into();
        let banking_packet_batch = Arc::new(batch);
        ctx.banking_stage_sender
            // technically this send can evict to make room (which may drop a few packets)
            // but this should (hopefully) not be significant amounts since we are evicting
            // at most 1 batch.
            .send(banking_packet_batch)
            .map_err(|_| PohRecorderError::RescheduleTransactionsError(slot))?;
    }

    Ok(ParentReadyAction::SetCutoff(recording_cutoff(timing, slot)))
}

/// Shut down record intake and synchronously process all already-reserved records.
///
/// When `accumulated_txs` is provided, the drained transactions are retained so
/// sad handover can reschedule them against the recreated bank.
fn shutdown_and_drain_record_receiver(
    poh_recorder: &RwLock<PohRecorder>,
    record_receiver: &mut RecordReceiver,
    mut accumulated_txs: Option<&mut Vec<VersionedTransaction>>,
) -> Result<(), PohRecorderError> {
    record_receiver.shutdown();

    for record in record_receiver.drain_after_shutdown() {
        if let Some(accumulated_txs) = accumulated_txs.as_deref_mut() {
            accumulated_txs.extend(record.transactions.iter().cloned());
        }

        poh_recorder
            .write()
            .unwrap()
            .record(record.bank_id, record.mixin, record.transactions)?;
    }

    Ok(())
}

/// Similar to `maybe_start_leader`, however if replay of the parent block is lagging we retry
/// until either replay finishes or we hit the block timeout.
fn start_leader_wait_for_parent_replay(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    mut timing: AlpenglowSlotInfo,
    slot: Slot,
    parent_slot: Slot,
    parent_block_id: Option<BlockId>,
    entry_bytes_consumed: u64,
) -> Result<Arc<Bank>, StartLeaderError> {
    trace!(
        "{}: Attempting to start leader slot {slot} parent {parent_slot}",
        ctx.my_pubkey
    );
    let my_pubkey = ctx.my_pubkey;
    // Use the root's estimate until produce_slot has the working bank.
    timing.slot_duration =
        Duration::from_nanos_u128(ctx.sharable_banks.root().ns_per_slot_at_slot(slot));
    let timeout = recording_cutoff(&timing, slot);
    let end_slot = last_of_consecutive_leader_slots(slot);

    let mut slot_delay_measure = Measure::start("slot_delay");
    while !time_left(timing.started_at, timeout).is_zero() {
        slot_metrics.attempt_start_leader_count += 1;

        // Check if the entire window is skipped.
        let highest_parent_ready_slot = ctx.highest_parent_ready.read().unwrap().0;
        if highest_parent_ready_slot > end_slot {
            trace!(
                "{my_pubkey}: Skipping production of {slot} because highest parent ready slot is \
                 {highest_parent_ready_slot} > end slot {end_slot}"
            );
            ctx.metrics.skipped_window_behind_parent_ready_count += 1;
            return Err(StartLeaderError::ClusterCertifiedBlocksAfterWindow(
                highest_parent_ready_slot,
                slot,
            ));
        }

        match maybe_start_leader(
            ctx,
            slot_metrics,
            slot,
            parent_slot,
            parent_block_id,
            entry_bytes_consumed,
        ) {
            Ok(()) => {
                slot_delay_measure.stop();
                slot_metrics.slot_delay_us += slot_delay_measure.as_us();

                return Ok(ctx
                    .poh_recorder
                    .read()
                    .unwrap()
                    .bank()
                    .expect("We just started the leader, so the bank must exist"));
            }
            Err(StartLeaderError::ReplayIsBehind(_, _)) => {
                trace!(
                    "{my_pubkey}: Attempting to produce slot {slot}, however replay of the parent \
                     {parent_slot} is not yet finished, waiting. Block timer {}",
                    timing.started_at.elapsed().as_millis()
                );
                let highest_frozen_slot = ctx
                    .replay_highest_frozen
                    .highest_frozen_slot
                    .lock()
                    .unwrap();

                // We wait until either we finish replay of the parent or the block timer finishes
                let mut replay_behind_measure = Measure::start("replay_is_behind");
                let _unused = {
                    let timeout = time_left(timing.started_at, timeout);
                    ctx.replay_highest_frozen
                        .freeze_notification
                        .wait_timeout_while(highest_frozen_slot, timeout, |hfs| *hfs < parent_slot)
                        .unwrap()
                };
                replay_behind_measure.stop();
                slot_metrics.replay_is_behind_us += replay_behind_measure.as_us();
            }
            Err(StartLeaderError::ParentBlockIdMismatch {
                expected, actual, ..
            }) => {
                trace!(
                    "{my_pubkey}: Attempting to produce slot {slot}, however parent {parent_slot} \
                     has block id {actual:?}, expected {expected}; waiting for bank switch"
                );
                let mut replay_behind_measure = Measure::start("parent_block_id_mismatch");
                let wait_timeout =
                    time_left(timing.started_at, timeout).min(Duration::from_millis(100));
                if !wait_timeout.is_zero() {
                    let highest_frozen_slot = ctx
                        .replay_highest_frozen
                        .highest_frozen_slot
                        .lock()
                        .unwrap();
                    let _unused = ctx
                        .replay_highest_frozen
                        .freeze_notification
                        .wait_timeout(highest_frozen_slot, wait_timeout)
                        .unwrap();
                }
                replay_behind_measure.stop();
                slot_metrics.replay_is_behind_us += replay_behind_measure.as_us();
            }
            Err(e) => return Err(e),
        }
    }

    trace!(
        "{my_pubkey}: Skipping production of {slot}: Unable to replay parent {parent_slot} in time"
    );
    Err(StartLeaderError::ReplayIsBehind(parent_slot, slot))
}

/// Checks if we are set to produce a leader block for `slot`:
/// - Is the highest notarization/finalized slot from `consensus_pool` frozen
/// - Startup verification is complete
/// - Bank forks does not already contain a bank for `slot`
///
/// If checks pass we return `Ok(())` and:
/// - Reset poh to the `parent_slot`
/// - Create a new bank for `slot` with parent `parent_slot`
/// - Insert into bank_forks and poh recorder
fn maybe_start_leader(
    ctx: &mut LeaderContext,
    slot_metrics: &mut SlotMetrics,
    slot: Slot,
    parent_slot: Slot,
    parent_block_id: Option<BlockId>,
    entry_bytes_consumed: u64,
) -> Result<(), StartLeaderError> {
    if ctx.bank_forks.read().unwrap().get(slot).is_some() {
        slot_metrics.already_have_bank_count += 1;
        return Err(StartLeaderError::AlreadyHaveBank(slot));
    }

    let Some(parent_bank) = ctx.bank_forks.read().unwrap().get(parent_slot) else {
        return Err(StartLeaderError::ReplayIsBehind(parent_slot, slot));
    };

    if !parent_bank.is_frozen() {
        return Err(StartLeaderError::ReplayIsBehind(parent_slot, slot));
    }

    if let Some(expected) = parent_block_id.filter(|block_id| block_id != &BlockId::default()) {
        let actual = parent_bank.block_id();
        if actual != Some(expected) {
            return Err(StartLeaderError::ParentBlockIdMismatch {
                leader_slot: slot,
                parent_slot,
                expected,
                actual,
            });
        }
    }

    // Create and insert the bank
    create_and_insert_leader_bank(slot, parent_bank, entry_bytes_consumed, ctx)
}

/// Creates and inserts the leader bank `slot` of this window with
/// parent `parent_bank`
fn create_and_insert_leader_bank(
    slot: Slot,
    parent_bank: Arc<Bank>,
    entry_bytes_consumed: u64,
    ctx: &mut LeaderContext,
) -> Result<(), StartLeaderError> {
    let parent_slot = parent_bank.slot();
    let root_slot = ctx.bank_forks.read().unwrap().root();
    trace!(
        "{}: Creating and inserting leader slot {slot} parent {parent_slot} root {root_slot}",
        ctx.my_pubkey
    );

    let Some(leader) = ctx
        .leader_schedule_cache
        .slot_leader_at(slot, Some(&parent_bank))
    else {
        panic!(
            "{}: No leader found for slot {slot} with parent {parent_slot}. Something has gone \
             wrong with the block creation loop. exiting",
            ctx.my_pubkey,
        );
    };

    if ctx.my_pubkey != leader.id {
        return Err(StartLeaderError::LeaderIdentityMismatch {
            slot,
            identity: ctx.my_pubkey,
            leader: leader.id,
        });
    }

    if ctx.poh_recorder.read().unwrap().start_bank_id() != parent_bank.bank_id() {
        // PoH must be based on the exact parent bank. Comparing slots is insufficient because
        // fast leader handover can switch between parent banks in the same slot.
        reset_poh_recorder(&parent_bank, ctx);
    }

    // After potentially resetting, there should be no working bank.
    // If there still is one, something has gone wrong.
    if let Some(bank) = ctx.poh_recorder.read().unwrap().bank() {
        panic!(
            "{}: Attempting to produce a block for {slot}, however we still are in production of \
             {}. Something has gone wrong with the block creation loop. exiting",
            ctx.my_pubkey,
            bank.slot(),
        );
    }

    // Bank construction can write to shared runtime state, including the program cache. Keep the
    // parent live until construction and local initialization are complete so cleanup cannot prune
    // that state concurrently.
    let Some(parent_execution_guard) = parent_bank.try_enter_transaction_execution() else {
        return Err(StartLeaderError::ReplayIsBehind(parent_slot, slot));
    };

    let tpu_bank = ReplayStage::new_bank_from_parent_with_notify(
        parent_bank.clone(),
        slot,
        root_slot,
        leader,
        ctx.rpc_subscriptions.as_deref(),
        &ctx.slot_status_notifier,
    )
    .mark_leader_bank()
    // A sad leader handover recreates the bank for the same slot, but the entries emitted before
    // the UpdateParent marker still occupy shreds in that slot. Leave them out of the replacement
    // bank's budget before exposing it to BankingStage.
    .with_entry_bytes_already_used(entry_bytes_consumed);

    // Insertion waits synchronously for ReplayStage, which may be waiting to quiesce this parent.
    drop(parent_execution_guard);

    // Insert the bank
    let tpu_bank = ctx.bank_forks_controller.insert_bank(tpu_bank)?;

    let bank_id = tpu_bank.bank_id();

    // Tell broadcast to produce the header
    let send_result = ctx
        .poh_recorder
        .write()
        .unwrap()
        .set_bank_and_send_slot_start(tpu_bank);
    if let Err(err) = send_result {
        abort_working_bank(ctx, slot)?;
        return Err(StartLeaderError::PohRecorder(err));
    }

    // Wakeup banking stage
    ctx.record_receiver.restart(bank_id);

    info!(
        "{}: new fork:{} parent:{} (leader) root:{}",
        ctx.my_pubkey, slot, parent_slot, root_slot
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            banking_channels,
            block_creation_loop::rewards::msg_types::RewardRequest,
            record_channels::{Record, RecordSender, record_channels},
        },
        agave_banking_stage_ingress_types::BankingPacketReceiver,
        agave_votor_messages::consensus_message::BlockId,
        crossbeam_channel::bounded,
        solana_entry::{block_component::VersionedUpdateParent, recorder_message::RecorderMessage},
        solana_keypair::Keypair,
        solana_leader_schedule::{FixedSchedule, LeaderSchedule, SlotLeader},
        solana_ledger::{blockstore::Blockstore, get_tmp_ledger_path_auto_delete},
        solana_poh::poh_recorder::{PohRecorder, WorkingBankMessage},
        solana_runtime::{
            bank::Bank, bank_forks::BankForks, genesis_utils::create_genesis_config_with_leader,
            installed_scheduler_pool::BankWithScheduler,
            transaction_execution::TransactionStatusMessage,
        },
        solana_system_transaction as system_transaction,
        std::num::NonZeroUsize,
        tempfile::TempDir,
    };

    fn versioned_transfer(lamports: u64) -> VersionedTransaction {
        let from = Keypair::new();
        VersionedTransaction::from(system_transaction::transfer(
            &from,
            &Pubkey::new_unique(),
            lamports,
            Hash::new_unique(),
        ))
    }

    #[test]
    fn test_block_timeout_handover_compensation() {
        let (mut genesis_config, _) = solana_genesis_config::create_genesis_config(1);
        genesis_config.epoch_schedule = solana_epoch_schedule::EpochSchedule::custom(32, 32, false);
        genesis_config.poh_config.target_tick_duration =
            Duration::from_millis(200) / genesis_config.ticks_per_slot as u32;
        let mut bank = Bank::new_for_tests(&genesis_config);
        bank.deactivate_feature(&agave_feature_set::flh_slot_time_compensation::id());
        let started_at = Instant::now();
        let legacy_timing = AlpenglowSlotInfo::new(&bank, 32, started_at);
        assert_eq!(
            recording_cutoff(&legacy_timing, 32),
            Duration::from_millis(144)
        );
        let legacy_restart_timing = AlpenglowSlotInfo::new(&bank, 33, started_at);
        for (slot, cutoff_ms) in [(33, 144), (34, 344), (35, 544)] {
            assert_eq!(
                recording_cutoff(&legacy_restart_timing, slot),
                Duration::from_millis(cutoff_ms)
            );
        }

        bank.activate_feature(&agave_feature_set::flh_slot_time_compensation::id());
        // Later slots keep the rule selected at ParentReady.
        assert_eq!(
            recording_cutoff(&legacy_timing, 33),
            Duration::from_millis(344)
        );
        let timing = AlpenglowSlotInfo::new(&bank, 32, started_at);
        for (slot, cutoff_ms) in [(32, 169), (33, 369), (34, 569), (35, 769)] {
            assert_eq!(
                recording_cutoff(&timing, slot),
                Duration::from_millis(cutoff_ms)
            );
        }

        // Startup can begin production partway through the window.
        let timing = AlpenglowSlotInfo::new(&bank, 33, started_at);
        for (slot, cutoff_ms) in [(33, 194), (34, 394), (35, 594)] {
            assert_eq!(
                recording_cutoff(&timing, slot),
                Duration::from_millis(cutoff_ms)
            );
        }
    }

    fn fixed_leader_schedule(my_pubkey: Pubkey, root_bank: &Bank) -> Arc<LeaderScheduleCache> {
        let mut leader_schedule_cache = LeaderScheduleCache::new_from_bank(root_bank);
        let leader = SlotLeader {
            id: my_pubkey,
            vote_address: Pubkey::new_unique(),
        };
        let schedule = LeaderSchedule::new_from_schedule(vec![leader; 32], NonZeroUsize::MIN);
        leader_schedule_cache.set_fixed_leader_schedule(Some(FixedSchedule {
            leader_schedule: Arc::new(schedule),
        }));
        Arc::new(leader_schedule_cache)
    }

    struct TestBankForksController {
        bank_forks: Arc<RwLock<BankForks>>,
    }

    impl BankForksController for TestBankForksController {
        fn insert_bank(&self, bank: Bank) -> Result<BankWithScheduler, BankForksControllerError> {
            Ok(self.bank_forks.write().unwrap().insert(bank))
        }

        fn enqueue_set_root(&self, new_root: Block) {
            let new_root = new_root.slot;
            // Test code only so we allow writing bank forks directly.
            self.bank_forks
                .write()
                .unwrap()
                .set_root(new_root, None, Some(new_root));
        }

        fn clear_bank(&self, slot: Slot) -> Result<(), BankForksControllerError> {
            let bank_to_clear = self.bank_forks.read().unwrap().get_with_scheduler(slot);
            if let Some(bank) = bank_to_clear {
                let _ = bank.wait_for_completed_scheduler();
            }
            self.bank_forks.write().unwrap().clear_bank(slot, false);
            Ok(())
        }

        fn notify_finalized(&self, _block: Block) {}
    }

    fn test_bank_forks_controller(
        bank_forks: Arc<RwLock<BankForks>>,
    ) -> Arc<dyn BankForksController> {
        Arc::new(TestBankForksController { bank_forks })
    }

    struct TestFixture {
        ctx: LeaderContext,
        root_bank: Arc<Bank>,
        entry_receiver: Receiver<WorkingBankMessage>,
        record_sender: RecordSender,
        leader_window_info_sender: Sender<LeaderWindowInfo>,
        banking_stage_receiver: BankingPacketReceiver,
        reward_request_receiver: Receiver<RewardRequest>,
        _ledger_path: TempDir,
    }

    impl TestFixture {
        fn new(
            my_pubkey: Pubkey,
            scheduled_leader: Pubkey,
            root_block_id: Option<BlockId>,
            leader_range: (Slot, Slot),
        ) -> Self {
            let genesis = create_genesis_config_with_leader(10_000, &my_pubkey, 1_000);
            let root_bank = Bank::new_for_tests(&genesis.genesis_config);
            root_bank.set_block_id(root_block_id);
            Self::with_root(my_pubkey, scheduled_leader, root_bank, leader_range)
        }

        fn with_root(
            my_pubkey: Pubkey,
            scheduled_leader: Pubkey,
            root_bank: Bank,
            leader_range: (Slot, Slot),
        ) -> Self {
            let ledger_path = get_tmp_ledger_path_auto_delete!();
            let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
            root_bank.freeze();
            let bank_forks = BankForks::new_rw_arc(root_bank);
            let root_bank = bank_forks.read().unwrap().root_bank();
            let leader_schedule_cache = fixed_leader_schedule(scheduled_leader, &root_bank);

            let exit = Arc::new(AtomicBool::new(false));
            let (poh_recorder, entry_receiver) = PohRecorder::new(
                root_bank.tick_height(),
                root_bank.last_blockhash(),
                root_bank.clone(),
                Some(leader_range),
                root_bank.ticks_per_slot(),
                blockstore.clone(),
                &leader_schedule_cache,
                exit.clone(),
            );
            let poh_recorder = Arc::new(RwLock::new(poh_recorder));

            let (record_sender, record_receiver) = record_channels(false);
            let (leader_window_info_sender, leader_window_info_receiver) = bounded(1024);
            let (banking_stage_sender, banking_stage_receiver) =
                banking_channels::channel_for_test();
            let bank_forks_controller = test_bank_forks_controller(bank_forks.clone());
            let (reward_certs_requestor, reward_request_receiver) = CertsRequestor::new();

            let ctx = LeaderContext {
                exit,
                my_pubkey,
                leader_window_info_receiver,
                pending_parent_ready: None,
                highest_parent_ready: Arc::new(RwLock::new((0, Block::new_unique(0)))),
                highest_finalized: Arc::new(RwLock::new(None)),
                blockstore,
                record_receiver,
                poh_recorder,
                leader_schedule_cache,
                sharable_banks: bank_forks.read().unwrap().sharable_banks(),
                alpenglow_slot_clock: SharedAlpenglowSlotClock::default(),
                bank_forks: bank_forks.clone(),
                bank_forks_controller,
                rpc_subscriptions: None,
                slot_status_notifier: None,
                entry_notification_sender: None,
                transaction_status_sender: None,
                replay_highest_frozen: Arc::new(ReplayHighestFrozen::default()),
                reward_certs_requestor,
                banking_stage_sender,
                metrics: LoopMetrics::default(),
                block_user_agent_override: Arc::default(),
            };

            Self {
                ctx,
                root_bank,
                entry_receiver,
                record_sender,
                leader_window_info_sender,
                banking_stage_receiver,
                reward_request_receiver,
                _ledger_path: ledger_path,
            }
        }
    }

    fn transaction_history_purge_responder() -> (
        TransactionStatusSender,
        std::thread::JoinHandle<(
            Slot,
            TransactionHistoryPurgeSource,
            TransactionHistoryPurgeInput,
        )>,
    ) {
        let (sender, receiver) = bounded(1);
        let response_thread = std::thread::spawn(move || {
            let TransactionStatusMessage::PurgeTransactionHistory {
                slot,
                source,
                purge_input,
                done_sender,
                ..
            } = receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap()
            else {
                panic!("expected transaction-history purge request");
            };
            assert!(done_sender.is_none());
            (slot, source, purge_input)
        });
        (
            TransactionStatusSender {
                sender,
                dependency_tracker: None,
            },
            response_thread,
        )
    }

    fn leader_window_info(start_slot: Slot, parent_slot: Slot) -> LeaderWindowInfo {
        LeaderWindowInfo {
            start_slot,
            end_slot: last_of_consecutive_leader_slots(start_slot),
            parent_block: Block::new_unique(parent_slot),
            block_timer: Instant::now(),
        }
    }

    #[test]
    fn test_default_block_user_agent_fits_footer() {
        assert!(
            DEFAULT_BLOCK_USER_AGENT.len()
                <= solana_entry::block_component::MAX_BLOCK_USER_AGENT_LEN
        );
    }

    #[test]
    fn test_freshest_window_highest() {
        let selected = freshest_window_from_iter(
            Some(leader_window_info(8, 7)),
            [
                leader_window_info(16, 15),
                leader_window_info(12, 11),
                leader_window_info(4, 3),
            ],
        )
        .unwrap();

        assert_eq!(selected.start_slot, 16);
        assert_eq!(selected.parent_block.slot, 15);
    }

    #[test]
    fn test_freshest_window_tie() {
        let selected =
            freshest_window_from_iter(Some(leader_window_info(8, 7)), [leader_window_info(8, 6)])
                .unwrap();

        assert_eq!(selected.start_slot, 8);
        assert_eq!(selected.parent_block.slot, 6);
    }

    fn recv_update_parent_marker(entry_receiver: &Receiver<WorkingBankMessage>) -> UpdateParentV1 {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let timeout = deadline.saturating_duration_since(Instant::now());
            assert!(
                !timeout.is_zero(),
                "timed out waiting for UpdateParent marker"
            );
            let WorkingBankMessage { message, .. } = entry_receiver.recv_timeout(timeout).unwrap();
            let RecorderMessage::Marker(VersionedBlockMarker::V1(marker)) = message else {
                continue;
            };
            let Some(VersionedUpdateParent::V1(update_parent)) = marker.as_update_parent() else {
                continue;
            };
            return update_parent.clone();
        }
    }

    fn recv_rescheduled_transactions(
        receiver: &BankingPacketReceiver,
    ) -> Vec<VersionedTransaction> {
        let packet_batch = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        packet_batch
            .iter()
            .map(|packet| {
                wincode::deserialize::<VersionedTransaction>(
                    packet.data(..packet.meta().size).unwrap(),
                )
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn test_leader_bank_skips_stale_identity_and_recovers() {
        let old_identity = Pubkey::new_unique();
        let new_identity = Pubkey::new_unique();
        let parent_block_id = BlockId::new_unique();
        let fixture = TestFixture::new(old_identity, new_identity, Some(parent_block_id), (1, 1));
        let TestFixture {
            mut ctx,
            root_bank,
            entry_receiver,
            ..
        } = fixture;
        // A window for the new identity can arrive before the loop refreshes its cached identity.
        let err = produce_window(
            false,
            LeaderWindowInfo {
                parent_block: Block {
                    slot: 0,
                    block_id: parent_block_id,
                },
                ..leader_window_info(1, 0)
            },
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            StartLeaderError::LeaderIdentityMismatch { slot: 1, identity, leader }
                if identity == old_identity && leader == new_identity
        ));
        assert!(!ctx.poh_recorder.read().unwrap().has_bank());
        assert_eq!(
            ctx.poh_recorder.read().unwrap().start_bank_id(),
            root_bank.bank_id()
        );
        assert!(ctx.bank_forks.read().unwrap().get(1).is_none());
        assert!(entry_receiver.is_empty());
        assert!(ctx.record_receiver.is_shutdown());
        assert!(ctx.record_receiver.is_safe_to_restart());
        assert!(!ctx.exit.load(Ordering::Relaxed));

        // After refreshing the identity, a later window can still start a bank.
        ctx.my_pubkey = new_identity;
        ctx.alpenglow_slot_clock.update(AlpenglowSlotInfo {
            slot: 4,
            started_at: Instant::now(),
            slot_duration: Duration::from_millis(400),
            compensation_enabled: false,
        });
        refresh_next_leader_slot(&ctx);
        assert_eq!(
            ctx.poh_recorder
                .read()
                .unwrap()
                .shared_leader_state()
                .load()
                .next_leader_slot_range(),
            Some((4, 7))
        );
        ctx.alpenglow_slot_clock.update_leader(AlpenglowSlotInfo {
            slot: 4,
            started_at: Instant::now() - Duration::from_secs(2),
            slot_duration: Duration::from_millis(400),
            compensation_enabled: false,
        });
        refresh_next_leader_slot(&ctx);
        assert_eq!(
            ctx.poh_recorder
                .read()
                .unwrap()
                .shared_leader_state()
                .load()
                .next_leader_slot_range(),
            Some((8, 11))
        );

        let bank = start_leader_wait_for_parent_replay(
            &mut ctx,
            &mut SlotMetrics::new(4, false),
            AlpenglowSlotInfo::new(&root_bank, 4, Instant::now()),
            4,
            0,
            Some(parent_block_id),
            0,
        )
        .unwrap();
        assert_eq!(bank.slot(), 4);
        assert_eq!(bank.leader_id(), &new_identity);
        assert_eq!(
            ctx.bank_forks.read().unwrap().get(4).unwrap().bank_id(),
            bank.bank_id()
        );
        assert_eq!(
            ctx.poh_recorder.read().unwrap().bank().unwrap().bank_id(),
            bank.bank_id()
        );
        assert!(!ctx.record_receiver.is_shutdown());
        let WorkingBankMessage {
            bank: announced_bank,
            message,
            ..
        } = entry_receiver.try_recv().unwrap();
        assert_eq!(announced_bank.bank_id(), bank.bank_id());
        assert!(matches!(message, RecorderMessage::SlotStart));
    }

    #[test]
    fn test_reward_certs_requested_before_parent_replay() {
        let my_pubkey = Pubkey::new_unique();
        let fixture = TestFixture::new(my_pubkey, my_pubkey, None, (1, 1));
        let TestFixture {
            mut ctx,
            root_bank,
            reward_request_receiver,
            ..
        } = fixture;

        // Slot 12 opens a leader window, and its parent (slot 11) never finishes
        // replay. Only a few ms of the slot's budget are left.
        let slot = 12;
        let mut timing = AlpenglowSlotInfo::new(&root_bank, slot, Instant::now());
        timing.started_at = Instant::now()
            .checked_sub(recording_cutoff(&timing, slot) - Duration::from_millis(20))
            .unwrap();
        let err = produce_first_slot(false, &mut timing, Block::new_unique(slot - 1), &mut ctx)
            .unwrap_err();
        assert!(matches!(err, StartLeaderError::ReplayIsBehind(11, 12)));

        // The reward certs were already requested while we waited for the parent.
        let request = reward_request_receiver.try_recv().unwrap();
        assert_eq!(request.bank_slot, slot);

        // Same for a slot later in the window.
        let slot = 13;
        timing.started_at = Instant::now()
            .checked_sub(recording_cutoff(&timing, slot) - Duration::from_millis(20))
            .unwrap();
        let err = produce_intra_window_slot(&mut timing, slot, &mut ctx).unwrap_err();
        assert!(matches!(err, StartLeaderError::ReplayIsBehind(12, 13)));
        let request = reward_request_receiver.try_recv().unwrap();
        assert_eq!(request.bank_slot, slot);
    }

    #[test]
    fn test_abort_failed_working_bank() {
        let my_pubkey = Pubkey::new_unique();
        let fixture = TestFixture::new(my_pubkey, my_pubkey, None, (1, 1));
        let TestFixture {
            mut ctx, root_bank, ..
        } = fixture;

        create_and_insert_leader_bank(1, root_bank.clone(), 0, &mut ctx).unwrap();
        assert!(ctx.poh_recorder.read().unwrap().has_bank());
        assert!(ctx.bank_forks.read().unwrap().get(1).is_some());

        let bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        assert!(!bank.should_replay_from_blockstore());
        let in_flight_commit = bank.freeze_lock();
        ctx.record_receiver.shutdown();
        for _ in ctx.record_receiver.drain_after_shutdown() {}
        let (abort_started_sender, abort_started_receiver) = bounded(1024);
        let (abort_done_sender, abort_done_receiver) = bounded(1024);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                abort_started_sender.send(()).unwrap();
                abort_working_bank(&mut ctx, 1).unwrap();
                abort_done_sender.send(()).unwrap();
            });
            abort_started_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            assert!(
                abort_done_receiver
                    .recv_timeout(Duration::from_millis(50))
                    .is_err()
            );
            drop(in_flight_commit);
            abort_done_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
        });
        create_and_insert_leader_bank(1, root_bank, 0, &mut ctx).unwrap();
        assert!(ctx.poh_recorder.read().unwrap().has_bank());
        assert!(ctx.bank_forks.read().unwrap().get(1).is_some());

        abort_failed_working_bank(&mut ctx, 1).unwrap();
        assert!(!ctx.poh_recorder.read().unwrap().has_bank());
        assert!(ctx.bank_forks.read().unwrap().get(1).is_none());
        assert!(ctx.record_receiver.is_shutdown());
        assert!(ctx.record_receiver.is_safe_to_restart());
    }

    #[test]
    fn test_marker_send_clears_bank() {
        let my_pubkey = Pubkey::new_unique();
        let fixture = TestFixture::new(my_pubkey, my_pubkey, None, (2, 2));
        let TestFixture {
            mut ctx,
            root_bank,
            entry_receiver,
            ..
        } = fixture;
        let parent_bank = Bank::new_from_parent(
            root_bank,
            SlotLeader {
                id: my_pubkey,
                vote_address: Pubkey::new_unique(),
            },
            1,
        );
        parent_bank.freeze();
        ctx.bank_forks.write().unwrap().insert(parent_bank);
        let parent_bank = ctx.bank_forks.read().unwrap().get(1).unwrap();
        drop(entry_receiver);

        let err = create_and_insert_leader_bank(2, parent_bank, 0, &mut ctx).unwrap_err();
        assert!(matches!(
            err,
            StartLeaderError::PohRecorder(PohRecorderError::SendError(_))
        ));
        assert!(!ctx.poh_recorder.read().unwrap().has_bank());
        assert!(ctx.bank_forks.read().unwrap().get(2).is_none());
        assert!(ctx.record_receiver.is_shutdown());
        assert!(ctx.record_receiver.is_safe_to_restart());
    }

    #[test]
    fn test_moved_on_aborts() {
        let my_pubkey = Pubkey::new_unique();
        let fixture = TestFixture::new(my_pubkey, my_pubkey, None, (1, 1));
        let TestFixture {
            mut ctx,
            root_bank,
            record_sender,
            ..
        } = fixture;
        *ctx.highest_parent_ready.write().unwrap() = (2, Block::new_unique(0));

        create_and_insert_leader_bank(1, root_bank, 0, &mut ctx).unwrap();
        let bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        record_sender
            .try_send(Record::new(
                Hash::new_unique(),
                vec![versioned_transfer(1)],
                bank.bank_id(),
            ))
            .unwrap();

        let mut slot_metrics = SlotMetrics::new(1, true);
        let reward_cert_request = request_reward_certs(&ctx, &mut slot_metrics, 1).unwrap();
        let start = Instant::now();
        let mut timing = AlpenglowSlotInfo::new(&ctx.sharable_banks.root(), 1, start);
        let result = record_and_complete_block(
            &mut ctx,
            &mut slot_metrics,
            &mut timing,
            &bank,
            None,
            reward_cert_request,
            Duration::ZERO,
        );
        assert!(matches!(result, Err(PohRecorderError::WindowMovedOn(1))));
        assert!(start.elapsed() < Duration::from_millis(250));
        assert!(!ctx.poh_recorder.read().unwrap().has_bank());
        assert!(ctx.bank_forks.read().unwrap().get(1).is_none());
        assert!(ctx.record_receiver.is_shutdown());
        assert!(ctx.record_receiver.is_safe_to_restart());
    }

    fn setup_happy_leader_handover() -> (TestFixture, LeaderWindowInfo) {
        let my_pubkey = Pubkey::new_unique();
        let mut fixture =
            TestFixture::new(my_pubkey, my_pubkey, Some(BlockId::new_unique()), (4, 7));
        let parent_ready = leader_window_info(4, 3);
        let parent = Bank::new_from_parent(fixture.root_bank.clone(), SlotLeader::new_unique(), 3);
        parent.set_block_id(Some(parent_ready.parent_block.block_id));
        parent.freeze();
        let parent = fixture
            .ctx
            .bank_forks
            .write()
            .unwrap()
            .insert(parent)
            .clone_without_scheduler();
        create_and_insert_leader_bank(4, parent, 0, &mut fixture.ctx).unwrap();
        (fixture, parent_ready)
    }

    #[test]
    fn test_happy_leader_handover_keeps_legacy_cutoff() {
        let my_pubkey = Pubkey::new_unique();
        let genesis = create_genesis_config_with_leader(10_000, &my_pubkey, 1_000);
        let mut root = Bank::new_for_tests(&genesis.genesis_config);
        root.deactivate_feature(&agave_feature_set::flh_slot_time_compensation::id());
        root.set_block_id(Some(BlockId::new_unique()));
        let mut fixture = TestFixture::with_root(my_pubkey, my_pubkey, root, (4, 7));
        let ctx = &mut fixture.ctx;
        create_and_insert_leader_bank(4, fixture.root_bank.clone(), 0, ctx).unwrap();
        let bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        let mut parent_ready = leader_window_info(4, 0);
        parent_ready.parent_block.block_id = fixture.root_bank.block_id().unwrap();
        let mut optimistic_parent = Some(parent_ready.parent_block);
        let initial = AlpenglowSlotInfo::new(
            &fixture.root_bank,
            4,
            parent_ready.block_timer - Duration::from_millis(35),
        );
        assert!(!initial.compensation_enabled);
        let mut timing = initial;

        let action = process_parent_ready(
            ctx,
            &mut SlotMetrics::new(4, true),
            &mut timing,
            parent_ready,
            &bank,
            &mut optimistic_parent,
            &mut Vec::new(),
        )
        .unwrap();

        assert!(matches!(action, ParentReadyAction::KeepCutoff));
        assert!(optimistic_parent.is_none());
        assert_eq!(timing, initial);
        assert_eq!(ctx.alpenglow_slot_clock.load(), None);
    }

    #[test]
    fn test_happy_leader_handover_shifts_window_while_recording() {
        let (mut fixture, mut parent_ready) = setup_happy_leader_handover();
        let ctx = &mut fixture.ctx;
        let bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        let parent_ready_at = Instant::now() - Duration::from_millis(5);
        let optimistic_start = parent_ready_at - Duration::from_millis(35);
        let mut timing = AlpenglowSlotInfo::new(&fixture.root_bank, 4, optimistic_start);
        assert!(timing.compensation_enabled);
        assert!(!ctx.record_receiver.is_shutdown());
        ctx.alpenglow_slot_clock.update_leader(timing);

        parent_ready.block_timer = parent_ready_at;
        let mut optimistic_parent = Some(parent_ready.parent_block);
        let action = process_parent_ready(
            ctx,
            &mut SlotMetrics::new(4, true),
            &mut timing,
            parent_ready,
            &bank,
            &mut optimistic_parent,
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(optimistic_parent, None);
        assert!(!ctx.record_receiver.is_shutdown());
        assert_eq!(timing.started_at, parent_ready_at);
        let clock = ctx.alpenglow_slot_clock.load().unwrap();
        assert_eq!(clock.started_at, parent_ready_at);
        let slot_duration = Duration::from_nanos_u128(bank.ns_per_slot_at_slot(4));
        let first_slot = slot_duration - agave_votor::common::HANDOVER_COMPENSATION;
        assert_eq!(clock.first_slot_duration(), first_slot);
        let first_cutoff = first_slot - TIME_TO_COMPLETE_BLOCK_BROADCAST;
        assert!(matches!(
            action,
            ParentReadyAction::SetCutoff(cutoff) if cutoff == first_cutoff
        ));
        for slot in 4..=7 {
            assert_eq!(
                timing.started_at + recording_cutoff(&timing, slot),
                parent_ready_at + first_cutoff + slot_duration * (slot - 4) as u32
            );
        }
    }

    #[test]
    fn test_happy_leader_handover_resumes_recording() {
        let (mut fixture, mut parent_ready) = setup_happy_leader_handover();
        let ctx = &mut fixture.ctx;
        let bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        // Simulate an optimistic start before the root reflected activation.
        let mut timing = AlpenglowSlotInfo {
            compensation_enabled: false,
            ..AlpenglowSlotInfo::new(&bank, 4, Instant::now())
        };
        timing.started_at -= recording_cutoff(&timing, 4);
        ctx.alpenglow_slot_clock.update_leader(timing);
        shutdown_and_drain_record_receiver(&ctx.poh_recorder, &mut ctx.record_receiver, None)
            .unwrap();
        let mut optimistic_parent = Some(parent_ready.parent_block);
        let parent_ready_at = Instant::now();
        parent_ready.block_timer = parent_ready_at;

        let action = process_parent_ready(
            ctx,
            &mut SlotMetrics::new(4, true),
            &mut timing,
            parent_ready,
            &bank,
            &mut optimistic_parent,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(matches!(
            action,
            ParentReadyAction::SetCutoff(cutoff) if cutoff == recording_cutoff(&timing, 4)
        ));
        assert_eq!(optimistic_parent, None);
        assert!(timing.compensation_enabled);
        assert_eq!(timing.started_at, parent_ready_at);
        assert_eq!(
            ctx.alpenglow_slot_clock.load().unwrap().started_at,
            parent_ready_at
        );
        assert!(
            fixture
                .record_sender
                .try_send(Record::new(
                    Hash::new_unique(),
                    vec![versioned_transfer(1)],
                    bank.bank_id(),
                ))
                .is_ok()
        );
    }

    #[test]
    fn test_sad_leader_handover_same_parent_slot() {
        test_sad_leader_handover(1);
    }

    #[test]
    fn test_sad_leader_handover_different_parent_slot() {
        test_sad_leader_handover(3);
    }

    fn test_sad_leader_handover(optimistic_parent_slot: Slot) {
        let my_pubkey = Pubkey::new_unique();
        let fixture = TestFixture::new(my_pubkey, my_pubkey, Some(BlockId::new_unique()), (4, 7));
        let TestFixture {
            mut ctx,
            root_bank,
            entry_receiver,
            record_sender,
            leader_window_info_sender,
            banking_stage_receiver,
            ..
        } = fixture;
        let bank_forks = ctx.bank_forks.clone();

        let new_parent_slot = 1;
        let new_parent_block_id = BlockId::new_unique();
        let optimistic_parent_block_id = BlockId::new_unique();
        let optimistic_parent = Bank::new_from_parent_with_bank_forks(
            &bank_forks,
            root_bank.clone(),
            SlotLeader::new_unique(),
            optimistic_parent_slot,
        );
        optimistic_parent.register_unique_recent_blockhash_for_test();
        optimistic_parent.freeze();
        optimistic_parent.set_block_id(Some(optimistic_parent_block_id));
        let optimistic_parent_bank_id = optimistic_parent.bank_id();
        let optimistic_parent_blockhash = optimistic_parent.last_blockhash();

        let (entry_notification_sender, entry_notification_receiver) = bounded(1);
        let (transaction_status_sender, purge_response_thread) =
            transaction_history_purge_responder();
        ctx.entry_notification_sender = Some(entry_notification_sender);
        ctx.transaction_status_sender = Some(transaction_status_sender);
        *ctx.highest_parent_ready.write().unwrap() = (
            4,
            Block {
                slot: new_parent_slot,
                block_id: new_parent_block_id,
            },
        );

        let leader_slot = 4;
        create_and_insert_leader_bank(leader_slot, optimistic_parent, 0, &mut ctx).unwrap();
        let optimistic_bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        let optimistic_bank_id = optimistic_bank.bank_id();
        const ENTRY_BYTES_CONSUMED_BEFORE_HANDOVER: u64 = 1_024;
        optimistic_bank
            .entry_bytes_budget()
            .reserve(ENTRY_BYTES_CONSUMED_BEFORE_HANDOVER)
            .unwrap();
        assert_eq!(
            ctx.poh_recorder.read().unwrap().start_bank_id(),
            optimistic_parent_bank_id
        );

        let accumulated_tx = versioned_transfer(1);
        let drained_tx = versioned_transfer(2);
        record_sender
            .try_send(Record::new(
                Hash::new_unique(),
                vec![drained_tx.clone()],
                optimistic_bank_id,
            ))
            .unwrap();

        // The new parent arrives with the parent ready; when it replaces the optimistic parent at
        // the same slot, the optimistic parent is cleared first
        if optimistic_parent_slot == new_parent_slot {
            bank_forks
                .write()
                .unwrap()
                .clear_bank(optimistic_parent_slot, false);
        }
        let new_parent = Bank::new_from_parent_with_bank_forks(
            &bank_forks,
            root_bank.clone(),
            SlotLeader::new_unique(),
            new_parent_slot,
        );
        new_parent.register_unique_recent_blockhash_for_test();
        new_parent.freeze();
        new_parent.set_block_id(Some(new_parent_block_id));
        let new_parent_bank_id = new_parent.bank_id();
        assert_ne!(optimistic_parent_bank_id, new_parent_bank_id);
        assert_ne!(optimistic_parent_blockhash, new_parent.last_blockhash());

        let parent_ready_started_at = Instant::now();
        let parent_ready = LeaderWindowInfo {
            start_slot: leader_slot,
            end_slot: 7,
            parent_block: Block {
                slot: new_parent_slot,
                block_id: new_parent_block_id,
            },
            block_timer: parent_ready_started_at,
        };
        let mut timing = AlpenglowSlotInfo::new(&root_bank, leader_slot, Instant::now());
        let action = process_parent_ready(
            &mut ctx,
            &mut SlotMetrics::new(leader_slot, true),
            &mut timing,
            parent_ready,
            &optimistic_bank,
            &mut Some(Block {
                slot: optimistic_parent_slot,
                block_id: optimistic_parent_block_id,
            }),
            &mut vec![accumulated_tx.clone()],
        )
        .unwrap();
        let new_bank = ctx.poh_recorder.read().unwrap().bank().unwrap();
        assert!(timing.compensation_enabled);
        assert!(matches!(
            action,
            ParentReadyAction::SetCutoff(cutoff)
                if cutoff == recording_cutoff(&timing, leader_slot)
        ));

        let (purge_slot, purge_source, purge_input) = purge_response_thread.join().unwrap();
        assert_eq!(purge_slot, leader_slot);
        assert_eq!(purge_source, TransactionHistoryPurgeSource::LeaderWindow);
        let TransactionHistoryPurgeInput::Leader(purge_transactions) = purge_input else {
            panic!("expected leader transactions in purge request");
        };
        assert_eq!(
            purge_transactions.as_slice(),
            &[accumulated_tx.clone(), drained_tx.clone()]
        );

        assert_eq!(new_bank.slot(), leader_slot);
        assert_eq!(new_bank.parent_slot(), new_parent_slot);
        assert_eq!(
            new_bank.entry_bytes_budget().consumed(),
            0,
            "no entry bytes should have been consumed for the _new_ bank created due to the sad \
             leader handover"
        );
        assert!(
            new_bank
                .entry_bytes_budget()
                .reserve(new_bank.max_entry_bytes_per_slot() - ENTRY_BYTES_CONSUMED_BEFORE_HANDOVER)
                .is_ok()
        );
        assert!(new_bank.entry_bytes_budget().reserve(1).is_err());
        assert_eq!(new_bank.parent().unwrap().bank_id(), new_parent_bank_id);
        assert_eq!(
            ctx.poh_recorder.read().unwrap().start_bank_id(),
            new_parent_bank_id
        );
        let EntryNotification::UpdateParent(update_parent) =
            entry_notification_receiver.try_recv().unwrap()
        else {
            panic!("expected UpdateParent entry notification");
        };
        assert_eq!(
            update_parent,
            EntryUpdateParentInfo {
                slot: leader_slot,
                cleared_bank_id: optimistic_bank_id,
                parent_slot: new_parent_slot,
                parent_block_id: new_parent_block_id,
            }
        );
        assert_eq!(
            ctx.alpenglow_slot_clock.load().unwrap().started_at,
            parent_ready_started_at
        );
        assert_eq!(
            ctx.bank_forks
                .read()
                .unwrap()
                .get(leader_slot)
                .unwrap()
                .parent_slot(),
            new_parent_slot
        );
        assert_eq!(
            ctx.poh_recorder
                .read()
                .unwrap()
                .bank()
                .unwrap()
                .parent_slot(),
            new_parent_slot
        );

        let update_parent = recv_update_parent_marker(&entry_receiver);
        assert_eq!(update_parent.new_parent_slot, new_parent_slot);
        assert_eq!(update_parent.new_parent_block_id, new_parent_block_id);

        let rescheduled = recv_rescheduled_transactions(&banking_stage_receiver);
        assert_eq!(rescheduled.len(), 2);
        assert!(rescheduled.contains(&accumulated_tx));
        assert!(rescheduled.contains(&drained_tx));

        let child_bank =
            Bank::new_from_parent(new_bank.clone(), SlotLeader::new_unique(), leader_slot + 1);
        assert_eq!(
            child_bank.entry_bytes_budget().bank_limit(),
            child_bank.max_entry_bytes_per_slot(),
            "bytes used before the handover should not reduce the next slot's budget"
        );

        drop(leader_window_info_sender);
    }
}
