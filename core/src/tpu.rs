//! The `tpu` module implements the Transaction Processing Unit, a
//! multi-stage transaction processing pipeline in software.

use {
    crate::{
        admin_rpc_post_init::{KeyUpdaterType, KeyUpdaters},
        banking_channels::Channels,
        banking_stage::{
            BankingControlMsg, BankingStage, BankingStageHandle,
            transaction_scheduler::scheduler_controller::SchedulerConfig,
        },
        fetch_stage::FetchStage,
        forwarding_stage::{
            ForwardAddressGetter, ForwardingClientConfig, SpawnForwardingStageResult,
            spawn_forwarding_stage,
        },
        scheduler_bindings_server::BindingsGuard,
        sigverify_stage::SigVerifyStage,
        staked_nodes_updater_service::StakedNodesUpdaterService,
        tpu_entry_notifier::TpuEntryNotifier,
        validator::{BlockProductionMethod, GeneratorConfig},
    },
    agave_banking_stage_ingress_types::SchedulerPriorityFloor,
    agave_jemalloc::group::ArenaGroup,
    agave_votor::{event::VotorEventSender, slot_clock::SharedAlpenglowSlotClock},
    agave_xdp::transmitter::XdpSender,
    crossbeam_channel::{Receiver, bounded},
    solana_gossip::cluster_info::ClusterInfo,
    solana_keypair::Keypair,
    solana_ledger::{blockstore::Blockstore, entry_notifier_service::EntryNotifierSender},
    solana_net_utils::quic_socket::into_quic_sockets,
    solana_poh::{
        poh_recorder::{PohRecorder, WORKING_BANK_CHANNEL_CAPACITY, WorkingBankMessage},
        transaction_recorder::TransactionRecorder,
    },
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank_forks::BankForks, prioritization_fee_cache::PrioritizationFeeCache,
        transaction_execution::TransactionStatusSender,
    },
    solana_streamer::{
        quic::{SpawnServerResult, SwQosQuicStreamerConfig, spawn_stake_weighted_qos_server},
        streamer::StakedNodes,
    },
    solana_turbine::{XdpSender as TurbineXdpSender, broadcast_stage::BroadcastStage},
    std::{
        collections::{HashMap, HashSet},
        net::{Ipv4Addr, UdpSocket},
        num::NonZeroUsize,
        path::PathBuf,
        sync::{Arc, RwLock, atomic::AtomicBool},
        thread::{self, JoinHandle},
    },
    tokio::sync::mpsc,
    tokio_util::sync::CancellationToken,
};

pub struct TpuSockets {
    pub broadcast: Vec<UdpSocket>,
    pub transactions_quic: Vec<UdpSocket>,
    pub transactions_forwards_quic: Vec<UdpSocket>,
    /// Retained until callers no longer provide the legacy vote-forwarding socket.
    pub vote_forwarding_client: UdpSocket,
}

/// Size of the channel between streamer and TPU sigverify stage. The values have been selected to
/// be conservative max of obsersed on mnb during high-load events.
const TPU_CHANNEL_SIZE: usize = 50_000;

/// Size of the channel between the TPU forwards streamer and the fetch stage.
/// Mirrors `TPU_CHANNEL_SIZE`; the streamer uses `try_send`, so an over-full
/// channel drops packets (tracked via streamer metrics) rather than blocking.
const TPU_FORWARD_CHANNEL_SIZE: usize = 50_000;

pub struct Tpu {
    fetch_stage: FetchStage,
    sigverify_stage: SigVerifyStage,
    banking_stage: BankingStageHandle,
    scheduler_bindings_ipc_socket_guard: Option<BindingsGuard>,
    forwarding_stage: JoinHandle<()>,
    broadcast_stage: BroadcastStage,
    tpu_quic_t: thread::JoinHandle<()>,
    tpu_forwards_quic_t: thread::JoinHandle<()>,
    tpu_entry_notifier: Option<TpuEntryNotifier>,
    staked_nodes_updater_service: StakedNodesUpdaterService,
}

impl Tpu {
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_client(
        cluster_info: &Arc<ClusterInfo>,
        poh_recorder: &Arc<RwLock<PohRecorder>>,
        transaction_recorder: TransactionRecorder,
        entry_receiver: Receiver<WorkingBankMessage>,
        sockets: TpuSockets,
        transaction_status_sender: Option<TransactionStatusSender>,
        entry_notification_sender: Option<EntryNotifierSender>,
        blockstore: Arc<Blockstore>,
        leader_schedule_cache: Arc<solana_ledger::leader_schedule_cache::LeaderScheduleCache>,
        turbine_xdp_sender: Option<TurbineXdpSender>,
        quic_xdp_sender: Option<(XdpSender, Ipv4Addr)>,
        exit: Arc<AtomicBool>,
        shred_version: u16,
        bank_forks: Arc<RwLock<BankForks>>,
        alpenglow_slot_clock: SharedAlpenglowSlotClock,
        tpu_forwarding_client_config: ForwardingClientConfig,
        keypair: &Keypair,
        log_messages_bytes_limit: Option<usize>,
        staked_nodes: &Arc<RwLock<StakedNodes>>,
        shared_staked_nodes_overrides: Arc<RwLock<HashMap<Pubkey, u64>>>,
        banking_channels: Channels,
        tpu_quic_server_config: SwQosQuicStreamerConfig,
        tpu_fwd_quic_server_config: SwQosQuicStreamerConfig,
        prioritization_fee_cache: Option<Arc<PrioritizationFeeCache>>,
        tpu_sigverify_threads: NonZeroUsize,
        block_production_method: BlockProductionMethod,
        block_production_num_workers: NonZeroUsize,
        block_production_scheduler_config: SchedulerConfig,
        worker_thread_arenas: Option<Arc<ArenaGroup>>,
        filter_keys: Arc<HashSet<Pubkey>>,
        enable_block_production_forwarding: bool,
        _generator_config: Option<GeneratorConfig>, /* vestigial code for replay invalidator */
        key_notifiers: Arc<RwLock<KeyUpdaters>>,
        banking_control_receiver: mpsc::Receiver<BankingControlMsg>,
        scheduler_bindings: (PathBuf, mpsc::Sender<BankingControlMsg>),
        cancel: CancellationToken,
        votor_event_sender: VotorEventSender,
    ) -> Self {
        let TpuSockets {
            broadcast: broadcast_sockets,
            transactions_quic: transactions_quic_sockets,
            transactions_forwards_quic: transactions_forwards_quic_sockets,
            vote_forwarding_client: _vote_forwarding_client,
        } = sockets;

        let (packet_sender, packet_receiver) = agave_wake_channel::bounded(TPU_CHANNEL_SIZE);
        let (forwarded_packet_sender, forwarded_packet_receiver) =
            bounded(TPU_FORWARD_CHANNEL_SIZE);
        let shared_leader_state = poh_recorder.read().unwrap().shared_leader_state();
        let fetch_stage = FetchStage::new(
            &packet_sender,
            forwarded_packet_receiver,
            shared_leader_state,
            alpenglow_slot_clock.clone(),
        );

        let staked_nodes_updater_service = StakedNodesUpdaterService::new(
            exit.clone(),
            bank_forks.clone(),
            staked_nodes.clone(),
            shared_staked_nodes_overrides,
        );

        let Channels {
            non_vote_sender: transaction_sender,
            non_vote_receiver: transaction_receiver,
            ..
        } = banking_channels;

        // Streamer for TPU
        let transactions_quic_sockets =
            into_quic_sockets(transactions_quic_sockets, quic_xdp_sender.as_ref());
        let SpawnServerResult {
            endpoints: _,
            thread: tpu_quic_t,
            key_updater,
        } = spawn_stake_weighted_qos_server(
            "solQuicTpu",
            "quic_streamer_tpu",
            transactions_quic_sockets,
            keypair,
            packet_sender,
            staked_nodes.clone(),
            tpu_quic_server_config.quic_streamer_config,
            tpu_quic_server_config.qos_config,
            cancel.clone(),
        )
        .unwrap();

        // Streamer for TPU forward
        let transactions_forwards_quic_sockets =
            into_quic_sockets(transactions_forwards_quic_sockets, quic_xdp_sender.as_ref());
        let SpawnServerResult {
            endpoints: _,
            thread: tpu_forwards_quic_t,
            key_updater: forwards_key_updater,
        } = spawn_stake_weighted_qos_server(
            "solQuicTpuFwd",
            "quic_streamer_tpu_forwards",
            transactions_forwards_quic_sockets,
            keypair,
            forwarded_packet_sender,
            staked_nodes.clone(),
            tpu_fwd_quic_server_config.quic_streamer_config,
            tpu_fwd_quic_server_config.qos_config,
            cancel,
        )
        .unwrap();

        let (forward_stage_sender, forward_stage_receiver) = bounded(50_000);

        // Shared between sigverify and scheduler. The scheduler publishes
        // a priority floor under saturation; sigverify reads it and drops
        // below-floor packets ahead of signature verification.
        let scheduler_priority_floor = Arc::new(SchedulerPriorityFloor::new());

        let sigverify_stage = SigVerifyStage::new(
            packet_receiver,
            transaction_sender,
            forward_stage_sender.clone(),
            tpu_sigverify_threads,
            enable_block_production_forwarding,
            bank_forks.read().unwrap().sharable_banks(),
            Some(scheduler_priority_floor.clone()),
        );

        let banking_stage = BankingStage::new_num_threads(
            block_production_method,
            poh_recorder.clone(),
            transaction_recorder,
            transaction_receiver,
            banking_control_receiver,
            block_production_num_workers,
            block_production_scheduler_config,
            worker_thread_arenas,
            transaction_status_sender,
            log_messages_bytes_limit,
            bank_forks.clone(),
            alpenglow_slot_clock.clone(),
            prioritization_fee_cache,
            filter_keys,
            scheduler_priority_floor,
        );

        #[cfg(unix)]
        let scheduler_bindings_ipc_socket_guard = {
            let (path, banking_control_sender) = scheduler_bindings;
            Some(super::scheduler_bindings_server::spawn(
                &path,
                banking_control_sender,
            ))
        };
        #[cfg(not(unix))]
        let scheduler_bindings_ipc_socket_guard = {
            let _ = scheduler_bindings;
            None
        };

        let sharable_banks = bank_forks.read().unwrap().sharable_banks();
        let SpawnForwardingStageResult {
            join_handle: forwarding_stage,
            client_updater,
        } = spawn_forwarding_stage(
            forward_stage_receiver,
            tpu_forwarding_client_config,
            sharable_banks.clone(),
            ForwardAddressGetter::new(
                cluster_info.clone(),
                leader_schedule_cache.clone(),
                sharable_banks,
                alpenglow_slot_clock,
            ),
        );

        let (entry_receiver, tpu_entry_notifier) =
            if let Some(entry_notification_sender) = entry_notification_sender {
                // Preserve every message while bounding memory. If BroadcastStage falls behind,
                // the notifier blocks here and propagates backpressure to PohRecorder.
                let (broadcast_message_sender, broadcast_message_receiver) =
                    bounded(WORKING_BANK_CHANNEL_CAPACITY);
                let tpu_entry_notifier = TpuEntryNotifier::new(
                    entry_receiver,
                    entry_notification_sender,
                    broadcast_message_sender,
                    exit.clone(),
                );
                (broadcast_message_receiver, Some(tpu_entry_notifier))
            } else {
                (entry_receiver, None)
            };

        let broadcast_stage = BroadcastStage::new(
            broadcast_sockets,
            cluster_info.clone(),
            entry_receiver,
            exit,
            blockstore,
            bank_forks,
            leader_schedule_cache,
            shred_version,
            turbine_xdp_sender,
            votor_event_sender,
        );

        let mut key_notifiers = key_notifiers.write().unwrap();
        key_notifiers.add(KeyUpdaterType::Tpu, key_updater);
        key_notifiers.add(KeyUpdaterType::TpuForwards, forwards_key_updater);
        key_notifiers.add(KeyUpdaterType::Forward, client_updater);

        Self {
            fetch_stage,
            sigverify_stage,
            banking_stage,
            scheduler_bindings_ipc_socket_guard,
            forwarding_stage,
            broadcast_stage,
            tpu_quic_t,
            tpu_forwards_quic_t,
            tpu_entry_notifier,
            staked_nodes_updater_service,
        }
    }

    pub fn join(self) -> thread::Result<()> {
        drop(self.scheduler_bindings_ipc_socket_guard);
        let results = vec![
            self.fetch_stage.join(),
            self.sigverify_stage.join(),
            self.banking_stage.join(),
            self.forwarding_stage.join(),
            self.staked_nodes_updater_service.join(),
            self.tpu_quic_t.join(),
            self.tpu_forwards_quic_t.join(),
        ];
        let broadcast_result = self.broadcast_stage.join();
        for result in results {
            result?;
        }
        if let Some(tpu_entry_notifier) = self.tpu_entry_notifier {
            tpu_entry_notifier.join()?;
        }
        broadcast_result?;
        Ok(())
    }
}
