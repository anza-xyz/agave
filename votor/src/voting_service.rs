use {
    crate::{
        common::nonblocking_send,
        vote_history::{VoteHistory, VoteHistoryError},
        vote_history_storage::{SavedVoteHistoryVersions, VoteHistoryStorage},
        voting_service::stats::Stats,
    },
    agave_bls_sigverify::rewards::{RewardInput, rewards_wants_vote},
    agave_votor_messages::{
        certificate::Certificate, consensus_message::VoteMessage,
        reward_certificate::NUM_SLOTS_FOR_REWARD, vote::Vote, wire::VersionedWireConsensusMessage,
    },
    agave_votor_transport::endpoint::EgressMessage,
    bytes::Bytes,
    crossbeam_channel::{Receiver, RecvTimeoutError, Sender},
    solana_clock::Slot,
    solana_gossip::cluster_info::ClusterInfo,
    solana_ledger::leader_schedule_cache::LeaderScheduleCache,
    solana_measure::measure_us,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank_forks::SharableBanks, slot_params::slot_time_feature_gates,
        validated_block_finalization::ValidatedBlockFinalizationCert,
    },
    solana_streamer::{evicting_sender::EvictingSender, streamer::ChannelSend},
    std::{
        collections::{BTreeMap, HashSet},
        ops::Bound::{Excluded, Included, Unbounded},
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, Builder, JoinHandle},
        time::{Duration, Instant},
    },
    tokio::sync::mpsc::{self, error::TrySendError},
};

mod stats;

/// Max new packets per slot in steady state:
/// - Notarize + Finalize votes
/// - NotarizeFallback + Notarize + FastFinalize + Finalize certificates
const NEW_PACKETS_PER_SLOT: usize = 6;

/// The amount of packets we should send per second from the standstill queue
const STANDSTILL_REFRESH_BATCH_SIZE: usize = 20;

/// The packets per second an honest node produces at `slot_duration`.
///
/// `NEW_PACKETS_PER_SLOT` for every slot in a second, plus the standstill refresh
/// budget:
///
/// `pps = NEW_PACKETS_PER_SLOT * 1_000 / slot_duration_ms + STANDSTILL_REFRESH_BATCH_SIZE`
fn rate_limit_pps_for_slot_duration(slot_duration: Duration) -> usize {
    const MS_IN_SEC: usize = 1_000;

    let slot_ms = slot_duration.as_millis();
    assert!(slot_ms > 0, "slot duration must be at least 1ms");

    let new_packets_per_second = NEW_PACKETS_PER_SLOT
        .saturating_mul(MS_IN_SEC)
        .div_ceil(slot_ms.try_into().expect("slot_ms can't exceed usize::MAX"));

    new_packets_per_second.saturating_add(STANDSTILL_REFRESH_BATCH_SIZE)
}

/// The maximum amount of packets per second we expect from an honest node.
/// Calculated based on the min slot duration from `slot_time_feature_gates`.
pub fn votor_rate_limit_pps() -> usize {
    // The shortest slot duration the runtime can run at, across every slot-time
    // reduction feature.
    let min_slot_duration = slot_time_feature_gates()
        .iter()
        .min_by_key(|(_, params)| params.ns_per_slot())
        .map(|(_, params)| Duration::from_nanos_u128(params.ns_per_slot()))
        .expect("slot_time_feature_gates is never empty");

    rate_limit_pps_for_slot_duration(min_slot_duration)
}

pub struct VotingService {
    handler: JoinHandle<()>,
    // hold on to the send side of the channel till the struct is dropped.  Otherwise, the receiver
    // may panic.
    _egress_guard: mpsc::Sender<EgressMessage>,
}

impl VotingService {
    pub const NAME: &str = "VotingService";

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        exit: Arc<AtomicBool>,
        exit_backpressure: Option<Arc<AtomicBool>>,
        sharable_banks: SharableBanks,
        bls_receiver: Receiver<BLSOp>,
        own_vote_sender: EvictingSender<VoteMessage>,
        own_reward_sender: Sender<RewardInput>,
        cluster_info: Arc<ClusterInfo>,
        egress: mpsc::Sender<EgressMessage>,
        leader_schedule_cache: Arc<LeaderScheduleCache>,
        highest_finalized: Arc<RwLock<Option<ValidatedBlockFinalizationCert>>>,
        vote_history_storage: Arc<dyn VoteHistoryStorage>,
    ) -> Self {
        let ctx = VotingServiceContext::new(
            exit,
            exit_backpressure,
            sharable_banks,
            bls_receiver,
            own_vote_sender,
            own_reward_sender,
            cluster_info,
            egress.clone(),
            leader_schedule_cache,
            highest_finalized,
            vote_history_storage,
        );
        let handler = Builder::new()
            .name("solVotorVoteSvc".to_string())
            .spawn(move || {
                info!("{} has started", Self::NAME);
                ctx.run();
                info!("{} has stopped", Self::NAME);
            })
            .unwrap();
        Self {
            handler,
            _egress_guard: egress,
        }
    }

    pub fn join(self) -> thread::Result<()> {
        self.handler.join()
    }
}

/// How often we should refresh messages from the standstill queue
const STANDSTILL_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Delays, relative to the broadcast, of the extra copies of reward votes
/// (Notarize or Skip) sent to the leader that builds its reward certificate.
///
/// These were picked mostly empirically, based on measurements.
const REWARD_VOTE_COPY_DELAYS: [Duration; 3] = [
    Duration::from_millis(400), // do not retry immediately, let congestion dissipate
    Duration::from_millis(800),
    Duration::from_millis(1200), // 1600 ms is cutoff for when reward leader is making its block
];

/// Cap on pending reward vote copies (not votes). Bounds the cost of scanning
/// `pending` during e.g. replay/catchup, where many votes may be cast in a short burst.
const MAX_PENDING_REWARD_VOTE_COPIES: usize = 128;

/// A pending copy of one of our reward votes.
struct RewardVoteCopy {
    due: Instant,
    /// Leader of the slot that builds the reward certificate for the vote.
    reward_leader: Pubkey,
    message: Bytes,
}

/// Copies of our own reward votes waiting to be sent to their reward leaders.
///
/// Holds at most `REWARD_VOTE_COPY_DELAYS.len()` entries per vote cast.
#[derive(Default)]
struct RewardVoteCopies {
    pending: Vec<RewardVoteCopy>,
}

impl RewardVoteCopies {
    /// Schedule copies of `message` for the leader that builds the reward certificate
    /// for `vote`, if `vote` counts towards rewards and that leader is not us.
    fn schedule(
        &mut self,
        vote: &Vote,
        message: &Bytes,
        my_pubkey: Pubkey,
        leader_schedule_cache: &LeaderScheduleCache,
    ) {
        if !vote.counts_for_rewards() {
            return;
        }
        let reward_slot = vote.slot().saturating_add(NUM_SLOTS_FOR_REWARD);
        let Some(reward_leader) = leader_schedule_cache.slot_leader_at(reward_slot, None) else {
            return;
        };
        // Our own votes do not get lost
        if reward_leader.id == my_pubkey {
            return;
        }
        if self
            .pending
            .len()
            .saturating_add(REWARD_VOTE_COPY_DELAYS.len())
            > MAX_PENDING_REWARD_VOTE_COPIES
        {
            return;
        }
        let now = Instant::now();
        self.pending
            .extend(REWARD_VOTE_COPY_DELAYS.iter().map(|delay| {
                RewardVoteCopy {
                    due: now
                        .checked_add(*delay)
                        .expect("copy delays are sub-second and cannot overflow Instant"),
                    reward_leader: reward_leader.id,
                    message: message.clone(),
                }
            }));
    }

    /// Send every copy that is due. In standstill all pending copies are dropped
    /// to stay within the rate budget.
    fn send_due(&mut self, in_standstill: bool, egress: &mpsc::Sender<EgressMessage>) {
        if in_standstill {
            self.pending.clear();
            return;
        }
        let now = Instant::now();
        self.pending.retain(|copy| {
            if copy.due > now {
                return true;
            }
            send_to_egress(
                egress,
                EgressMessage::Unicast {
                    peer: copy.reward_leader,
                    message: copy.message.clone(),
                },
            );
            false
        });
    }

    /// When the next copy is due, if any are pending.
    fn next_due(&self) -> Option<Instant> {
        self.pending.iter().map(|copy| copy.due).min()
    }
}

#[derive(Debug)]
pub enum BLSOp {
    /// Loads the vote history and returns it on the provided channel.
    LoadVoteHistory {
        pubkey: Pubkey,
        reply_sender: Sender<Result<Box<VoteHistory>, VoteHistoryError>>,
    },
    /// Persists the vote history to disk; sends the vote to own consensus pool; optionally sends
    /// to own's reward container; and broadcasts to all the validators.
    PushVote {
        vote_message: Arc<VoteMessage>,
        saved_vote_history: Box<SavedVoteHistoryVersions>,
    },
    /// Broadcasts the certificates.
    PushCertificates { certificates: Vec<Arc<Certificate>> },
    /// Persists the vote history to disk and broadcasts the votes to all the validators.
    RefreshVotes {
        votes: Vec<Arc<VoteMessage>>,
        saved_vote_history: Box<SavedVoteHistoryVersions>,
    },
    /// Broadcasts the certificates to all the validators.
    RefreshCertificates { certificates: Vec<Arc<Certificate>> },
}

#[derive(Debug)]
/// Maintains a map of messages since the last finalization if we are in standstill.
/// This queue is used to refresh the next `STANDSTILL_REFRESH_BATCH_SIZE` messages
/// every `STANDSTILL_REFRESH_INTERVAL`.
///
/// When we are not in standstill the queue will be cleared as it's prune by the highest
/// finalized slot.
struct StandstillRefreshQueue {
    messages: BTreeMap<Slot, HashSet<VersionedWireConsensusMessage>>,
    last_refresh: Instant,
    cursor: Slot,
}

impl Default for StandstillRefreshQueue {
    fn default() -> Self {
        Self {
            messages: BTreeMap::default(),
            last_refresh: Instant::now(),
            cursor: 0,
        }
    }
}

impl StandstillRefreshQueue {
    fn insert(&mut self, message: VersionedWireConsensusMessage) {
        let slot = message.slot();
        self.messages.entry(slot).or_default().insert(message);
    }

    /// Prune any state less than or equal to the highest finalized slot.
    fn prune(&mut self, highest_finalized_slot: Slot) {
        self.messages
            .retain(|slot, _| *slot > highest_finalized_slot);
        if self.cursor <= highest_finalized_slot {
            self.cursor = highest_finalized_slot;
        }
    }

    fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Calls `handle_message` for up to the next `limit` messages from the queue,
    /// updating the cursor as necessary.
    fn for_next_n_messages(
        &mut self,
        limit: usize,
        mut handle_message: impl FnMut(&VersionedWireConsensusMessage),
    ) -> usize {
        if limit == 0 || self.is_empty() {
            return 0;
        }

        let mut processed = 0usize;
        let starting_cursor = self.cursor;
        let mut reached_end = true;
        for (slot, slot_messages) in self.messages.range((Excluded(self.cursor), Unbounded)) {
            if limit.saturating_sub(processed) < slot_messages.len() {
                // We cannot process this batch as it would put us over the limit
                if processed == 0 {
                    // However this is the very first batch! This should never happen
                    // as the maximum number of possible votes & certificates for a slot is < 20.
                    // But here we are, to avoid stalling the queue completely allow us to progress
                    // at the risk of being rate limited
                    error!(
                        "First slot batch in the standstill queue exceeds votor rate limit: \
                         {slot_messages:?}"
                    );
                } else {
                    reached_end = false;
                    break;
                }
            }

            processed = processed.saturating_add(slot_messages.len());
            self.cursor = *slot;
            for message in slot_messages {
                handle_message(message);
            }
        }

        if reached_end && processed < limit && starting_cursor != 0 {
            self.cursor = 0;
            for (slot, slot_messages) in self
                .messages
                .range((Excluded(0), Included(starting_cursor)))
            {
                if limit.saturating_sub(processed) < slot_messages.len() {
                    break;
                }

                processed = processed.saturating_add(slot_messages.len());
                self.cursor = *slot;
                for message in slot_messages {
                    handle_message(message);
                }
            }
        }

        processed
    }

    /// Whether enough time has passed to refresh messages in the queue
    fn should_refresh(&self) -> bool {
        self.last_refresh.elapsed() >= STANDSTILL_REFRESH_INTERVAL
    }

    /// Reset the refresh timer
    fn reset_refresh_timer(&mut self) {
        self.last_refresh = Instant::now();
    }

    #[cfg(test)]
    fn next_messages(&mut self, limit: usize) -> Vec<(Slot, VersionedWireConsensusMessage)> {
        let mut messages = Vec::new();
        self.for_next_n_messages(limit, |message| {
            messages.push((message.slot(), message.clone()));
        });
        messages
    }
}

struct VotingServiceContext {
    exit: Arc<AtomicBool>,
    exit_backpressure: Option<Arc<AtomicBool>>,
    sharable_banks: SharableBanks,
    bls_receiver: Receiver<BLSOp>,
    own_vote_sender: EvictingSender<VoteMessage>,
    own_reward_sender: Sender<RewardInput>,
    cluster_info: Arc<ClusterInfo>,
    egress: mpsc::Sender<EgressMessage>,
    leader_schedule_cache: Arc<LeaderScheduleCache>,
    highest_finalized: Arc<RwLock<Option<ValidatedBlockFinalizationCert>>>,
    vote_history_storage: Arc<dyn VoteHistoryStorage>,
    standstill_queue: StandstillRefreshQueue,
    reward_vote_copies: RewardVoteCopies,
    stats: Stats,
}

impl VotingServiceContext {
    #[allow(clippy::too_many_arguments)]
    fn new(
        exit: Arc<AtomicBool>,
        exit_backpressure: Option<Arc<AtomicBool>>,
        sharable_banks: SharableBanks,
        bls_receiver: Receiver<BLSOp>,
        own_vote_sender: EvictingSender<VoteMessage>,
        own_reward_sender: Sender<RewardInput>,
        cluster_info: Arc<ClusterInfo>,
        egress: mpsc::Sender<EgressMessage>,
        leader_schedule_cache: Arc<LeaderScheduleCache>,
        highest_finalized: Arc<RwLock<Option<ValidatedBlockFinalizationCert>>>,
        vote_history_storage: Arc<dyn VoteHistoryStorage>,
    ) -> Self {
        Self {
            exit,
            exit_backpressure,
            sharable_banks,
            standstill_queue: StandstillRefreshQueue::default(),
            reward_vote_copies: RewardVoteCopies::default(),
            bls_receiver,
            own_vote_sender,
            own_reward_sender,
            cluster_info,
            egress,
            leader_schedule_cache,
            highest_finalized,
            vote_history_storage,
            stats: Stats::default(),
        }
    }

    fn run(mut self) {
        if let Some(exit_backpressure) = &self.exit_backpressure {
            exit_backpressure.store(true, Ordering::Relaxed);
        }
        loop {
            self.maybe_handle_standstill_queue();
            // The standstill queue is only populated while in standstill.
            let in_standstill = !self.standstill_queue.is_empty();
            self.reward_vote_copies
                .send_due(in_standstill, &self.egress);

            let timeout =
                self.reward_vote_copies
                    .next_due()
                    .map_or(STANDSTILL_REFRESH_INTERVAL, |due| {
                        due.saturating_duration_since(Instant::now())
                            .min(STANDSTILL_REFRESH_INTERVAL)
                    });
            let bls_op = match self.bls_receiver.recv_timeout(timeout) {
                Ok(bls_op) => bls_op,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => continue,
            };
            if let Err(e) = self.handle_bls_op(bls_op) {
                error!(
                    "storing vote history failed with {e}. Consider using `--wait-to-vote-slot` \
                     when restarting.",
                );
                break;
            }
            self.stats.maybe_report();
        }
        self.exit.store(true, Ordering::Relaxed);
        if let Some(exit_backpressure) = &self.exit_backpressure {
            exit_backpressure.store(false, Ordering::Relaxed);
        }
    }

    /// If more than 1 second has passed, prune and send out messages from the queue.
    fn maybe_handle_standstill_queue(&mut self) {
        if !self.standstill_queue.should_refresh() {
            return;
        }

        if self.standstill_queue.is_empty() {
            self.standstill_queue.reset_refresh_timer();
            return;
        }

        let mut num_sent_messages = 0usize;

        let highest_finalized_slot_and_certs = {
            let highest_finalized = self.highest_finalized.read().unwrap();
            highest_finalized
                .as_ref()
                .map(|hf| (hf.slot(), hf.clone_certificates()))
        };

        if let Some((highest_finalized_slot, certificates)) = highest_finalized_slot_and_certs {
            self.standstill_queue.prune(highest_finalized_slot.slot());

            // Refresh the latest finalization (either Finalize + Notarize or FastFinalize)
            for certificate in certificates {
                let message = VersionedWireConsensusMessage::new_from_cert(
                    certificate,
                    self.cluster_info.my_shred_version(),
                );
                broadcast_consensus_message(&self.egress, &message);
                num_sent_messages = num_sent_messages.saturating_add(1);
            }
        }

        // Refresh the next messages from the queue while adhering to the budget
        let remaining_budget = STANDSTILL_REFRESH_BATCH_SIZE.saturating_sub(num_sent_messages);
        self.standstill_queue
            .for_next_n_messages(remaining_budget, |message| {
                broadcast_consensus_message(&self.egress, message);
            });

        self.standstill_queue.reset_refresh_timer();
    }

    fn handle_push_vote(
        &mut self,
        vote_message: Arc<VoteMessage>,
        saved_vote_history: Box<SavedVoteHistoryVersions>,
    ) -> Result<(), VoteHistoryError> {
        let vote_message = Arc::unwrap_or_clone(vote_message);
        let (_, store_us) = measure_us!(self.vote_history_storage.store(&saved_vote_history)?);
        let channel_name = "own_vote_sender";
        let my_pubkey = &self.cluster_info.id();
        match self.own_vote_sender.try_send(vote_message.clone()) {
            Ok(()) => (),
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                warn!(
                    "{my_pubkey}: evicting channel \"{channel_name}\" was full, dropped old vote"
                );
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                return Err(VoteHistoryError::WorkerDisconnected);
            }
        }
        let root_slot = self.sharable_banks.root().slot();
        if rewards_wants_vote(
            my_pubkey,
            &self.leader_schedule_cache,
            root_slot,
            &vote_message.vote,
        ) {
            let msg = RewardInput::Own(vote_message.clone());
            nonblocking_send(my_pubkey, &self.own_reward_sender, msg, "own_reward_sender")
                .map_err(|_| VoteHistoryError::WorkerDisconnected)?;
        }
        let vote_kind = vote_message.vote;
        let msg = VersionedWireConsensusMessage::new_from_vote(
            vote_message,
            self.cluster_info.my_shred_version(),
        );
        if let Some(buf) = broadcast_consensus_message(&self.egress, &msg) {
            self.reward_vote_copies.schedule(
                &vote_kind,
                &buf,
                self.cluster_info.id(),
                &self.leader_schedule_cache,
            );
        }
        self.stats.vote_history_store_us.add_sample(store_us);
        Ok(())
    }

    fn handle_bls_op(&mut self, bls_op: BLSOp) -> Result<(), VoteHistoryError> {
        match bls_op {
            BLSOp::LoadVoteHistory {
                pubkey,
                reply_sender,
            } => {
                let _ = reply_sender.send(
                    VoteHistory::restore(self.vote_history_storage.as_ref(), &pubkey).map(Box::new),
                );
            }
            BLSOp::PushVote {
                vote_message,
                saved_vote_history,
            } => return self.handle_push_vote(vote_message, saved_vote_history),
            BLSOp::PushCertificates { certificates } => {
                for certificate in certificates {
                    let msg = VersionedWireConsensusMessage::new_from_cert(
                        Arc::unwrap_or_clone(certificate),
                        self.cluster_info.my_shred_version(),
                    );
                    broadcast_consensus_message(&self.egress, &msg);
                }
            }
            BLSOp::RefreshVotes {
                votes,
                saved_vote_history,
            } => {
                let (_, store_us) =
                    measure_us!(self.vote_history_storage.store(&saved_vote_history)?);
                for vote in votes {
                    let msg = VersionedWireConsensusMessage::new_from_vote(
                        Arc::unwrap_or_clone(vote),
                        self.cluster_info.my_shred_version(),
                    );
                    self.standstill_queue.insert(msg);
                }
                self.stats.vote_history_store_us.add_sample(store_us);
            }
            BLSOp::RefreshCertificates { certificates } => {
                for certificate in certificates {
                    let message = VersionedWireConsensusMessage::new_from_cert(
                        Arc::unwrap_or_clone(certificate),
                        self.cluster_info.my_shred_version(),
                    );
                    self.standstill_queue.insert(message);
                }
            }
        }
        Ok(())
    }
}

/// Serialize a consensus message and hand it to the endpoint. The
/// endpoint fans it out to every connected peer.
/// Returns the serialized message, or `None` if serialization failed.
fn broadcast_consensus_message(
    egress: &mpsc::Sender<EgressMessage>,
    message: &VersionedWireConsensusMessage,
) -> Option<Bytes> {
    let buf = match wincode::serialize(message) {
        Ok(buf) => Bytes::from(buf),
        Err(err) => {
            error!("Failed to serialize alpenglow message: {err:?}");
            return None;
        }
    };
    send_to_egress(egress, EgressMessage::Broadcast(buf.clone()));
    Some(buf)
}

fn send_to_egress(egress: &mpsc::Sender<EgressMessage>, message: EgressMessage) {
    // Drop on full / closed channel: votor consensus tolerates loss, we
    // never want to backpressure into consensus, but will shout loudly.
    match egress.try_send(message) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            error!("alpenglow transport egress channel full; dropping votes/certs!");
        }
        Err(TrySendError::Closed(_)) => {
            // this is intentional - we can tear down the transport before votor.
            warn!("alpenglow egress channel closed; must be shutting down");
        }
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::*,
        crate::{
            peer_list_updater::PeerListService,
            vote_history::VoteHistory,
            vote_history_storage::{NullVoteHistoryStorage, SavedVoteHistory},
        },
        agave_votor_messages::{
            certificate::{Certificate, CertificateType},
            consensus_message::{Block, ConsensusMessage, VoteMessage},
            stake::NonZeroStake,
            vote::Vote,
            wire::get_vote_payload_to_sign,
        },
        agave_votor_transport::{
            PeerList, PeerListReceiver, PeerListSender,
            endpoint::{Datagram, QuicDatagramEndpoint},
        },
        arc_swap::ArcSwap,
        bytes::Bytes,
        crossbeam_channel::{Receiver, bounded, unbounded},
        rand::Rng,
        solana_bls_signatures::{
            BLS_SIGNATURE_AFFINE_SIZE, Keypair as BlsKeypair, Signature as BLSSignature,
            signature::SignatureAffine,
        },
        solana_gossip::contact_info::ContactInfo,
        solana_keypair::Keypair,
        solana_net_utils::{
            SocketAddrSpace, quic_socket::QuicSocket, sockets::bind_to_localhost_unique,
        },
        solana_perf::packet::packet_config,
        solana_pubkey::Pubkey,
        solana_runtime::{
            bank::Bank,
            bank_forks::BankForks,
            genesis_utils::{ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts},
        },
        solana_signer::Signer,
        std::{
            collections::HashMap,
            net::SocketAddr,
            sync::{Arc, RwLock},
        },
        test_case::test_case,
        tokio::{
            runtime::{Builder, Runtime},
            sync::watch,
        },
        tokio_util::sync::CancellationToken,
    };

    fn test_vote_message(
        vote: Vote,
        rank: u16,
        shred_version: u16,
    ) -> VersionedWireConsensusMessage {
        VersionedWireConsensusMessage::new_from_vote(
            test_vote(vote, rank, shred_version),
            shred_version,
        )
    }

    fn test_vote(vote: Vote, rank: u16, shred_version: u16) -> VoteMessage {
        let bls_keypair = BlsKeypair::new();
        let payload = get_vote_payload_to_sign(vote, shred_version);
        let signature = SignatureAffine::from(bls_keypair.sign(&payload));
        VoteMessage {
            vote,
            signature,
            rank,
            stake: NonZeroStake::new(123).unwrap(),
        }
    }

    fn test_certificate_message(
        cert_type: CertificateType,
        my_shred_version: u16,
    ) -> VersionedWireConsensusMessage {
        VersionedWireConsensusMessage::new_from_cert(
            Certificate {
                cert_type,
                signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
                bitmap: Vec::new(),
            },
            my_shred_version,
        )
    }

    #[test]
    fn test_rate_limit_pps_for_slot_duration() {
        assert_eq!(
            rate_limit_pps_for_slot_duration(Duration::from_millis(100)),
            80
        );
        assert_eq!(
            rate_limit_pps_for_slot_duration(Duration::from_millis(200)),
            50
        );
        assert_eq!(
            rate_limit_pps_for_slot_duration(Duration::from_millis(400)),
            35
        );
    }

    #[test]
    fn test_votor_rate_limit_pps_covers_every_slot_time_reduction() {
        let limit = votor_rate_limit_pps();

        for (_, params) in slot_time_feature_gates() {
            let duration = Duration::from_nanos_u128(params.ns_per_slot());
            assert!(
                limit >= rate_limit_pps_for_slot_duration(duration),
                "limit {limit} is below the honest rate at {duration:?}"
            );
        }
    }

    #[test]
    fn test_reward_vote_copies_fit_rate_limit() {
        let limit = votor_rate_limit_pps();
        for (_, params) in slot_time_feature_gates() {
            let slot_ms = Duration::from_nanos_u128(params.ns_per_slot()).as_millis() as usize;
            let packets_per_slot = NEW_PACKETS_PER_SLOT + REWARD_VOTE_COPY_DELAYS.len();
            let pps = (packets_per_slot * 1_000).div_ceil(slot_ms);
            assert!(
                pps <= limit,
                "{pps} pps at {slot_ms}ms slots, with copies of at most one reward vote per slot, \
                 exceeds the receiver limit of {limit} pps"
            );
        }
    }

    fn test_leader_schedule_cache() -> LeaderScheduleCache {
        let num_validators = 4;
        let validator_keypairs = (0..num_validators)
            .map(|_| ValidatorVoteKeypairs::new_rand())
            .collect::<Vec<_>>();
        let genesis = create_genesis_config_with_vote_accounts(
            1_000_000_000,
            &validator_keypairs,
            vec![100; num_validators],
        );
        LeaderScheduleCache::new_from_bank(&Bank::new_for_tests(&genesis.genesis_config))
    }

    fn reward_leader(vote: &Vote, leader_schedule_cache: &LeaderScheduleCache) -> Pubkey {
        leader_schedule_cache
            .slot_leader_at(vote.slot() + NUM_SLOTS_FOR_REWARD, None)
            .expect("leader schedule must cover the reward slot")
            .id
    }

    #[test_case(Vote::new_unique_notar(5), true; "notarize")]
    #[test_case(Vote::new_skip_vote(5), true; "skip")]
    #[test_case(Vote::new_finalization_vote(5), false; "finalize")]
    #[test_case(Vote::new_unique_notar_fallback(5), false; "notarize_fallback")]
    #[test_case(Vote::new_skip_fallback_vote(5), false; "skip_fallback")]
    #[test_case(Vote::new_genesis_vote(Block::new_unique(5)), false; "genesis")]
    fn test_reward_vote_copies_schedule(vote: Vote, counts_for_rewards: bool) {
        let leader_schedule_cache = test_leader_schedule_cache();
        let reward_leader = reward_leader(&vote, &leader_schedule_cache);
        let message = Bytes::from_static(b"vote");
        let mut copies = RewardVoteCopies::default();

        let before = Instant::now();
        copies.schedule(
            &vote,
            &message,
            Pubkey::new_unique(),
            &leader_schedule_cache,
        );
        let after = Instant::now();

        if !counts_for_rewards {
            assert!(
                copies.pending.is_empty(),
                "{vote:?} does not count for rewards and must not be copied"
            );
            return;
        }
        assert_eq!(copies.pending.len(), REWARD_VOTE_COPY_DELAYS.len());
        for (copy, delay) in copies.pending.iter().zip(REWARD_VOTE_COPY_DELAYS) {
            assert!(
                before + delay <= copy.due && copy.due <= after + delay,
                "copy must be due {delay:?} after scheduling"
            );
            assert_eq!(copy.reward_leader, reward_leader);
            assert_eq!(copy.message, message);
        }
    }

    #[test]
    fn test_reward_vote_copies_not_scheduled_for_self() {
        let leader_schedule_cache = test_leader_schedule_cache();
        let vote = Vote::new_skip_vote(5);
        let my_pubkey = reward_leader(&vote, &leader_schedule_cache);
        let mut copies = RewardVoteCopies::default();

        copies.schedule(
            &vote,
            &Bytes::from_static(b"vote"),
            my_pubkey,
            &leader_schedule_cache,
        );

        assert!(
            copies.pending.is_empty(),
            "no copies when we build the reward certificate ourselves"
        );
    }

    #[test]
    fn test_reward_vote_copies_capped() {
        let leader_schedule_cache = test_leader_schedule_cache();
        let vote = Vote::new_skip_vote(5);
        let message = Bytes::from_static(b"vote");
        let mut copies = RewardVoteCopies::default();

        for _ in 0..MAX_PENDING_REWARD_VOTE_COPIES {
            copies.schedule(
                &vote,
                &message,
                Pubkey::new_unique(),
                &leader_schedule_cache,
            );
        }

        let max_votes = MAX_PENDING_REWARD_VOTE_COPIES / REWARD_VOTE_COPY_DELAYS.len();
        assert_eq!(
            copies.pending.len(),
            max_votes * REWARD_VOTE_COPY_DELAYS.len(),
            "scheduling must stop once another vote's copies would exceed the cap"
        );
    }

    fn due_and_future_copies() -> RewardVoteCopies {
        let now = Instant::now();
        RewardVoteCopies {
            pending: vec![
                RewardVoteCopy {
                    due: now,
                    reward_leader: Pubkey::new_unique(),
                    message: Bytes::from_static(b"due"),
                },
                RewardVoteCopy {
                    due: now + Duration::from_secs(60),
                    reward_leader: Pubkey::new_unique(),
                    message: Bytes::from_static(b"future"),
                },
            ],
        }
    }

    #[test]
    fn test_reward_vote_copies_send_due() {
        let (egress, mut egress_receiver) = mpsc::channel(16);
        let mut copies = due_and_future_copies();
        let due_leader = copies.pending[0].reward_leader;
        let future = copies.pending[1].due;

        let in_standstill = false;
        copies.send_due(in_standstill, &egress);

        match egress_receiver.try_recv() {
            Ok(EgressMessage::Unicast { peer, message }) => {
                assert_eq!(peer, due_leader);
                assert_eq!(message, Bytes::from_static(b"due"));
            }
            other => panic!("expected a unicast of the due copy, got {other:?}"),
        }
        assert!(
            egress_receiver.try_recv().is_err(),
            "copies not yet due must not be sent"
        );
        assert_eq!(copies.next_due(), Some(future));
    }

    #[test]
    fn test_reward_vote_copies_cleared_in_standstill() {
        let (egress, mut egress_receiver) = mpsc::channel(16);
        let mut copies = due_and_future_copies();

        let in_standstill = true;
        copies.send_due(in_standstill, &egress);

        assert!(
            egress_receiver.try_recv().is_err(),
            "nothing is sent in standstill"
        );
        assert_eq!(
            copies.next_due(),
            None,
            "standstill drops all pending copies"
        );
    }

    #[test]
    fn test_standstill_refresh_queue_cycles_by_slot() {
        let shred_verion = rand::rng().random();
        let mut queue = StandstillRefreshQueue::default();
        let vote_5 = test_vote_message(Vote::new_skip_vote(5), 1, shred_verion);
        let vote_6 = test_vote_message(Vote::new_skip_vote(6), 1, shred_verion);
        let cert_6 = test_certificate_message(CertificateType::Finalize(6), shred_verion);

        queue.insert(vote_6.clone());
        queue.insert(cert_6.clone());
        queue.insert(vote_5.clone());

        assert_eq!(queue.next_messages(2), vec![(5, vote_5.clone())]);
        let slot_6_messages = queue.next_messages(2);
        assert_eq!(slot_6_messages.len(), 2);
        assert!(slot_6_messages.contains(&(6, vote_6.clone())));
        assert!(slot_6_messages.contains(&(6, cert_6.clone())));
        assert_eq!(queue.next_messages(2), vec![(5, vote_5)]);
    }

    #[test]
    fn test_standstill_refresh_queue_deduplicates_identical_messages() {
        let shred_verion = rand::rng().random();
        let mut queue = StandstillRefreshQueue::default();
        let message = test_vote_message(Vote::new_skip_vote(8), 1, shred_verion);

        queue.insert(message.clone());
        queue.insert(message.clone());

        assert_eq!(queue.next_messages(10), vec![(8, message)]);
    }

    #[test]
    fn test_standstill_refresh_queue_wraps_to_fill_budget() {
        let mut queue = StandstillRefreshQueue::default();
        let shred_verion = rand::rng().random();
        let vote_3 = test_vote_message(Vote::new_skip_vote(3), 1, shred_verion);
        let vote_4 = test_vote_message(Vote::new_skip_vote(4), 1, shred_verion);
        let vote_6 = test_vote_message(Vote::new_skip_vote(6), 1, shred_verion);

        queue.insert(vote_3.clone());
        queue.insert(vote_4.clone());
        queue.insert(vote_6.clone());
        queue.cursor = 5;

        assert_eq!(
            queue.next_messages(10),
            vec![(6, vote_6), (3, vote_3), (4, vote_4)]
        );
    }

    #[test]
    fn test_standstill_refresh_queue_prunes_finalized_messages() {
        let shred_verion = rand::rng().random();
        let mut queue = StandstillRefreshQueue::default();
        let vote_5 = test_vote_message(Vote::new_skip_vote(5), 1, shred_verion);
        let cert_6 = test_certificate_message(CertificateType::Finalize(6), shred_verion);
        let vote_6 = test_vote_message(Vote::new_skip_vote(6), 1, shred_verion);
        let vote_7 = test_vote_message(Vote::new_skip_vote(7), 1, shred_verion);

        queue.insert(vote_5);
        queue.insert(cert_6);
        queue.insert(vote_6);
        queue.insert(vote_7.clone());

        queue.prune(6);
        assert_eq!(queue.next_messages(10), vec![(7, vote_7)]);
    }

    /// Spin up a votor transport endpoint with the given keypair.
    /// Inbound admission follows `peer_list_receiver`.
    fn spawn_endpoint(
        keypair: Keypair,
        peer_list_receiver: PeerListReceiver,
    ) -> (
        QuicDatagramEndpoint,
        mpsc::Sender<EgressMessage>,
        Receiver<Datagram>,
        SocketAddr,
        Runtime,
    ) {
        let rt = Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let socket = bind_to_localhost_unique().expect("bind UDP");
        let addr = socket.local_addr().expect("local addr");
        let client_socket =
            QuicSocket::Kernel(bind_to_localhost_unique().expect("bind client UDP"));
        let (ingress_sender, ingress_receiver) = bounded(4096);
        let (egress, endpoint) = QuicDatagramEndpoint::spawn(
            rt.handle(),
            &keypair,
            vec![QuicSocket::Kernel(socket)],
            client_socket,
            ingress_sender,
            peer_list_receiver,
            SocketAddrSpace::Unspecified,
            votor_rate_limit_pps(),
            CancellationToken::new(),
        )
        .expect("QuicDatagramEndpoint::spawn");
        (endpoint, egress, ingress_receiver, addr, rt)
    }

    fn create_voting_service(
        bls_receiver: Receiver<BLSOp>,
        own_vote_sender: EvictingSender<VoteMessage>,
        own_reward_sender: Sender<RewardInput>,
        spy_listener: (Pubkey, SocketAddr),
        egress: mpsc::Sender<EgressMessage>,
        peer_list: PeerListSender,
    ) -> (
        VotingService,
        PeerListService,
        Vec<ValidatorVoteKeypairs>,
        Arc<ClusterInfo>,
    ) {
        let validator_keypairs = (0..10)
            .map(|_| ValidatorVoteKeypairs::new_rand())
            .collect::<Vec<_>>();
        let genesis = create_genesis_config_with_vote_accounts(
            1_000_000_000,
            &validator_keypairs,
            vec![100; validator_keypairs.len()],
        );
        let bank0 = Bank::new_for_tests(&genesis.genesis_config);
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank0));
        let bank_forks = BankForks::new_rw_arc(bank0);
        // The sending node must itself be staked, otherwise the peer_list
        // refresh publishes an empty set and never connects to the listener.
        let keypair = validator_keypairs[0].node_keypair.insecure_clone();
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info = Arc::new(ClusterInfo::new(
            contact_info,
            Arc::new(keypair),
            SocketAddrSpace::Unspecified,
        ));

        let sharable_banks = bank_forks.read().unwrap().sharable_banks();
        let exit = Arc::new(AtomicBool::new(false));
        let peer_list_service = PeerListService::new(
            cluster_info.clone(),
            peer_list,
            bank_forks.read().unwrap().sharable_banks(),
            Arc::new(ArcSwap::from_pointee(HashMap::from([(
                spy_listener.0,
                Some(spy_listener.1),
            )]))),
        );
        (
            VotingService::new(
                exit,
                None,
                sharable_banks,
                bls_receiver,
                own_vote_sender,
                own_reward_sender,
                cluster_info.clone(),
                egress,
                leader_schedule_cache,
                Arc::new(RwLock::new(None)),
                Arc::new(NullVoteHistoryStorage::default()),
            ),
            peer_list_service,
            validator_keypairs,
            cluster_info,
        )
    }

    #[test_case(BLSOp::PushVote {
        vote_message: Arc::new(test_vote(Vote::new_skip_vote(5), 1, 0)),
        saved_vote_history: Box::new(SavedVoteHistory::new(
            &VoteHistory::new(Pubkey::default(), 0),
            &solana_signer::null_signer::NullSigner::new(&Pubkey::default()),
        ).unwrap().into()),
    }, None)]
    #[test_case(BLSOp::PushCertificates {
        certificates: vec![Arc::new(Certificate {
        cert_type: CertificateType::Skip(5),
        signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
        bitmap: Vec::new(),
        })],
    }, Some(ConsensusMessage::Certificate(Certificate {
        cert_type: CertificateType::Skip(5),
        signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
        bitmap: Vec::new(),
    })))]
    #[test_case(BLSOp::RefreshVotes {
        votes: vec![Arc::new(test_vote(Vote::new_skip_vote(6), 1, 0))],
        saved_vote_history: Box::new(SavedVoteHistory::new(
            &VoteHistory::new(Pubkey::default(), 0),
            &solana_signer::null_signer::NullSigner::new(&Pubkey::default()),
        ).unwrap().into()),
    }, None)]
    fn test_send_message(bls_op: BLSOp, expected_message: Option<ConsensusMessage>) {
        agave_logger::setup();

        let expected_own_vote = match &bls_op {
            BLSOp::PushVote { vote_message, .. } => Some(vote_message.as_ref().clone()),
            _ => None,
        };
        let expected_message = expected_message.unwrap_or_else(|| match &bls_op {
            BLSOp::PushVote { vote_message, .. } => {
                ConsensusMessage::Vote(Arc::unwrap_or_clone(vote_message.clone()))
            }
            BLSOp::RefreshVotes { votes, .. } => ConsensusMessage::Vote((*votes[0]).clone()),
            _ => panic!("expected message is required for certificate operations"),
        });

        let listener_kp = Keypair::new();
        let listener_pubkey = listener_kp.pubkey();
        let client_kp = Keypair::new();
        let client_pubkey = client_kp.pubkey();

        // Listener must admit the client, but never pushes to it.
        let (_spy_peer_list_sender, spy_peer_list_receiver) = watch::channel(Arc::new(PeerList {
            peers: HashMap::from([(client_pubkey, None)]),
            push_enabled: false,
        }));
        let (endpoint, _egress, ingress_rx, listener_addr, rt) =
            spawn_endpoint(listener_kp, spy_peer_list_receiver);

        // Seed the client's peer_list empty; create_voting_service installs an override
        // that injects the listener.
        let (peer_list_sender, peer_list_receiver) = watch::channel(Arc::new(PeerList {
            peers: HashMap::new(),
            push_enabled: false,
        }));
        let (client_endpoint, egress, _client_ingress_rx, _client_addr, client_rt) =
            spawn_endpoint(client_kp, peer_list_receiver);

        let (bls_sender, bls_receiver) = unbounded();
        let (own_vote_sender, own_vote_receiver) = EvictingSender::new_bounded(1024);
        let (own_reward_sender, _own_reward_receiver) = unbounded();
        let (voting_service, peer_list_service, _validator_keypairs, cluster_info) =
            create_voting_service(
                bls_receiver,
                own_vote_sender,
                own_reward_sender,
                (listener_pubkey, listener_addr),
                egress.clone(),
                peer_list_sender,
            );

        // Wait for the peer_list-driven connection to land, broadcast disposable
        // packets until one reaches the listener, confirming the connection is
        // up.
        let warmup = Bytes::from_static(b"warmup");
        let warmup_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let _ = egress.try_send(warmup.clone().into());
            if ingress_rx.recv_timeout(Duration::from_millis(50)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < warmup_deadline,
                "warmup datagram did not reach listener within 5s; connection never completed",
            );
        }

        bls_sender.send(bls_op).expect("bls_sender.send");

        // The listener endpoint should receive the serialized VersionedWireConsensusMessage.
        // Drain ingress skipping the warmup datagrams (which fail to deserialize).
        let deadline = Instant::now() + Duration::from_secs(5);
        let received = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("listener never received the message");
            }
            let recv_result = ingress_rx.recv_timeout(remaining);
            if let Ok(dg) = recv_result
                && let Ok(msg) =
                    VersionedWireConsensusMessage::deserialize_with_expected_shred_version(
                        dg.message.as_ref(),
                        packet_config(),
                        0,
                    )
            {
                break msg;
            }
        };
        assert_eq!(
            received,
            VersionedWireConsensusMessage::new(expected_message, cluster_info.my_shred_version())
        );
        drop(bls_sender);
        voting_service.join().expect("voting_service join");
        assert_eq!(
            own_vote_receiver.try_iter().collect::<Vec<_>>(),
            expected_own_vote.into_iter().collect::<Vec<_>>()
        );
        rt.block_on(endpoint.join());
        // Dropping the client endpoint drops its peer_list receiver, which is the
        // service's exit signal.
        client_rt.block_on(client_endpoint.join());
        peer_list_service.join().expect("peer_list_service join");
    }
}
