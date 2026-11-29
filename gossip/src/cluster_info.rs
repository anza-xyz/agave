//! The `cluster_info` module defines a data structure that is shared by all the nodes in the network over
//! a gossip control plane.  The goal is to share small bits of off-chain information and detect and
//! repair partitions.
//!
//! This CRDT only supports a very limited set of types.  A map of Pubkey -> Versioned Struct.
//! The last version is always picked during an update.
//!
//! The network is arranged in layers:
//!
//! * layer 0 - Leader.
//! * layer 1 - As many nodes as we can fit
//! * layer 2 - Everyone else, if layer 1 is `2^10`, layer 2 should be able to fit `2^20` number of nodes.
//!
//! Bank needs to provide an interface for us to query the stake weight

use {
    crate::{
        cluster_info_metrics::{Counter, GossipStats, ScopedTimer, TimedGuard},
        contact_info::{self, ContactInfo, ContactInfoQuery, Error as ContactInfoError},
        crds::{Crds, Cursor, GossipRoute, LOCK_CHUNK_SIZE, NodesCursor, VersionedCrdsValue},
        crds_data::{self, CrdsData, EpochSlotsIndex, LowestSlot, MAX_VOTES, SnapshotHashes, Vote},
        crds_filter::{GossipFilterDirection, should_retain_crds_value},
        crds_gossip::CrdsGossip,
        crds_gossip_error::CrdsGossipError,
        crds_gossip_pull::{
            self, CRDS_GOSSIP_PULL_CRDS_TIMEOUT_MS, CRDS_GOSSIP_PURGE_DURATION, CrdsFilter,
            CrdsTimeouts, ProcessPullStats, PullRequest, get_max_bloom_filter_bytes,
        },
        crds_value::{CrdsValue, CrdsValueLabel},
        duplicate_shred::DuplicateShred,
        epoch_slots::EpochSlots,
        epoch_specs::EpochSpecs,
        gossip_error::GossipError,
        ping_pong::Pong,
        protocol::{
            DUPLICATE_SHRED_MAX_PAYLOAD_SIZE, GossipProtocolWincodeConfig,
            MAX_INCREMENTAL_SNAPSHOT_HASHES, MAX_PRUNE_DATA_NODES, PULL_RESPONSE_MAX_PAYLOAD_SIZE,
            PULL_RESPONSE_MIN_SERIALIZED_SIZE, PUSH_MESSAGE_MAX_PAYLOAD_SIZE, Ping, PingCache,
            Protocol, PruneData, deserialize_protocol, split_gossip_messages,
        },
        sigverify_cache::SigVerifyCache,
        weighted_shuffle::WeightedShuffle,
    },
    agave_votor_messages::migration::MigrationStatus,
    arc_swap::ArcSwap,
    arrayvec::ArrayVec,
    crossbeam_channel::{Receiver, TrySendError},
    itertools::{Either, Itertools},
    parking_lot::{RwLock, RwLockReadGuard},
    rand::{CryptoRng, Rng, SeedableRng, prelude::IndexedMutRandom},
    rand_chacha::ChaCha8Rng,
    rayon::{ThreadPool, ThreadPoolBuilder, prelude::*},
    solana_clock::{DEFAULT_SLOTS_PER_EPOCH, Slot},
    solana_hash::Hash,
    solana_keypair::{Keypair, signable::Signable},
    solana_ledger::shred::Shred,
    solana_net_utils::{
        PortRange, SocketAddrSpace, VALIDATOR_PORT_RANGE, bind_in_range,
        multihomed_sockets::BindIpAddrs,
        sockets::{bind_gossip_port_in_range, bind_to_localhost_unique},
        token_bucket::{KeyedRateLimiter, TokenBucket},
    },
    solana_perf::{
        data_budget::DataBudget,
        packet::{BytesPacket, BytesPacketBatch, PacketBatch, bytes_packet_from_data_with_config},
    },
    solana_pubkey::Pubkey,
    solana_rayon_threadlimit::get_thread_count,
    solana_sanitize::Sanitize,
    solana_signature::Signature,
    solana_signer::Signer,
    solana_streamer::{
        packet,
        streamer::{ChannelSend, PacketBatchReceiver},
    },
    solana_time_utils::timestamp,
    solana_transaction::Transaction,
    solana_vote::vote_parser,
    std::{
        borrow::Borrow,
        collections::{HashMap, HashSet},
        fmt::{Debug, Write as _},
        fs::{self, File},
        io::{BufReader, BufWriter, Write},
        iter::repeat,
        net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
        num::NonZeroUsize,
        ops::{Div, Range},
        path::{Path, PathBuf},
        rc::Rc,
        result::Result,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, Ordering},
        },
        thread::{Builder, JoinHandle, sleep},
        time::{Duration, Instant},
    },
    thiserror::Error,
};

/// milliseconds we sleep for between gossip rounds
pub const GOSSIP_SLEEP_MILLIS: u64 = 100;
/// Interval between pull requests (in gossip rounds)
const PULL_REQUEST_PERIOD: usize = 5;

/// Max number of packet batches sigverified in one [`ClusterInfo::run_socket_consume`] iteration.
///
/// Bounds sigverify latency per iteration:
/// 64 batches * 64 packets * ~150us per packet / 8 threads = 80ms.
/// Here 150us is rough estimate of time to sigverify 1 Protocol instance.
const SIGVERIFY_BATCH_CAPACITY: usize = 64;

/// Min number of packets per rayon task in [`ClusterInfo::run_socket_consume`]. Fewer than
/// twice this many packets would make a single task, so they are sigverified on the calling
/// thread instead of waking up the thread pool.
const MIN_SIGVERIFY_PACKETS_PER_TASK: usize = 8;

/// Channel capacity for the gossip sigverify -> listen channel, and max number of
/// sigverified message sets processed per [`ClusterInfo::run_listen`] iteration.
///
/// Each message set is the output of one [`ClusterInfo::run_socket_consume`] iteration,
/// i.e. up to [`SIGVERIFY_BATCH_CAPACITY`] packet batches. [`ClusterInfo::run_listen`]
/// drains the whole channel in one iteration.
///
/// Value chosen empirically to allow slack to absorb small sets without evicting sigverified
/// packets, while under max load keeping listen queue latency to ~200ms.
pub(crate) const CHANNEL_CONSUME_CAPACITY: usize = 4;

/// Channel capacity for the gossip socket -> sigverify channel.
///
/// Holds enough packet batches for 2 sigverify iterations, bounding queueing
/// latency ahead of sigverify to ~200ms (2 rounds of 80-100ms).
pub(crate) const GOSSIP_INGRESS_CHANNEL_CAPACITY: usize = 2 * SIGVERIFY_BATCH_CAPACITY;

/// Channel capacity for the gossip egress channel.
///
/// Each element is the entire output of one producer iteration, but we do not
/// want to ever drop anything here, so this is deliberately overprovisioned.
pub(crate) const GOSSIP_CHANNEL_CAPACITY: usize = 4096;

const GOSSIP_PING_CACHE_CAPACITY: usize = 126976;
pub(crate) const GOSSIP_PING_CACHE_TTL: Duration = Duration::from_secs(1280);
/// Per-entry Pong wait timeout is drawn uniformly from this range (in milliseconds).
pub(crate) const GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS: Range<u64> = 1000..2000;
// Per-IP scan budget for incoming pull requests; validators are assumed not
// to share IPs. Mirrors the ping-pong cache capacity.
const GOSSIP_PULL_SCAN_BUDGET_CACHE_CAPACITY: usize = GOSSIP_PING_CACHE_CAPACITY;
const GOSSIP_PULL_SCAN_BUDGET_CAPACITY: u64 = 16 * crds_gossip_pull::MIN_NUM_BLOOM_ITEMS as u64;
const GOSSIP_PULL_SCAN_BUDGET_REFILL_PER_SEC: u64 =
    4 * crds_gossip_pull::MIN_NUM_BLOOM_ITEMS as u64;
const GOSSIP_PULL_SCAN_BUDGET_SHARD_COUNT: usize = 64;

#[inline]
fn pull_request_scan_cost(scan_entries: usize, bloom_hash_count: usize) -> u64 {
    let scan_entries = u64::try_from(scan_entries).unwrap_or(u64::MAX).max(1);
    let bloom_hash_count = u64::try_from(bloom_hash_count)
        .unwrap_or(u64::MAX)
        .max(crds_gossip_pull::KEYS as u64);
    scan_entries.saturating_mul(bloom_hash_count)
}

pub const DEFAULT_CONTACT_DEBUG_INTERVAL_MILLIS: u64 = 10_000;
pub const DEFAULT_CONTACT_SAVE_INTERVAL_MILLIS: u64 = 60_000;
// Limit number of unique pubkeys in the crds table.
pub(crate) const CRDS_UNIQUE_PUBKEY_CAPACITY: usize = 8192;

// Must have at least one socket to monitor the TVU port
pub const MINIMUM_NUM_TVU_RECEIVE_SOCKETS: NonZeroUsize = NonZeroUsize::new(1).unwrap();
pub const DEFAULT_NUM_TVU_RECEIVE_SOCKETS: NonZeroUsize = MINIMUM_NUM_TVU_RECEIVE_SOCKETS;
pub const MINIMUM_NUM_TVU_RETRANSMIT_SOCKETS: NonZeroUsize = NonZeroUsize::new(1).unwrap();
pub const DEFAULT_NUM_TVU_RETRANSMIT_SOCKETS: NonZeroUsize = NonZeroUsize::new(12).unwrap();

/// Number of QUIC endpoints for the votor datagram transport.
pub const DEFAULT_NUM_VOTOR_QUIC_ENDPOINTS: NonZeroUsize = NonZeroUsize::new(1).unwrap();

// Contact-info save/restore handles trusted local data, so disable wincode's
// default 4 MiB preallocation limit (which defends untrusted wire input).
type ContactInfoFileConfig =
    wincode::config::Configuration<true, { wincode::config::PREALLOCATION_SIZE_LIMIT_DISABLED }>;

#[derive(Debug, PartialEq, Eq, Error)]
pub enum ClusterInfoError {
    #[error("NoPeers")]
    NoPeers,
    #[error("NoLeader")]
    NoLeader,
    #[error("BadContactInfo")]
    BadContactInfo,
    #[error("BadGossipAddress")]
    BadGossipAddress,
    #[error("TooManyIncrementalSnapshotHashes")]
    TooManyIncrementalSnapshotHashes,
}

pub struct ClusterInfo {
    /// The network
    pub gossip: CrdsGossip,
    /// set the keypair that will be used to sign crds values generated. It is unset only in tests.
    keypair: ArcSwap<Keypair>,
    /// Network entrypoints
    entrypoints: RwLock<Vec<ContactInfo>>,
    /// Additional pubkeys to preserve during CRDS table trimming.
    known_validators: OnceLock<HashSet<Pubkey>>,
    outbound_budget: DataBudget,
    my_contact_info: RwLock<ContactInfo>,
    ping_cache: Mutex<PingCache>,
    pull_request_budget: KeyedRateLimiter<IpAddr>,
    pub(crate) stats: GossipStats,
    local_message_pending_push_queue: Mutex<Vec<CrdsValue>>,
    contact_debug_interval: u64, // milliseconds, 0 = disabled
    contact_save_interval: u64,  // milliseconds, 0 = disabled
    contact_info_path: PathBuf,
    socket_addr_space: SocketAddrSpace,
    bind_ip_addrs: Arc<BindIpAddrs>,
    sigverify_cache: SigVerifyCache,
    /// Alpenglow migration status
    migration_status: OnceLock<Arc<MigrationStatus>>,
}

impl ClusterInfo {
    pub fn new(
        contact_info: ContactInfo,
        keypair: Arc<Keypair>,
        socket_addr_space: SocketAddrSpace,
    ) -> Self {
        assert_eq!(contact_info.pubkey(), &keypair.pubkey());
        let me = Self {
            gossip: CrdsGossip::default(),
            keypair: ArcSwap::from(keypair),
            entrypoints: RwLock::default(),
            known_validators: OnceLock::new(),
            outbound_budget: DataBudget::default(),
            my_contact_info: RwLock::new(contact_info),
            ping_cache: Mutex::new(PingCache::new(
                GOSSIP_PING_CACHE_TTL,
                GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
                GOSSIP_PING_CACHE_CAPACITY,
            )),
            pull_request_budget: KeyedRateLimiter::new(
                GOSSIP_PULL_SCAN_BUDGET_CACHE_CAPACITY,
                TokenBucket::new(
                    GOSSIP_PULL_SCAN_BUDGET_CAPACITY,
                    GOSSIP_PULL_SCAN_BUDGET_CAPACITY,
                    GOSSIP_PULL_SCAN_BUDGET_REFILL_PER_SEC as f64,
                ),
                GOSSIP_PULL_SCAN_BUDGET_SHARD_COUNT,
            ),
            stats: GossipStats::default(),
            local_message_pending_push_queue: Mutex::default(),
            contact_debug_interval: DEFAULT_CONTACT_DEBUG_INTERVAL_MILLIS,
            contact_info_path: PathBuf::default(),
            contact_save_interval: 0, // disabled
            socket_addr_space,
            bind_ip_addrs: Arc::new(BindIpAddrs::default()),
            sigverify_cache: SigVerifyCache::new(),
            migration_status: OnceLock::new(),
        };
        me.refresh_my_gossip_contact_info();
        me
    }

    /// Wires in the Alpenglow MigrationStatus.
    pub fn set_migration_status(&self, migration_status: Arc<MigrationStatus>) {
        let _ = self.migration_status.set(migration_status);
    }

    /// Returns `true` iff the migration status has been wired AND the cluster
    /// has completed the full Alpenglow epoch transition.
    fn is_full_alpenglow_epoch(&self) -> bool {
        self.migration_status
            .get()
            .is_some_and(|m| m.is_full_alpenglow_epoch())
    }

    pub fn set_contact_debug_interval(&mut self, new: u64) {
        self.contact_debug_interval = new;
    }

    pub fn socket_addr_space(&self) -> &SocketAddrSpace {
        &self.socket_addr_space
    }

    pub fn set_bind_ip_addrs(&mut self, ip_addrs: Arc<BindIpAddrs>) {
        self.bind_ip_addrs = ip_addrs;
    }

    pub fn bind_ip_addrs(&self) -> Arc<BindIpAddrs> {
        self.bind_ip_addrs.clone()
    }

    fn refresh_push_active_set(
        &self,
        stakes: &HashMap<Pubkey, u64>,
        gossip_validators: Option<&HashSet<Pubkey>>,
        sender: &impl ChannelSend<PacketBatch>,
    ) {
        let shred_version = self.my_contact_info.read().shred_version();
        let mut pings = Vec::new();
        self.gossip.refresh_push_active_set(
            &self.keypair(),
            shred_version,
            stakes,
            gossip_validators,
            &self.ping_cache,
            &mut pings,
            &self.socket_addr_space,
        );
        let pings = pings
            .into_iter()
            .map(|(addr, ping)| (addr, Protocol::PingMessage(ping)));
        send_gossip_packets(pings, sender, &self.stats);
    }

    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub fn insert_info(&self, node: ContactInfo) {
        let entry = CrdsValue::new(CrdsData::ContactInfo(node), &self.keypair());
        let mut gossip_crds = self.gossip.crds.write();
        gossip_crds
            .insert(entry, timestamp(), GossipRoute::LocalMessage)
            .unwrap_or_else(|err| panic!("ClusterInfo::insert_info failed: {err:?}"));
    }

    pub fn set_entrypoint(&self, entrypoint: ContactInfo) {
        self.set_entrypoints(vec![entrypoint]);
    }

    pub fn set_entrypoints(&self, entrypoints: Vec<ContactInfo>) {
        *self.entrypoints.write() = entrypoints;
    }

    /// Pubkeys that should be preserved during CRDS trim.
    /// Returns `Err` when called more than once.
    pub fn set_trim_keep_pubkeys(
        &self,
        pubkeys: impl IntoIterator<Item = Pubkey>,
    ) -> Result<(), HashSet<Pubkey>> {
        let pubkeys = pubkeys.into_iter().collect();
        self.known_validators.set(pubkeys)
    }

    /// Attach a channel that receives an owned `ContactInfoSnapshot` for
    /// every contact info update accepted into the underlying CRDS table.
    /// See [`crate::contact_info_notifier`] for the snapshot type and
    /// channel construction. Intended to be called once at startup when
    /// at least one Geyser plugin has opted into contact info
    /// notifications; leaving it unset is the zero-cost default.
    pub fn set_contact_info_sender(&self, sender: crate::contact_info_notifier::ContactInfoSender) {
        self.gossip.crds.write().set_contact_info_sender(sender);
    }

    pub fn save_contact_info(&self) {
        let _st = ScopedTimer::from(&self.stats.save_contact_info_time);
        let nodes = {
            let entrypoint_gossip_addrs = self
                .entrypoints
                .read()
                .iter()
                .filter_map(ContactInfo::gossip)
                .collect::<HashSet<_>>();
            let self_pubkey = self.id();
            self.collect_nodes(|_, value| {
                // Don't save:
                // 1. Our ContactInfo. No point
                // 2. Entrypoint ContactInfo. This will avoid adopting the incorrect shred
                //    version on restart if the entrypoint shred version changes.  Also
                //    there's not much point in saving entrypoint ContactInfo since by
                //    definition that information is already available
                let contact_info = value.value.contact_info()?;
                if contact_info.pubkey() != &self_pubkey
                    && contact_info
                        .gossip()
                        .map(|addr| !entrypoint_gossip_addrs.contains(&addr))
                        .unwrap_or_default()
                {
                    return Some(value.value.clone());
                }
                None
            })
        };

        if nodes.is_empty() {
            return;
        }

        let filename = self.contact_info_path.join("contact-info.bin");
        let tmp_filename = &filename.with_extension("tmp");

        match File::create(tmp_filename) {
            Ok(file) => {
                let mut writer = BufWriter::new(file);
                if let Err(err) = wincode::config::serialize_into(
                    &mut writer,
                    &nodes,
                    ContactInfoFileConfig::new(),
                ) {
                    warn!(
                        "Failed to serialize contact info info {}: {}",
                        tmp_filename.display(),
                        err
                    );
                    return;
                }
                if let Err(err) = writer.flush() {
                    warn!("Failed to save contact info: {err}");
                }
            }
            Err(err) => {
                warn!("Failed to create {}: {}", tmp_filename.display(), err);
                return;
            }
        }

        match fs::rename(tmp_filename, &filename) {
            Ok(()) => {
                info!(
                    "Saved contact info for {} nodes into {}",
                    nodes.len(),
                    filename.display()
                );
            }
            Err(err) => {
                warn!(
                    "Failed to rename {} to {}: {}",
                    tmp_filename.display(),
                    filename.display(),
                    err
                );
            }
        }
    }

    pub fn restore_contact_info(&mut self, contact_info_path: &Path, contact_save_interval: u64) {
        self.contact_info_path = contact_info_path.into();
        self.contact_save_interval = contact_save_interval;

        let filename = contact_info_path.join("contact-info.bin");
        if !filename.exists() {
            return;
        }

        let nodes: Vec<CrdsValue> = match File::open(&filename) {
            Ok(file) => wincode::config::deserialize_from(
                &mut BufReader::new(file),
                ContactInfoFileConfig::new(),
            )
            .unwrap_or_else(|err| {
                warn!("Failed to deserialize {}: {}", filename.display(), err);
                vec![]
            }),
            Err(err) => {
                warn!("Failed to open {}: {}", filename.display(), err);
                vec![]
            }
        };

        info!(
            "Loaded contact info for {} nodes from {}",
            nodes.len(),
            filename.display()
        );
        let now = timestamp();
        let self_shred_version = self.my_shred_version();
        let mut gossip_crds = self.gossip.crds.write();
        for node in nodes {
            if node
                .contact_info()
                .is_none_or(|contact_info| contact_info.shred_version() != self_shred_version)
            {
                continue;
            }
            if let Err(err) = gossip_crds.insert(node, now, GossipRoute::LocalMessage) {
                warn!("crds insert failed {err:?}");
            }
        }
    }

    pub fn id(&self) -> Pubkey {
        self.keypair.load().pubkey()
    }

    pub fn keypair(&self) -> Arc<Keypair> {
        self.keypair.load_full()
    }

    pub fn set_keypair(&self, new_keypair: Arc<Keypair>) {
        let id = new_keypair.pubkey();
        self.keypair.store(new_keypair);
        self.my_contact_info.write().hot_swap_pubkey(id);
        self.refresh_my_gossip_contact_info();
    }

    pub fn set_gossip_socket(&self, gossip_addr: SocketAddr) -> Result<(), ContactInfoError> {
        self.my_contact_info.write().set_gossip(gossip_addr)?;
        self.refresh_my_gossip_contact_info();
        Ok(())
    }

    pub fn set_tvu_socket(&self, tvu_addr: SocketAddr) -> Result<(), ContactInfoError> {
        self.my_contact_info
            .write()
            .set_tvu(contact_info::Protocol::UDP, tvu_addr)?;
        self.refresh_my_gossip_contact_info();
        Ok(())
    }

    pub fn set_tpu_quic(&self, tpu_addr: SocketAddr) -> Result<(), ContactInfoError> {
        self.my_contact_info
            .write()
            .set_tpu(contact_info::Protocol::QUIC, tpu_addr)?;
        self.refresh_my_gossip_contact_info();
        Ok(())
    }

    pub fn set_tpu_forwards_quic(
        &self,
        tpu_forwards_addr: SocketAddr,
    ) -> Result<(), ContactInfoError> {
        self.my_contact_info
            .write()
            .set_tpu_forwards(contact_info::Protocol::QUIC, tpu_forwards_addr)?;
        self.refresh_my_gossip_contact_info();
        Ok(())
    }

    pub fn set_tpu_vote(
        &self,
        protocol: contact_info::Protocol,
        tpu_vote_addr: SocketAddr,
    ) -> Result<(), ContactInfoError> {
        self.my_contact_info
            .write()
            .set_tpu_vote(protocol, tpu_vote_addr)?;
        self.refresh_my_gossip_contact_info();
        Ok(())
    }

    pub fn lookup_contact_info<R>(
        &self,
        id: &Pubkey,
        query: impl ContactInfoQuery<R>,
    ) -> Option<R> {
        let gossip_crds = self.gossip.crds.read();
        gossip_crds.get(*id).map(query)
    }

    /// Resolve `query` on ContactInfo for `peers`.
    /// Returns one entry per input pubkey in the same order, including duplicates,
    /// or `None` when the peer is absent. `peers` is collected before locking, and
    /// reads use bounded batches, which may observe different versions of the table.
    /// `query` runs under the read lock and should only extract the fields needed
    /// by the caller.
    pub fn query_contact_infos<'a, R>(
        &self,
        peers: impl IntoIterator<Item = &'a Pubkey, IntoIter: ExactSizeIterator>,
        query: impl ContactInfoQuery<R>,
    ) -> Vec<(Pubkey, Option<R>)> {
        let peers = peers.into_iter();
        let mut values = Vec::with_capacity(peers.len());
        values.extend(peers.map(|pubkey| (*pubkey, None)));
        for chunk in values.chunks_mut(LOCK_CHUNK_SIZE) {
            let gossip_crds = self.gossip.crds.read();
            for (pubkey, value) in chunk {
                *value = gossip_crds.get::<&ContactInfo>(*pubkey).map(&query);
            }
        }
        values
    }

    pub fn lookup_contact_info_by_gossip_addr(
        &self,
        gossip_addr: &SocketAddr,
    ) -> Option<ContactInfo> {
        let gossip_crds = self.gossip.crds.read();
        let mut nodes = gossip_crds.get_nodes_contact_info();
        nodes
            .find(|node| node.gossip() == Some(*gossip_addr))
            .cloned()
    }

    pub fn my_contact_info(&self) -> ContactInfo {
        self.my_contact_info.read().clone()
    }

    pub fn my_shred_version(&self) -> u16 {
        self.my_contact_info.read().shred_version()
    }

    fn lookup_epoch_slots(&self, ix: EpochSlotsIndex) -> EpochSlots {
        let self_pubkey = self.id();
        let label = CrdsValueLabel::EpochSlots(ix, self_pubkey);
        let gossip_crds = self.gossip.crds.read();
        gossip_crds
            .get::<&CrdsValue>(&label)
            .and_then(|v| v.epoch_slots())
            .cloned()
            .unwrap_or_else(|| EpochSlots::new(self_pubkey, timestamp()))
    }

    fn addr_to_string(&self, default_ip: &Option<IpAddr>, addr: &Option<SocketAddr>) -> String {
        addr.filter(|addr| self.socket_addr_space.check(addr))
            .map(|addr| {
                if &Some(addr.ip()) == default_ip {
                    addr.port().to_string()
                } else {
                    addr.to_string()
                }
            })
            .unwrap_or_else(|| String::from("none"))
    }

    fn trace_table(header: &str, num_rows: usize) -> String {
        let capacity = header
            .len()
            .saturating_mul(num_rows.saturating_add(2))
            .saturating_add(80);
        let mut output = String::with_capacity(capacity);
        output.push_str(header);
        // The separator between header and data
        output.extend(header.chars().map(|s| match s {
            '|' => '+',
            '\n' => '\n',
            _ => '-',
        }));
        output
    }

    pub fn rpc_info_trace(&self) -> String {
        // This sets the format string for the table, defining the columns and their widths
        // For reference, this is the header of the table:
        // RPC Address       |Age(ms)|               Node identifier                |       Version       | RPC  |PubSub|ShredVer
        macro_rules! format_string {
            () => {
                "{:15} {:2}|{:^7}| {:^44} |{:^21}|{:^6}|{:^6}|{:^8}\n"
            };
        }
        // Make sure format_string above has enough room for each column's title
        let header = format!(
            format_string!(),
            "RPC Address",
            "", // this is for "me" marker
            "Age(ms)",
            "Node identifier",
            "Version",
            "RPC",
            "PubSub",
            "ShredVer"
        );
        let now = timestamp();
        let my_pubkey = self.id();
        struct Node {
            pubkey: Pubkey,
            version: solana_version::Version,
            shred_version: u16,
            rpc: SocketAddr,
            rpc_pubsub: Option<SocketAddr>,
        }
        let nodes = self.contact_infos(|node| {
            let rpc = node
                .rpc()
                .filter(|addr| self.socket_addr_space.check(addr))?;
            Some(Node {
                pubkey: *node.pubkey(),
                version: node.version().clone(),
                shred_version: node.shred_version(),
                rpc,
                rpc_pubsub: node.rpc_pubsub(),
            })
        });
        let num_nodes = nodes.len();
        let mut output = Self::trace_table(&header, num_nodes);
        for (node, last_updated) in nodes {
            let rpc_addr = node.rpc.ip();
            write!(
                &mut output,
                format_string!(),
                rpc_addr,
                if node.pubkey == my_pubkey { "me" } else { "" },
                now.saturating_sub(last_updated),
                node.pubkey.to_string(),
                node.version.to_string(),
                node.rpc.port(),
                self.addr_to_string(&Some(rpc_addr), &node.rpc_pubsub),
                node.shred_version,
            )
            .unwrap();
        }
        writeln!(&mut output, "\nRPC Enabled Nodes: {num_nodes}").unwrap();
        output
    }

    pub fn contact_info_trace(&self) -> String {
        // This sets the format string for the table, defining the columns and their widths
        // For reference, this is the header of the table:
        // IP Address        |Age(ms)|               Node identifier                |       Version       |Gossip|TPUvote| TPU |TPUfwd| TVU |ServeR|Alpeng|ShredVer
        macro_rules! format_string {
            () => {
                "{:15} {:2}|{:^7}| {:^44} |{:^21}|{:^6}|{:^7}|{:^5}|{:^6}|{:^5}|{:^6}|{:^6}|{:^8}\n"
            };
        }
        // Make sure format_string above has enough room for each column's title
        let header = format!(
            format_string!(),
            "IP Address",
            "", // this is for "me" marker
            "Age(ms)",
            "Node identifier",
            "Version",
            "Gossip",
            "TPUvote",
            "TPU",
            "TPUfwd",
            "TVU",
            "ServeR",
            "Alpeng",
            "ShredVer"
        );

        let now = timestamp();
        let mut total_spy_nodes = 0usize;
        let my_pubkey = self.id();
        struct Node {
            pubkey: Pubkey,
            version: solana_version::Version,
            shred_version: u16,
            is_spy_node: bool,
            gossip: Option<SocketAddr>,
            tpu_vote: Option<SocketAddr>,
            tpu: Option<SocketAddr>,
            tpu_forwards: Option<SocketAddr>,
            tvu: Option<SocketAddr>,
            serve_repair: Option<SocketAddr>,
            alpenglow: Option<SocketAddr>,
        }
        let nodes = self.contact_infos(|node| {
            Some(Node {
                pubkey: *node.pubkey(),
                version: node.version().clone(),
                shred_version: node.shred_version(),
                is_spy_node: Self::is_spy_node(node, &self.socket_addr_space),
                gossip: node.gossip(),
                tpu_vote: node.tpu_vote(contact_info::Protocol::UDP),
                tpu: node.tpu(contact_info::Protocol::QUIC),
                tpu_forwards: node.tpu_forwards(contact_info::Protocol::QUIC),
                tvu: node.tvu(contact_info::Protocol::UDP),
                serve_repair: node.serve_repair(contact_info::Protocol::UDP),
                alpenglow: node.alpenglow(),
            })
        });
        let num_nodes = nodes.len();
        let mut output = Self::trace_table(&header, num_nodes);
        for (node, last_updated) in nodes {
            if node.is_spy_node {
                total_spy_nodes = total_spy_nodes.saturating_add(1);
            }
            let ip_addr = node.gossip.as_ref().map(SocketAddr::ip);
            write!(
                &mut output,
                format_string!(),
                node.gossip
                    .filter(|addr| self.socket_addr_space.check(addr))
                    .as_ref()
                    .map(SocketAddr::ip)
                    .as_ref()
                    .map(IpAddr::to_string)
                    .unwrap_or_else(|| String::from("none")),
                if node.pubkey == my_pubkey { "me" } else { "" },
                now.saturating_sub(last_updated),
                node.pubkey.to_string(),
                node.version.to_string(),
                self.addr_to_string(&ip_addr, &node.gossip),
                self.addr_to_string(&ip_addr, &node.tpu_vote),
                self.addr_to_string(&ip_addr, &node.tpu),
                self.addr_to_string(&ip_addr, &node.tpu_forwards),
                self.addr_to_string(&ip_addr, &node.tvu),
                self.addr_to_string(&ip_addr, &node.serve_repair),
                self.addr_to_string(&ip_addr, &node.alpenglow),
                node.shred_version,
            )
            .unwrap();
        }
        write!(
            &mut output,
            "Nodes: {}",
            num_nodes.saturating_sub(total_spy_nodes)
        )
        .unwrap();
        if total_spy_nodes > 0 {
            write!(&mut output, "\nSpies: {total_spy_nodes}").unwrap();
        }
        output
    }

    // TODO: This has a race condition if called from more than one thread.
    pub fn push_lowest_slot(&self, min: Slot) {
        let self_keypair = self.keypair();
        let self_pubkey = self_keypair.pubkey();
        let last = {
            let gossip_crds = self.gossip.crds.read();
            gossip_crds
                .get::<&LowestSlot>(self_pubkey)
                .map(|x| x.lowest)
                .unwrap_or_default()
        };
        if min > last {
            let now = timestamp();
            let entry = CrdsValue::new(
                CrdsData::LowestSlot(0, LowestSlot::new(self_pubkey, min, now)),
                &self_keypair,
            );
            self.push_message(entry);
        }
    }

    // TODO: If two threads call into this function then epoch_slot_index has a
    // race condition and the threads will overwrite each other in crds table.
    pub fn push_epoch_slots(&self, mut update: &[Slot]) {
        let self_keypair = self.keypair();
        let self_pubkey = self_keypair.pubkey();
        let current_slots: Vec<_> = {
            let gossip_crds =
                self.time_gossip_read_lock("lookup_epoch_slots", &self.stats.epoch_slots_lookup);
            (0..crds_data::MAX_EPOCH_SLOTS)
                .filter_map(|ix| {
                    let label = CrdsValueLabel::EpochSlots(ix, self_pubkey);
                    let crds_value = gossip_crds.get::<&CrdsValue>(&label)?;
                    let epoch_slots = crds_value.epoch_slots()?;
                    let first_slot = epoch_slots.first_slot()?;
                    Some((epoch_slots.wallclock, first_slot, ix))
                })
                .collect()
        };
        let min_slot: Slot = current_slots
            .iter()
            .map(|(_wallclock, slot, _index)| *slot)
            .min()
            .unwrap_or_default();
        let max_slot: Slot = update.iter().max().cloned().unwrap_or(0);
        let total_slots = max_slot as isize - min_slot as isize;
        // WARN if CRDS is not storing at least a full epoch worth of slots
        if DEFAULT_SLOTS_PER_EPOCH as isize > total_slots
            && crds_data::MAX_EPOCH_SLOTS as usize <= current_slots.len()
        {
            self.stats.epoch_slots_filled.add_relaxed(1);
            warn!(
                "EPOCH_SLOTS are filling up FAST {}/{}",
                total_slots,
                current_slots.len()
            );
        }
        let mut reset = false;
        let mut epoch_slot_index = match current_slots.iter().max() {
            Some((_wallclock, _slot, index)) => *index,
            None => 0,
        };
        let mut entries = Vec::default();
        while !update.is_empty() {
            let now = timestamp();
            let mut slots = if !reset {
                self.lookup_epoch_slots(epoch_slot_index)
            } else {
                EpochSlots::new(self_pubkey, now)
            };
            let n = slots.fill(update, now);
            update = &update[n..];
            if n > 0 {
                let epoch_slots = CrdsData::EpochSlots(epoch_slot_index, slots);
                let entry = CrdsValue::new(epoch_slots, &self_keypair);
                entries.push(entry);
            }
            epoch_slot_index = (epoch_slot_index + 1) % crds_data::MAX_EPOCH_SLOTS;
            reset = true;
        }
        let mut gossip_crds = self.gossip.crds.write();
        let now = timestamp();
        for entry in entries {
            if let Err(err) = gossip_crds.insert(entry, now, GossipRoute::LocalMessage) {
                error!("push_epoch_slots failed: {err:?}");
            }
        }
    }

    fn time_gossip_read_lock<'a>(
        &'a self,
        label: &'static str,
        counter: &'a Counter,
    ) -> TimedGuard<'a, RwLockReadGuard<'a, Crds>> {
        TimedGuard::new(self.gossip.crds.read(), label, counter)
    }

    fn push_message(&self, message: CrdsValue) {
        self.local_message_pending_push_queue
            .lock()
            .unwrap()
            .push(message);
    }

    pub fn push_snapshot_hashes(
        &self,
        full: (Slot, Hash),
        incremental: Vec<(Slot, Hash)>,
    ) -> Result<(), ClusterInfoError> {
        if incremental.len() > MAX_INCREMENTAL_SNAPSHOT_HASHES {
            return Err(ClusterInfoError::TooManyIncrementalSnapshotHashes);
        }

        let self_keypair = self.keypair();

        let message = CrdsData::SnapshotHashes(SnapshotHashes {
            from: self_keypair.pubkey(),
            full,
            incremental,
            wallclock: timestamp(),
        });
        self.push_message(CrdsValue::new(message, &self_keypair));

        Ok(())
    }

    pub fn push_vote_at_index(&self, vote: Transaction, vote_index: u8, self_keypair: &Keypair) {
        assert!(vote_index < MAX_VOTES);
        let self_pubkey = self_keypair.pubkey();
        let now = timestamp();
        let vote = Vote::new(self_pubkey, vote, now).unwrap();
        let vote = CrdsData::Vote(vote_index, vote);
        let vote = CrdsValue::new(vote, self_keypair);
        let mut gossip_crds = self.gossip.crds.write();
        if let Err(err) = gossip_crds.insert(vote, now, GossipRoute::LocalMessage) {
            error!("push_vote failed: {err:?}");
        }
    }

    /// If there are less than `MAX_LOCKOUT_HISTORY` votes present, returns the next index
    /// without a vote. If there are `MAX_LOCKOUT_HISTORY` votes:
    /// - Finds the oldest wallclock vote and returns its index
    /// - Otherwise returns the total amount of observed votes
    ///
    /// If there exists a newer vote in gossip than `new_vote_slot` return `None` as this indicates
    /// that we might be submitting slashable votes after an improper restart
    fn find_vote_index_to_evict(&self, new_vote_slot: Slot) -> Option<u8> {
        let self_pubkey = self.id();
        let mut num_crds_votes = 0;
        let mut exists_newer_vote = false;
        let vote_index = {
            let gossip_crds =
                self.time_gossip_read_lock("gossip_read_push_vote", &self.stats.push_vote_read);
            (0..MAX_VOTES)
                .filter_map(|ix| {
                    let vote = CrdsValueLabel::Vote(ix, self_pubkey);
                    let vote: &CrdsData = gossip_crds.get(&vote)?;
                    num_crds_votes += 1;
                    match &vote {
                        CrdsData::Vote(_, vote) if vote.slot() < Some(new_vote_slot) => {
                            Some((vote.wallclock, ix))
                        }
                        CrdsData::Vote(_, _) => {
                            exists_newer_vote = true;
                            None
                        }
                        _ => panic!("this should not happen!"),
                    }
                })
                .min() // Boot the oldest evicted vote by wallclock.
                .map(|(_ /*wallclock*/, ix)| ix)
        };
        if exists_newer_vote {
            return None;
        }
        if num_crds_votes < MAX_VOTES {
            // Do not evict if there is space in crds
            Some(num_crds_votes)
        } else {
            vote_index
        }
    }

    pub fn push_vote(&self, tower: &[Slot], vote: Transaction) {
        let self_keypair = self.keypair();
        debug_assert!(tower.iter().tuple_windows().all(|(a, b)| a < b));
        // Find the oldest crds vote by wallclock that has a lower slot than `tower`
        // and recycle its vote-index. If the crds buffer is not full we instead add a new vote-index.
        let Some(vote_index) =
            self.find_vote_index_to_evict(tower.last().copied().expect("Cannot push empty vote"))
        else {
            // In this case we have restarted with a mangled/missing tower and are attempting
            // to push an old vote. This could be a slashable offense so better to panic here.
            let (_, vote, hash, _) = vote_parser::parse_vote_transaction(&vote).unwrap();
            panic!(
                "Submitting old vote, switch: {}, vote slots: {:?}, tower: {:?}. The local \
                 tower.bin was out of date or missing, and we are attempting to submit slashable \
                 votes. Another possibility is that the node was not correctly started with wait \
                 for supermajority during a cluster restart, and then later started with wait for \
                 supermajority, causing the tower.bin to be pruned. To progress, either download \
                 a newer snapshot or set --wait-to-vote-slot higher than the last vote present in \
                 gossip",
                hash.is_some(),
                vote.slots(),
                tower
            );
        };
        debug_assert!(vote_index < MAX_VOTES);
        self.push_vote_at_index(vote, vote_index, &self_keypair);
    }

    pub fn refresh_vote(&self, refresh_vote: Transaction, refresh_vote_slot: Slot) {
        let self_keypair = self.keypair();
        let vote_index = {
            let gossip_crds =
                self.time_gossip_read_lock("gossip_read_push_vote", &self.stats.push_vote_read);
            (0..MAX_VOTES).find(|ix| {
                let vote = CrdsValueLabel::Vote(*ix, self_keypair.pubkey());
                let Some(vote) = gossip_crds.get::<&CrdsData>(&vote) else {
                    return false;
                };
                let CrdsData::Vote(_, prev_vote) = &vote else {
                    panic!("this should not happen!");
                };
                match prev_vote.slot() {
                    Some(prev_vote_slot) => prev_vote_slot == refresh_vote_slot,
                    None => {
                        error!("crds vote with no slots!");
                        false
                    }
                }
            })
        };

        // We don't write to an arbitrary index, because it may replace one of this validator's
        // existing votes on the network.
        if let Some(vote_index) = vote_index {
            self.push_vote_at_index(refresh_vote, vote_index, &self_keypair);
        } else {
            // If you don't see a vote with the same slot yet, this means you probably
            // restarted, and need to repush and evict the oldest vote
            let Some(vote_index) = self.find_vote_index_to_evict(refresh_vote_slot) else {
                warn!(
                    "trying to refresh slot {refresh_vote_slot} but all votes in gossip table are \
                     for newer slots",
                );
                return;
            };
            debug_assert!(vote_index < MAX_VOTES);
            self.push_vote_at_index(refresh_vote, vote_index, &self_keypair);
        }
    }

    /// Returns votes inserted since the given cursor.
    pub fn get_votes(&self, cursor: &mut Cursor) -> Vec<Transaction> {
        let txs: Vec<Transaction> = self
            .time_gossip_read_lock("get_votes", &self.stats.get_votes)
            .get_votes(cursor)
            .map(|vote| {
                let CrdsData::Vote(_, vote) = vote.value.data() else {
                    panic!("this should not happen!");
                };
                vote.transaction().clone()
            })
            .collect();
        self.stats.get_votes_count.add_relaxed(txs.len() as u64);
        txs
    }

    /// Returns votes and the associated labels inserted since the given cursor.
    pub fn get_votes_with_labels(
        &self,
        cursor: &mut Cursor,
    ) -> (Vec<CrdsValueLabel>, Vec<Transaction>) {
        let (labels, txs): (_, Vec<_>) = self
            .time_gossip_read_lock("get_votes", &self.stats.get_votes)
            .get_votes(cursor)
            .map(|vote| {
                let label = vote.value.label();
                let CrdsData::Vote(_, vote) = vote.value.data() else {
                    panic!("this should not happen!");
                };
                (label, vote.transaction().clone())
            })
            .unzip();
        self.stats.get_votes_count.add_relaxed(txs.len() as u64);
        (labels, txs)
    }

    pub fn push_duplicate_shred(
        &self,
        shred: &Shred,
        other_payload: &[u8],
    ) -> Result<(), GossipError> {
        if self.is_full_alpenglow_epoch() {
            // Alpenglow does not propagate duplicate-shred proofs via gossip.
            return Ok(());
        }
        self.gossip.push_duplicate_shred(
            &self.keypair(),
            shred,
            other_payload,
            None::<fn(Slot) -> Option<Pubkey>>, // Leader schedule
            DUPLICATE_SHRED_MAX_PAYLOAD_SIZE,
            self.my_shred_version(),
        )?;
        Ok(())
    }

    pub fn get_snapshot_hashes_for_node(&self, pubkey: &Pubkey) -> Option<SnapshotHashes> {
        self.gossip
            .crds
            .read()
            .get::<&SnapshotHashes>(*pubkey)
            .cloned()
    }

    /// Returns epoch-slots inserted since the given cursor.
    pub fn get_epoch_slots(&self, cursor: &mut Cursor) -> Vec<EpochSlots> {
        let gossip_crds = self.gossip.crds.read();
        gossip_crds
            .get_epoch_slots(cursor)
            .map(|entry| match entry.value.data() {
                CrdsData::EpochSlots(_, slots) => slots.clone(),
                _ => panic!("this should not happen!"),
            })
            .collect()
    }

    /// Returns duplicate-shreds inserted since the given cursor.
    pub(crate) fn get_duplicate_shreds(&self, cursor: &mut Cursor) -> Vec<DuplicateShred> {
        let gossip_crds = self.gossip.crds.read();
        gossip_crds
            .get_duplicate_shreds(cursor)
            .map(|entry| match entry.value.data() {
                CrdsData::DuplicateShred(_, dup) => dup.clone(),
                _ => panic!("this should not happen!"),
            })
            .collect()
    }

    pub fn get_node_version(&self, pubkey: &Pubkey) -> Option<solana_version::Version> {
        let gossip_crds = self.gossip.crds.read();
        gossip_crds
            .get::<&ContactInfo>(*pubkey)
            .map(ContactInfo::version)
            .cloned()
    }

    fn check_socket_addr_space(&self, addr: &Option<SocketAddr>) -> bool {
        addr.as_ref()
            .map(|addr| self.socket_addr_space.check(addr))
            .unwrap_or_default()
    }

    // Returns the values f returns for the nodes' contact-infos, taking the crds
    // read lock once per chunk of nodes.
    fn collect_nodes<T>(&self, f: impl FnMut(&Crds, &VersionedCrdsValue) -> Option<T>) -> Vec<T> {
        NodesCursor::collect(&self.gossip.crds, f)
            .map(|(_, value)| value)
            .collect()
    }

    /// all validators that have a valid rpc port.
    pub fn rpc_peers(&self) -> Vec<ContactInfo> {
        let self_pubkey = self.id();
        self.collect_nodes(|_, value| {
            value
                .value
                .contact_info()
                .filter(|node| {
                    node.pubkey() != &self_pubkey && self.check_socket_addr_space(&node.rpc())
                })
                .cloned()
        })
    }

    // All nodes in gossip (including spy nodes) and the last time we heard about them
    pub fn all_peers(&self) -> Vec<(ContactInfo, u64)> {
        self.contact_infos(|node| Some(node.clone()))
    }

    /// Projects all contact infos, including spies, with their receive timestamps.
    /// Runs `query` under batched read locks, so keep it to cheap copies and
    /// filters; format afterward.
    /// Nodes for which `query` returns `None` are skipped.
    pub fn contact_infos<R>(&self, query: impl ContactInfoQuery<Option<R>>) -> Vec<(R, u64)> {
        self.collect_nodes(|_, value| {
            let node = value.value.contact_info()?;
            Some((query(node)?, value.local_timestamp))
        })
    }

    pub fn gossip_peers(&self) -> Vec<ContactInfo> {
        let me = self.id();
        self.collect_nodes(|_, value| {
            value
                .value
                .contact_info()
                .filter(|node| node.pubkey() != &me && self.check_socket_addr_space(&node.gossip()))
                .cloned()
        })
    }

    /// all validators that have a valid tvu port.
    pub fn tvu_peers<R>(&self, query: impl ContactInfoQuery<R>) -> Vec<R> {
        let _st = ScopedTimer::from(&self.stats.tvu_peers);
        let self_pubkey = self.id();
        self.collect_nodes(|_, value| {
            let node = value.value.contact_info()?;
            (node.pubkey() != &self_pubkey
                && self.check_socket_addr_space(&node.tvu(contact_info::Protocol::UDP)))
            .then(|| query(node))
        })
    }

    /// all tvu peers with valid serve-repair addresses
    pub fn repair_peers(&self) -> Vec<ContactInfo> {
        let _st = ScopedTimer::from(&self.stats.repair_peers);
        let self_pubkey = self.id();
        self.collect_nodes(|_, value| {
            value
                .value
                .contact_info()
                .filter(|node| {
                    node.pubkey() != &self_pubkey
                        && self.check_socket_addr_space(&node.tvu(contact_info::Protocol::UDP))
                        && self.check_socket_addr_space(
                            &node.serve_repair(contact_info::Protocol::UDP),
                        )
                })
                .cloned()
        })
    }

    fn is_spy_node(node: &ContactInfo, socket_addr_space: &SocketAddrSpace) -> bool {
        ![
            node.tpu(contact_info::Protocol::QUIC),
            node.gossip(),
            node.tvu(contact_info::Protocol::UDP),
        ]
        .into_iter()
        .all(|addr| {
            addr.map(|addr| socket_addr_space.check(&addr))
                .unwrap_or_default()
        })
    }

    /// compute broadcast table
    pub fn tpu_peers(&self) -> Vec<ContactInfo> {
        let self_pubkey = self.id();
        self.collect_nodes(|_, value| {
            value
                .value
                .contact_info()
                .filter(|node| {
                    node.pubkey() != &self_pubkey
                        && self.check_socket_addr_space(&node.tpu(contact_info::Protocol::QUIC))
                })
                .cloned()
        })
    }

    fn refresh_my_gossip_contact_info(&self) {
        let keypair = self.keypair();
        let node = {
            let mut node = self.my_contact_info.write();
            node.set_wallclock(timestamp());
            node.clone()
        };
        let node = CrdsValue::new(CrdsData::ContactInfo(node), &keypair);
        if let Err(err) = {
            let mut gossip_crds = self.gossip.crds.write();
            gossip_crds.insert(node, timestamp(), GossipRoute::LocalMessage)
        } {
            error!("refresh_my_gossip_contact_info failed: {err:?}");
        }
    }

    // Appends a pull request to a random entrypoint while it is not in CRDS, or while
    // there is nothing else to pull from. Returns its address if it is not in CRDS,
    // so the caller can push our contact info to it.
    fn append_entrypoint_to_pulls<T: Iterator<Item = (SocketAddr, CrdsFilter)> + Clone>(
        &self,
        thread_pool: &ThreadPool,
        max_bloom_filter_bytes: usize,
        pulls: T,
    ) -> (
        impl Iterator<Item = (SocketAddr, CrdsFilter)> + use<T>,
        Option<SocketAddr>,
    ) {
        const THROTTLE_DELAY: u64 = CRDS_GOSSIP_PULL_CRDS_TIMEOUT_MS / 2;
        let mut pulls = pulls.peekable();
        let has_peers = pulls.peek().is_some();
        let entrypoint = {
            let mut entrypoints = self.entrypoints.write();
            let Some(entrypoint) = entrypoints.choose_mut(&mut rand::rng()) else {
                return (Either::Left(pulls), None);
            };
            let Some(entrypoint_gossip) = entrypoint.gossip() else {
                return (Either::Left(pulls), None);
            };
            if has_peers {
                let now = timestamp();
                if now <= entrypoint.wallclock().saturating_add(THROTTLE_DELAY) {
                    return (Either::Left(pulls), None);
                }
                entrypoint.set_wallclock(now);
            }
            entrypoint_gossip
        };
        let known = self
            .time_gossip_read_lock("entrypoint", &self.stats.entrypoint)
            .get_nodes_contact_info()
            .any(|node| node.gossip() == Some(entrypoint));
        if has_peers && known {
            // Found the entrypoint, no need to pull from it.
            return (Either::Left(pulls), None);
        }
        let filters = if !has_peers {
            let _st = ScopedTimer::from(&self.stats.entrypoint2);
            Either::Left(
                self.gossip
                    .pull
                    .build_crds_filters(thread_pool, &self.gossip.crds, max_bloom_filter_bytes)
                    .into_iter(),
            )
        } else {
            Either::Right(pulls.clone().map(|(_, filter)| filter))
        };
        self.stats.pull_from_entrypoint_count.add_relaxed(1);
        let unknown_entrypoint = (!known).then_some(entrypoint);
        (
            Either::Right(pulls.chain(repeat(entrypoint).zip(filters))),
            unknown_entrypoint,
        )
    }

    fn new_pull_requests(
        &self,
        thread_pool: &ThreadPool,
        gossip_validators: Option<&HashSet<Pubkey>>,
        stakes: &HashMap<Pubkey, u64>,
    ) -> impl Iterator<Item = (SocketAddr, Protocol)> + use<> {
        let now = timestamp();
        let keypair = self.keypair();
        let mut contact_info = self.my_contact_info();
        contact_info.set_wallclock(now);
        let self_info = CrdsValue::new(CrdsData::from(contact_info), &keypair);
        let max_bloom_filter_bytes = get_max_bloom_filter_bytes(&self_info);
        let mut pings = Vec::new();
        let pulls = {
            let _st = ScopedTimer::from(&self.stats.new_pull_requests);
            self.gossip
                .new_pull_request(
                    thread_pool,
                    &keypair,
                    self.my_shred_version(),
                    now,
                    gossip_validators,
                    stakes,
                    max_bloom_filter_bytes,
                    &self.ping_cache,
                    &mut pings,
                    &self.socket_addr_space,
                )
                .into_iter()
                .flatten()
        };
        let pings = pings
            .into_iter()
            .map(|(addr, ping)| (addr, Protocol::PingMessage(ping)));
        let (pulls, unknown_entrypoint) =
            self.append_entrypoint_to_pulls(thread_pool, max_bloom_filter_bytes, pulls);
        // Push our contact info along with the pull request to an entrypoint not yet in CRDS.
        let intro = unknown_entrypoint.and_then(|addr| {
            let label = CrdsValueLabel::ContactInfo(keypair.pubkey());
            let value = self.gossip.crds.read().get::<&CrdsValue>(&label)?.clone();
            Some((addr, Protocol::PushMessage(keypair.pubkey(), vec![value])))
        });
        let pulls = pulls.map(move |(gossip_addr, filter)| {
            let request = Protocol::PullRequest(filter, self_info.clone());
            (gossip_addr, request)
        });
        intro.into_iter().chain(pulls).chain(pings)
    }

    pub fn flush_push_queue(&self) {
        let entries: Vec<CrdsValue> =
            std::mem::take(&mut *self.local_message_pending_push_queue.lock().unwrap());
        if !entries.is_empty() {
            let mut gossip_crds = self.gossip.crds.write();
            let now = timestamp();
            for entry in entries {
                let _ = gossip_crds.insert(entry, now, GossipRoute::LocalMessage);
            }
        }
    }
    fn new_push_requests(
        &self,
        stakes: &HashMap<Pubkey, u64>,
    ) -> impl Iterator<Item = (SocketAddr, Protocol)> + use<> {
        let self_id = self.id();
        let (entries, push_messages, num_pushes) = {
            let _st = ScopedTimer::from(&self.stats.new_push_requests);
            self.flush_push_queue();
            self.gossip
                .new_push_messages(&self_id, timestamp(), stakes, |value| {
                    should_retain_crds_value(value, stakes, GossipFilterDirection::EgressPush)
                })
        };
        self.stats
            .push_fanout_num_entries
            .add_relaxed(entries.len() as u64);
        self.stats
            .push_fanout_num_nodes
            .add_relaxed(num_pushes as u64);
        let push_messages: Vec<_> = {
            let gossip_crds =
                self.time_gossip_read_lock("push_req_lookup", &self.stats.new_push_requests2);
            push_messages
                .into_iter()
                .filter_map(|(pubkey, messages)| {
                    let addr = get_node_addr(
                        pubkey,
                        ContactInfo::gossip,
                        &gossip_crds,
                        &self.socket_addr_space,
                    )?;
                    Some((addr, messages))
                })
                .collect()
        };
        let entries = Rc::new(entries);
        push_messages
            .into_iter()
            .flat_map(move |(peer, msgs): (SocketAddr, Vec<usize>)| {
                let entries = Rc::clone(&entries);
                let msgs = msgs.into_iter().map(move |k| entries[k].clone());
                let msgs = split_gossip_messages(PUSH_MESSAGE_MAX_PAYLOAD_SIZE, msgs)
                    .map(move |msgs| Protocol::PushMessage(self_id, msgs));
                repeat(peer).zip(msgs)
            })
    }

    // Generate new push and pull requests
    fn generate_new_gossip_requests(
        &self,
        thread_pool: &ThreadPool,
        gossip_validators: Option<&HashSet<Pubkey>>,
        stakes: &HashMap<Pubkey, u64>,
        generate_pull_requests: bool,
    ) -> impl Iterator<Item = (SocketAddr, Protocol)> + use<> {
        self.trim_crds_table(CRDS_UNIQUE_PUBKEY_CAPACITY, stakes);
        // This will flush local pending push messages before generating
        // pull-request bloom filters, preventing pull responses to return the
        // same values back to the node itself. Note that packets will arrive
        // and are processed out of order.
        let out = self.new_push_requests(stakes);
        if generate_pull_requests {
            let reqs = self.new_pull_requests(thread_pool, gossip_validators, stakes);
            Either::Right(out.chain(reqs))
        } else {
            Either::Left(out)
        }
    }

    /// At random pick a node and try to get updated changes from them
    fn run_gossip(
        &self,
        thread_pool: &ThreadPool,
        gossip_validators: Option<&HashSet<Pubkey>>,
        stakes: &HashMap<Pubkey, u64>,
        sender: &impl ChannelSend<PacketBatch>,
        generate_pull_requests: bool,
    ) -> Result<(), GossipError> {
        let _st = ScopedTimer::from(&self.stats.gossip_transmit_loop_time);
        let mut packet_batch = BytesPacketBatch::new();
        self.generate_new_gossip_requests(
            thread_pool,
            gossip_validators,
            stakes,
            generate_pull_requests,
        )
        .filter_map(|(addr, data)| make_gossip_packet(addr, &data, &self.stats))
        .for_each(|pkt| packet_batch.push(pkt));
        if !packet_batch.is_empty()
            && let Err(TrySendError::Full(packet_batch)) = sender.try_send(packet_batch.into())
        {
            self.stats
                .gossip_transmit_packets_dropped_count
                .add_relaxed(packet_batch.len() as u64);
        }
        self.stats
            .gossip_transmit_loop_iterations_since_last_report
            .add_relaxed(1);
        Ok(())
    }

    fn process_entrypoints(&self) -> bool {
        let mut entrypoints = self.entrypoints.write();
        if entrypoints.is_empty() {
            // No entrypoint specified.  Nothing more to process
            return true;
        }
        for entrypoint in entrypoints.iter_mut() {
            if entrypoint.pubkey() == &Pubkey::default() {
                // If a pull from the entrypoint was successful it should exist in the CRDS table
                if let Some(entrypoint_from_gossip) = entrypoint
                    .gossip()
                    .and_then(|addr| self.lookup_contact_info_by_gossip_addr(&addr))
                {
                    // Update the entrypoint's id so future entrypoint pulls correctly reference it
                    *entrypoint = entrypoint_from_gossip;
                }
            }
        }
        entrypoints
            .iter()
            .all(|entrypoint| entrypoint.pubkey() != &Pubkey::default())
    }

    fn handle_purge(&self, thread_pool: &ThreadPool, stakes: &HashMap<Pubkey, u64>) {
        let self_pubkey = self.id();
        let timeouts = self
            .gossip
            .make_timeouts(self_pubkey, stakes, CRDS_GOSSIP_PURGE_DURATION);
        let num_purged = {
            let _st = ScopedTimer::from(&self.stats.purge);
            self.gossip
                .purge(&self_pubkey, thread_pool, timestamp(), &timeouts)
        };
        self.stats.purge_count.add_relaxed(num_purged as u64);
    }

    // Trims the CRDS table by dropping all values associated with the pubkeys
    // with the lowest stake, so that the number of unique pubkeys are bounded.
    fn trim_crds_table(&self, cap: usize, stakes: &HashMap<Pubkey, u64>) {
        if !self.gossip.crds.read().should_trim(cap) {
            return;
        }
        let keep: HashSet<_> = self
            .entrypoints
            .read()
            .iter()
            .map(ContactInfo::pubkey)
            .copied()
            .chain(std::iter::once(self.id()))
            .chain(self.known_validators.get().into_iter().flatten().copied())
            .collect();
        self.stats.trim_crds_table.add_relaxed(1);
        let mut gossip_crds = self.gossip.crds.write();
        let num_purged = gossip_crds.trim(cap, &keep, stakes, timestamp());
        self.stats
            .trim_crds_table_purged_values_count
            .add_relaxed(num_purged as u64);
    }

    /// randomly pick a node and ask them for updates asynchronously
    pub fn gossip(
        self: Arc<Self>,
        mut epoch_specs: Option<Box<dyn EpochSpecs>>,
        sender: impl ChannelSend<PacketBatch>,
        gossip_validators: Option<HashSet<Pubkey>>,
        exit: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let thread_pool = ThreadPoolBuilder::new()
            .num_threads(std::cmp::min(get_thread_count(), 4))
            .thread_name(|i| format!("solGossipRun{i:02}"))
            .build()
            .unwrap();
        Builder::new()
            .name("solGossip".to_string())
            .spawn(move || {
                let mut last_push = 0;
                let mut last_contact_info_trace = timestamp();
                let mut last_contact_info_save = timestamp();
                let mut entrypoints_processed = false;

                for gossip_round in 0usize.. {
                    if exit.load(Ordering::Relaxed) {
                        break;
                    }
                    let start = timestamp();
                    if self.contact_debug_interval != 0
                        && start - last_contact_info_trace > self.contact_debug_interval
                    {
                        // Log contact info
                        info!(
                            "\n{}\n\n{}",
                            self.contact_info_trace(),
                            self.rpc_info_trace()
                        );
                        last_contact_info_trace = start;
                    }

                    if self.contact_save_interval != 0
                        && start - last_contact_info_save > self.contact_save_interval
                    {
                        self.save_contact_info();
                        last_contact_info_save = start;
                    }
                    let stakes = epoch_specs
                        .as_mut()
                        .map(|es| es.current_epoch_staked_nodes())
                        .unwrap_or_default();

                    let _ = self.run_gossip(
                        &thread_pool,
                        gossip_validators.as_ref(),
                        &stakes,
                        &sender,
                        // Make pull requests every PULL_REQUEST_PERIOD rounds
                        gossip_round % PULL_REQUEST_PERIOD == 0,
                    );
                    self.handle_purge(&thread_pool, &stakes);
                    entrypoints_processed = entrypoints_processed || self.process_entrypoints();
                    //TODO: possibly tune this parameter
                    //we saw a deadlock passing an self.read().unwrap().timeout into sleep
                    if start - last_push > CRDS_GOSSIP_PULL_CRDS_TIMEOUT_MS / 2 {
                        self.refresh_my_gossip_contact_info();
                        self.refresh_push_active_set(&stakes, gossip_validators.as_ref(), &sender);
                        last_push = timestamp();
                    }
                    let elapsed = timestamp() - start;
                    if GOSSIP_SLEEP_MILLIS > elapsed {
                        let time_left = GOSSIP_SLEEP_MILLIS - elapsed;
                        sleep(Duration::from_millis(time_left));
                    }
                }
            })
            .unwrap()
    }

    fn handle_batch_prune_messages(&self, messages: Vec<PruneData>, stakes: &HashMap<Pubkey, u64>) {
        let _st = ScopedTimer::from(&self.stats.handle_batch_prune_messages_time);
        if messages.is_empty() {
            return;
        }
        self.stats
            .prune_message_len
            .add_relaxed(messages.iter().map(|data| data.prunes.len() as u64).sum());
        let mut prune_message_timeout = 0;
        let mut bad_prune_destination = 0;
        let self_pubkey = self.id();
        {
            let _st = ScopedTimer::from(&self.stats.process_prune);
            let now = timestamp();
            for data in messages {
                match self.gossip.process_prune_msg(
                    &self_pubkey,
                    &data.pubkey,
                    &data.destination,
                    &data.prunes,
                    data.wallclock,
                    now,
                    stakes,
                ) {
                    Err(CrdsGossipError::PruneMessageTimeout) => {
                        prune_message_timeout += 1;
                    }
                    Err(CrdsGossipError::BadPruneDestination) => {
                        bad_prune_destination += 1;
                    }
                    _ => (),
                }
            }
        }
        if prune_message_timeout != 0 {
            self.stats
                .prune_message_timeout
                .add_relaxed(prune_message_timeout);
        }
        if bad_prune_destination != 0 {
            self.stats
                .bad_prune_destination
                .add_relaxed(bad_prune_destination);
        }
    }

    fn handle_batch_pull_requests(
        &self,
        requests: Vec<PullRequest>,
        stakes: &HashMap<Pubkey, u64>,
        response_sender: &impl ChannelSend<PacketBatch>,
    ) {
        let _st = ScopedTimer::from(&self.stats.handle_batch_pull_requests_time);
        if !requests.is_empty() {
            let response = self.handle_pull_requests(requests, stakes);
            if !response.is_empty()
                && let Err(TrySendError::Full(response)) = response_sender.try_send(response.into())
            {
                self.stats
                    .gossip_packets_dropped_count
                    .add_relaxed(response.len() as u64);
            }
        }
    }

    fn update_data_budget(&self, num_staked: usize) -> usize {
        const INTERVAL_MS: u64 = 100;
        // epoch slots + votes ~= 1.5kB/slot ~= 4kB/s
        // Allow 10kB/s per staked validator.
        const BYTES_PER_INTERVAL: usize = 1024;
        const MAX_BUDGET_MULTIPLE: usize = 5; // allow budget build-up to 5x the interval default
        let num_staked = num_staked.max(2);
        self.outbound_budget.update(INTERVAL_MS, |bytes| {
            std::cmp::min(
                bytes + num_staked * BYTES_PER_INTERVAL,
                MAX_BUDGET_MULTIPLE * num_staked * BYTES_PER_INTERVAL,
            )
        })
    }

    // Returns a predicate checking if the pull request is from a valid
    // address, and if the address have responded to a ping request. Also
    // appends ping packets for the addresses which need to be (re)verified.
    fn check_pull_request<'a, R>(
        &'a self,
        now: Instant,
        rng: &'a mut R,
        packet_batch: &'a mut BytesPacketBatch,
    ) -> impl FnMut(&PullRequest) -> bool + 'a
    where
        R: Rng + CryptoRng,
    {
        let mut cache = HashMap::<(Pubkey, SocketAddr), bool>::new();
        let mut ping_cache = self.ping_cache.lock().unwrap();
        let mut hard_check = move |node| {
            let (check, ping) = ping_cache.check(rng, &self.keypair(), now, node);
            if let Some(ping) = ping {
                let ping = Protocol::PingMessage(ping);
                if let Some(pkt) = make_gossip_packet(node.1, &ping, &self.stats) {
                    packet_batch.push(pkt);
                }
            }
            if !check {
                self.stats
                    .pull_request_ping_pong_check_failed_count
                    .add_relaxed(1)
            }
            check
        };
        // Because pull-responses are sent back to packet.meta().socket_addr() of
        // incoming pull-requests, pings are also sent to request.from_addr (as
        // opposed to caller.gossip address).
        move |request| {
            ContactInfo::is_valid_address(&request.addr, &self.socket_addr_space) && {
                let node = (request.pubkey, request.addr);
                *cache.entry(node).or_insert_with(|| hard_check(node))
            }
        }
    }

    fn try_consume_pull_request_scan_budget(
        &self,
        request: &PullRequest,
        scan_entries: usize,
    ) -> bool {
        let cost = pull_request_scan_cost(scan_entries, request.filter.bloom_hash_count());
        if self
            .pull_request_budget
            .consume_tokens(request.addr.ip(), cost)
            .is_ok()
        {
            true
        } else {
            self.stats.pull_request_scan_budget_exhausted.add_relaxed(1);
            false
        }
    }

    // Pull requests take an incoming bloom filter of contained entries from a node
    // and tries to send back to them the values it detects are missing.
    fn handle_pull_requests(
        &self,
        mut requests: Vec<PullRequest>,
        stakes: &HashMap<Pubkey, u64>,
    ) -> BytesPacketBatch {
        let output_size_limit =
            self.update_data_budget(stakes.len()) / PULL_RESPONSE_MIN_SERIALIZED_SIZE;
        let mut packet_batch = BytesPacketBatch::with_capacity(64);
        let mut rng = rand::rng();
        requests.retain({
            let now = Instant::now();
            self.check_pull_request(now, &mut rng, &mut packet_batch)
        });
        let now = timestamp();
        let self_id = self.id();
        let pull_responses = {
            let _st = ScopedTimer::from(&self.stats.generate_pull_responses);
            self.gossip.generate_pull_responses(
                &requests,
                output_size_limit,
                now,
                |value| {
                    should_retain_crds_value(
                        value,
                        stakes,
                        GossipFilterDirection::EgressPullResponse,
                    )
                },
                |request, scan_entries| {
                    self.try_consume_pull_request_scan_budget(request, scan_entries)
                },
                &self.stats,
            )
        };
        // Prioritize more recent values, staked values and ContactInfos.
        let get_score = |value: &CrdsValue| -> u64 {
            let age = now.saturating_sub(value.wallclock());
            // score CrdsValue: 2x score if staked; 2x score if ContactInfo
            let score = (CRDS_GOSSIP_PURGE_DURATION.as_millis() as u64)
                .saturating_sub(age)
                .div(CRDS_GOSSIP_PULL_CRDS_TIMEOUT_MS)
                .max(1);
            let score = if stakes.contains_key(&value.pubkey()) {
                2 * score
            } else {
                score
            };
            match value.data() {
                CrdsData::ContactInfo(_) => 2 * score,
                _ => score,
            }
        };
        let mut num_crds_values = 0;
        let (scores, mut pull_responses): (Vec<_>, Vec<_>) = pull_responses
            .into_iter()
            .flat_map(|(addr, values)| {
                num_crds_values += values.len();
                split_gossip_messages(PULL_RESPONSE_MAX_PAYLOAD_SIZE, values).map(move |values| {
                    let score = values.iter().map(get_score).max().unwrap_or_default();
                    (score, (addr, values))
                })
            })
            .collect();
        let (total_bytes, sent_crds_values) = WeightedShuffle::new("handle-pull-requests", scores)
            .shuffle(&mut ChaCha8Rng::from_rng(&mut rng))
            .filter_map(|k| {
                let (addr, values) = &mut pull_responses[k];
                let num_values = values.len();
                let response = Protocol::PullResponse(self_id, std::mem::take(values));
                let packet = make_gossip_packet(*addr, &response, &self.stats)?;
                Some((packet, num_values))
            })
            .take_while(|(packet, _)| {
                if self.outbound_budget.take(packet.meta().size) {
                    true
                } else {
                    self.stats.gossip_pull_request_no_budget.add_relaxed(1);
                    false
                }
            })
            .map(|(packet, num_values)| {
                let num_bytes = packet.meta().size;
                packet_batch.push(packet);
                (num_bytes, num_values)
            })
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let dropped_responses = num_crds_values.saturating_sub(sent_crds_values);
        self.stats
            .gossip_pull_request_dropped_requests
            .add_relaxed(dropped_responses as u64);
        self.stats
            .gossip_pull_request_sent_bytes
            .add_relaxed(total_bytes as u64);
        packet_batch
    }

    fn handle_batch_pull_responses(
        &self,
        responses: Vec<CrdsValue>,
        stakes: &HashMap<Pubkey, u64>,
    ) {
        let _st = ScopedTimer::from(&self.stats.handle_batch_pull_responses_time);
        if !responses.is_empty() {
            let self_pubkey = self.id();
            let timeouts =
                self.gossip
                    .make_timeouts(self_pubkey, stakes, CRDS_GOSSIP_PURGE_DURATION);
            self.handle_pull_response(responses, &timeouts);
        }
    }

    // Returns (failed, timeout, success)
    fn handle_pull_response(
        &self,
        crds_values: Vec<CrdsValue>,
        timeouts: &CrdsTimeouts,
    ) -> (usize, usize, usize) {
        let len = crds_values.len();
        let mut pull_stats = ProcessPullStats::default();
        let (filtered_pulls, filtered_pulls_expired_timeout, failed_inserts) = {
            let _st = ScopedTimer::from(&self.stats.filter_pull_response);
            self.gossip
                .filter_pull_responses(timeouts, crds_values, timestamp(), &mut pull_stats)
        };
        if !filtered_pulls.is_empty()
            || !filtered_pulls_expired_timeout.is_empty()
            || !failed_inserts.is_empty()
        {
            let _st = ScopedTimer::from(&self.stats.process_pull_response);
            self.gossip.process_pull_responses(
                filtered_pulls,
                filtered_pulls_expired_timeout,
                failed_inserts,
                timestamp(),
                &mut pull_stats,
            );
        }
        self.stats.process_pull_response_count.add_relaxed(1);
        self.stats.process_pull_response_len.add_relaxed(len as u64);
        self.stats
            .process_pull_response_fail_insert
            .add_relaxed(pull_stats.failed_insert as u64);
        self.stats
            .process_pull_response_fail_timeout
            .add_relaxed(pull_stats.failed_timeout as u64);
        self.stats
            .process_pull_response_success
            .add_relaxed(pull_stats.success as u64);

        (
            pull_stats.failed_insert,
            pull_stats.failed_timeout,
            pull_stats.success,
        )
    }

    fn handle_batch_ping_messages<S: Borrow<SocketAddr>>(
        &self,
        pings: impl IntoIterator<Item = (S, Ping), IntoIter: ExactSizeIterator>,
        response_sender: &impl ChannelSend<PacketBatch>,
    ) {
        let _st = ScopedTimer::from(&self.stats.handle_batch_ping_messages_time);
        let keypair = self.keypair();
        let pongs = pings.into_iter().map(|(addr, ping)| {
            let pong = Pong::new(&ping, &keypair);
            (addr, Protocol::PongMessage(pong))
        });
        send_gossip_packets(pongs, response_sender, &self.stats);
    }

    fn handle_batch_pong_messages<I>(&self, pongs: I, now: Instant)
    where
        I: IntoIterator<Item = (SocketAddr, Pong)>,
    {
        let _st = ScopedTimer::from(&self.stats.handle_batch_pong_messages_time);
        let mut pongs = pongs.into_iter().peekable();
        if pongs.peek().is_some() {
            let mut ping_cache = self.ping_cache.lock().unwrap();
            for (addr, pong) in pongs {
                ping_cache.add(&pong, addr, now);
            }
        }
    }

    fn handle_batch_push_messages(
        &self,
        messages: Vec<(Pubkey, Vec<CrdsValue>)>,
        thread_pool: &ThreadPool,
        stakes: &HashMap<Pubkey, u64>,
        response_sender: &impl ChannelSend<PacketBatch>,
    ) {
        let _st = ScopedTimer::from(&self.stats.handle_batch_push_messages_time);
        if messages.is_empty() {
            return;
        }
        // Origins' pubkeys of upserted crds values.
        let origins: HashSet<_> = {
            let _st = ScopedTimer::from(&self.stats.process_push_message);
            let now = timestamp();
            self.gossip.process_push_message(messages, now)
        };
        // Generate prune messages.
        let prune_messages = self.generate_prune_messages(thread_pool, origins, stakes);
        let mut packet_batch = make_gossip_packet_batch(prune_messages, &self.stats);
        self.new_push_requests(stakes)
            .filter_map(|(addr, data)| make_gossip_packet(addr, &data, &self.stats))
            .for_each(|pkt| packet_batch.push(pkt));
        if !packet_batch.is_empty()
            && let Err(TrySendError::Full(packet_batch)) =
                response_sender.try_send(packet_batch.into())
        {
            self.stats
                .gossip_packets_dropped_count
                .add_relaxed(packet_batch.len() as u64);
        }
    }

    fn generate_prune_messages(
        &self,
        thread_pool: &ThreadPool,
        // Unique origin pubkeys of upserted CRDS values from push messages.
        origins: impl IntoIterator<Item = Pubkey>,
        stakes: &HashMap<Pubkey, u64>,
    ) -> Vec<(SocketAddr, Protocol /*::PruneMessage*/)> {
        let _st = ScopedTimer::from(&self.stats.generate_prune_messages);
        let self_keypair = self.keypair();
        let self_pubkey = self_keypair.pubkey();
        // Obtain redundant gossip links which can be pruned.
        let prunes: HashMap</*gossip peer:*/ Pubkey, /*origins:*/ Vec<Pubkey>> = {
            let _st = ScopedTimer::from(&self.stats.prune_received_cache);
            self.gossip
                .prune_received_cache(&self_pubkey, origins, stakes)
        };
        if prunes.is_empty() {
            return vec![];
        }
        // Look up gossip addresses of destination nodes.
        let prunes: Vec<(
            Pubkey,      // gossip peer to be pruned
            SocketAddr,  // gossip socket-addr of peer
            Vec<Pubkey>, // CRDS value origins
        )> = {
            let gossip_crds = self.gossip.crds.read();
            thread_pool.install(|| {
                prunes
                    .into_par_iter()
                    .filter_map(|(pubkey, prunes)| {
                        let addr = get_node_addr(
                            pubkey,
                            ContactInfo::gossip,
                            &gossip_crds,
                            &self.socket_addr_space,
                        )?;
                        Some((pubkey, addr, prunes))
                    })
                    .collect()
            })
        };
        // Create and sign Protocol::PruneMessages.
        thread_pool.install(|| {
            let wallclock = timestamp();
            prunes
                .into_par_iter()
                .flat_map(|(destination, addr, prunes)| {
                    // Chunk up origins so that each chunk fits into a packet.
                    let prunes = prunes.into_par_iter().chunks(MAX_PRUNE_DATA_NODES);
                    rayon::iter::repeat((destination, addr)).zip(prunes)
                })
                .map(|((destination, addr), prunes)| {
                    let mut prune_data = PruneData {
                        pubkey: self_pubkey,
                        prunes,
                        signature: Signature::default(),
                        destination,
                        wallclock,
                    };
                    prune_data.sign(&self_keypair);
                    let prune_message = Protocol::PruneMessage(self_pubkey, prune_data);
                    (addr, prune_message)
                })
                .collect()
        })
    }

    // Discards values from nodes with a different shred-version. Takes the crds
    // read lock once per chunk of values, and frees the discarded values after
    // releasing it.
    fn retain_matching_shred_versions(
        &self,
        packets: &mut [Vec<(SocketAddr, Protocol)>],
        self_shred_version: u16,
    ) {
        let mut msgs = packets
            .iter_mut()
            .flatten()
            .filter_map(|(_, msg)| match msg {
                Protocol::PushMessage(_, values) => {
                    Some((values, &self.stats.skip_push_message_shred_version))
                }
                Protocol::PullResponse(_, values) => {
                    Some((values, &self.stats.skip_pull_response_shred_version))
                }
                // Pull-request callers are checked by
                // check_pull_request_shred_version.
                Protocol::PullRequest(..) => None,
                // No values in prune, ping and pong messages.
                Protocol::PruneMessage(..)
                | Protocol::PingMessage(_)
                | Protocol::PongMessage(_) => None,
            })
            .peekable();
        let mut chunk = ArrayVec::<_, LOCK_CHUNK_SIZE>::new();
        let mut keep_flags = [false; LOCK_CHUNK_SIZE];
        loop {
            // Take messages while their values fit in keep_flags.
            let mut num_values = 0;
            while !chunk.is_full()
                && let Some(msg) =
                    msgs.next_if(|(values, _)| num_values + values.len() <= LOCK_CHUNK_SIZE)
            {
                num_values += msg.0.len();
                chunk.push(msg);
            }
            if chunk.is_empty() {
                // The next message, if any, has more values than keep_flags
                // holds, which the decoder rules out. Discard its values.
                let Some((values, skip_counter)) = msgs.next() else {
                    break;
                };
                skip_counter.add_relaxed(values.len() as u64);
                values.clear();
                continue;
            }
            {
                let gossip_crds = self.gossip.crds.read();
                for (keep, value) in keep_flags
                    .iter_mut()
                    .zip(chunk.iter().flat_map(|(values, _)| values.iter()))
                {
                    *keep = matches_shred_version(value, self_shred_version, &gossip_crds);
                }
            }
            let mut keep = keep_flags.iter().copied();
            for (values, skip_counter) in chunk.drain(..) {
                let num_values = values.len();
                values.retain(|_| keep.next().expect("one flag per value"));
                let num_skipped = num_values - values.len();
                if num_skipped != 0 {
                    skip_counter.add_relaxed(num_skipped as u64);
                }
            }
        }
    }

    fn process_packets(
        &self,
        packets: &mut Vec<Vec<(/*from:*/ SocketAddr, Protocol)>>,
        thread_pool: &ThreadPool,
        response_sender: &impl ChannelSend<PacketBatch>,
        stakes: &HashMap<Pubkey, u64>,
        should_check_duplicate_instance: bool,
    ) -> Result<(), GossipError> {
        let _st = ScopedTimer::from(&self.stats.process_gossip_packets_time);
        let self_keypair = self.keypair();
        let self_pubkey = self_keypair.pubkey();
        let self_shred_version = self.my_shred_version();
        self.retain_matching_shred_versions(packets, self_shred_version);
        // Check if there is a duplicate instance of
        // this node with more recent timestamp.
        let check_duplicate_instance = {
            let my_contact_info = self.my_contact_info();
            move |values: &[CrdsValue]| {
                let mut nodes = values.iter().filter_map(CrdsValue::contact_info);
                if nodes.any(|other| my_contact_info.check_duplicate(other)) {
                    Err(GossipError::DuplicateNodeInstance)
                } else {
                    Ok(())
                }
            }
        };
        let mut pings = Vec::new();
        let mut rng = rand::rng();
        let mut verify_gossip_addr = |value: &CrdsValue| {
            if verify_gossip_addr(
                &mut rng,
                &self_keypair,
                value,
                &self.socket_addr_space,
                &self.ping_cache,
                &mut pings,
            ) {
                true
            } else {
                self.stats.num_unverifed_gossip_addrs.add_relaxed(1);
                false
            }
        };
        // Split packets based on their types.
        let mut pull_requests = vec![];
        let mut pull_responses = vec![];
        let mut push_messages = vec![];
        let mut prune_messages = vec![];
        let mut ping_messages = vec![];
        let mut pong_messages = vec![];
        for (from_addr, packet) in packets.drain(..).flatten() {
            match packet {
                Protocol::PullRequest(filter, caller) => {
                    if !check_pull_request_shred_version(self_shred_version, &caller) {
                        self.stats.skip_pull_shred_version.add_relaxed(1);
                        continue;
                    }
                    let request = PullRequest {
                        pubkey: caller.pubkey(),
                        addr: from_addr,
                        wallclock: caller.wallclock(),
                        filter,
                    };
                    if request.pubkey == self_pubkey {
                        self.stats.window_request_loopback.add_relaxed(1);
                    } else {
                        pull_requests.push(request);
                    }
                }
                Protocol::PullResponse(_, mut data) => {
                    if should_check_duplicate_instance {
                        check_duplicate_instance(&data)?;
                    }
                    data.retain(&mut verify_gossip_addr);
                    if !data.is_empty() {
                        pull_responses.append(&mut data);
                    }
                }
                Protocol::PushMessage(from, mut data) => {
                    if should_check_duplicate_instance {
                        check_duplicate_instance(&data)?;
                    }
                    data.retain(&mut verify_gossip_addr);
                    if !data.is_empty() {
                        self.stats
                            .push_message_value_count
                            .add_relaxed(data.len() as u64);
                        push_messages.push((from, data));
                    }
                }
                Protocol::PruneMessage(_from, data) => prune_messages.push(data),
                Protocol::PingMessage(ping) => ping_messages.push((from_addr, ping)),
                Protocol::PongMessage(pong) => pong_messages.push((from_addr, pong)),
            }
        }
        let pings = pings
            .into_iter()
            .map(|(addr, ping)| (addr, Protocol::PingMessage(ping)));
        send_gossip_packets(pings, response_sender, &self.stats);
        self.handle_batch_ping_messages(ping_messages, response_sender);
        self.handle_batch_prune_messages(prune_messages, stakes);
        self.handle_batch_push_messages(push_messages, thread_pool, stakes, response_sender);
        self.handle_batch_pull_responses(pull_responses, stakes);
        self.trim_crds_table(CRDS_UNIQUE_PUBKEY_CAPACITY, stakes);
        self.handle_batch_pong_messages(pong_messages, Instant::now());
        self.handle_batch_pull_requests(pull_requests, stakes, response_sender);
        Ok(())
    }

    // Consumes packets received from the socket, deserializing, sanitizing and
    // verifying them and then sending them down the channel for the actual
    // handling of requests/messages.
    fn run_socket_consume(
        &self,
        thread_pool: &ThreadPool,
        epoch_specs: Option<&mut Box<dyn EpochSpecs>>,
        receiver: &PacketBatchReceiver,
        sender: &impl ChannelSend<Vec<(/*from:*/ SocketAddr, Protocol)>>,
        packet_buf: &mut Vec<PacketBatch>,
    ) -> Result<(), GossipError> {
        let mut num_packets = 0;
        for packet_batch in receiver
            .recv()
            .map(std::iter::once)?
            .chain(receiver.try_iter())
        {
            num_packets += packet_batch.len();
            packet_buf.push(packet_batch);
            if packet_buf.len() == SIGVERIFY_BATCH_CAPACITY {
                break;
            }
        }
        self.stats
            .packets_received_count
            .add_relaxed(num_packets as u64);
        fn verify_packet(
            packet: &BytesPacket,
            stakes: &HashMap<Pubkey, u64>,
            stats: &GossipStats,
            sigverify_cache: &SigVerifyCache,
            use_simd0376: bool,
        ) -> Option<(SocketAddr, Protocol)> {
            let result: wincode::ReadResult<Protocol> = packet
                .data(..)
                .ok_or(wincode::ReadError::Custom("packet discarded"))
                .and_then(deserialize_protocol);
            let mut protocol: Protocol = stats.record_received_packet(result)?;
            protocol.sanitize().ok()?;
            if let Protocol::PullResponse(_, values) | Protocol::PushMessage(_, values) =
                &mut protocol
            {
                values.retain(|value| {
                    should_retain_crds_value(value, stakes, GossipFilterDirection::Ingress)
                });
                if values.is_empty() {
                    return None;
                }
            }
            protocol.verify(sigverify_cache, use_simd0376).then(|| {
                stats.packets_received_verified_count.add_relaxed(1);
                (packet.meta().socket_addr(), protocol)
            })
        }
        let (stakes, use_simd0376) = epoch_specs
            .map(|es| {
                (
                    es.current_epoch_staked_nodes(),
                    es.use_simd0376_signature_verification(),
                )
            })
            .unwrap_or_default();
        let packets_verified: Vec<_> = {
            let _st = ScopedTimer::from(&self.stats.verify_gossip_packets_time);
            if num_packets < 2 * MIN_SIGVERIFY_PACKETS_PER_TASK {
                packet_buf
                    .iter()
                    .flatten()
                    .filter_map(|packet| {
                        verify_packet(
                            packet,
                            &stakes,
                            &self.stats,
                            &self.sigverify_cache,
                            use_simd0376,
                        )
                    })
                    .collect()
            } else {
                thread_pool.install(|| {
                    packet_buf
                        .par_iter()
                        .flat_map(|packet_batch| {
                            packet_batch
                                .par_iter()
                                .with_min_len(MIN_SIGVERIFY_PACKETS_PER_TASK)
                        })
                        .filter_map(|packet| {
                            verify_packet(
                                packet,
                                &stakes,
                                &self.stats,
                                &self.sigverify_cache,
                                use_simd0376,
                            )
                        })
                        .collect()
                })
            }
        };
        if !packets_verified.is_empty()
            && let Err(TrySendError::Full(_)) = sender.try_send(packets_verified)
        {
            self.stats.gossip_packets_dropped_count.add_relaxed(
                packet_buf
                    .iter()
                    .fold(0, |acc, packet_batch| acc + packet_batch.len()) as u64,
            );
        }
        packet_buf.clear();
        Ok(())
    }

    /// Process messages from the network
    fn run_listen(
        &self,
        epoch_specs: &mut Option<Box<dyn EpochSpecs>>,
        receiver: &Receiver<Vec<(/*from:*/ SocketAddr, Protocol)>>,
        response_sender: &impl ChannelSend<PacketBatch>,
        thread_pool: &ThreadPool,
        should_check_duplicate_instance: bool,
        packet_buf: &mut Vec<Vec<(/*from:*/ SocketAddr, Protocol)>>,
    ) -> Result<(), GossipError> {
        let _st = ScopedTimer::from(&self.stats.gossip_listen_loop_time);
        for pkts in receiver
            .recv()
            .map(std::iter::once)?
            .chain(receiver.try_iter())
        {
            packet_buf.push(pkts);
            if packet_buf.len() == CHANNEL_CONSUME_CAPACITY {
                break;
            }
        }
        let stakes = epoch_specs
            .as_deref_mut()
            .map(|es| es.current_epoch_staked_nodes())
            .unwrap_or_default();
        self.process_packets(
            packet_buf,
            thread_pool,
            response_sender,
            &stakes,
            should_check_duplicate_instance,
        )?;
        packet_buf.clear();
        self.stats
            .gossip_listen_loop_iterations_since_last_report
            .add_relaxed(1);
        Ok(())
    }

    pub(crate) fn start_socket_consume_thread(
        self: Arc<Self>,
        mut epoch_specs: Option<Box<dyn EpochSpecs>>,
        receiver: PacketBatchReceiver,
        sender: impl ChannelSend<Vec<(/*from:*/ SocketAddr, Protocol)>>,
        exit: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let thread_pool = ThreadPoolBuilder::new()
            .num_threads(get_thread_count().min(8))
            .thread_name(|i| format!("solGossipCons{i:02}"))
            .build()
            .unwrap();
        let mut packet_buf = Vec::with_capacity(SIGVERIFY_BATCH_CAPACITY);
        let run_consume = move || {
            while !exit.load(Ordering::Relaxed) {
                let result = self.run_socket_consume(
                    &thread_pool,
                    epoch_specs.as_mut(),
                    &receiver,
                    &sender,
                    &mut packet_buf,
                );
                match result {
                    // A recv operation can only fail if the sending end of a
                    // channel is disconnected.
                    Err(GossipError::RecvError(_)) => break,
                    // A send operation can only fail if the receiving end of a
                    // channel is disconnected.
                    Err(GossipError::SendError) => break,
                    Err(err) => error!("gossip consume: {err}"),
                    Ok(()) => (),
                }
            }
        };
        let thread_name = String::from("solGossipConsum");
        Builder::new().name(thread_name).spawn(run_consume).unwrap()
    }

    pub(crate) fn listen(
        self: Arc<Self>,
        mut epoch_specs: Option<Box<dyn EpochSpecs>>,
        requests_receiver: Receiver<Vec<(/*from:*/ SocketAddr, Protocol)>>,
        response_sender: impl ChannelSend<PacketBatch>,
        should_check_duplicate_instance: bool,
        exit: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let thread_pool = ThreadPoolBuilder::new()
            .num_threads(get_thread_count().min(2))
            .thread_name(|i| format!("solGossipWork{i:02}"))
            .build()
            .unwrap();
        let mut packet_buf = Vec::with_capacity(CHANNEL_CONSUME_CAPACITY);
        Builder::new()
            .name("solGossipListen".to_string())
            .spawn(move || {
                while !exit.load(Ordering::Relaxed) {
                    let result = self.run_listen(
                        &mut epoch_specs,
                        &requests_receiver,
                        &response_sender,
                        &thread_pool,
                        should_check_duplicate_instance,
                        &mut packet_buf,
                    );
                    if let Err(err) = result {
                        match err {
                            GossipError::RecvError(_) => break,
                            GossipError::DuplicateNodeInstance => {
                                error!(
                                    "duplicate running instances of the same validator node: {}",
                                    self.id()
                                );
                                exit.store(true, Ordering::Relaxed);
                                // TODO: Pass through Exit here so
                                // that this will exit cleanly.
                                std::process::exit(1);
                            }
                            _ => error!("gossip run_listen failed: {err}"),
                        }
                    }
                }
            })
            .unwrap()
    }

    pub fn gossip_contact_info(id: Pubkey, gossip: SocketAddr, shred_version: u16) -> ContactInfo {
        let mut node = ContactInfo::new(id, /*wallclock:*/ timestamp(), shred_version);
        let _ = node.set_gossip(gossip);
        node
    }

    /// An alternative to Spy Node that has a valid gossip address and fully participate in Gossip.
    pub fn gossip_node(
        id: Pubkey,
        gossip_addr: &SocketAddr,
        shred_version: u16,
    ) -> (ContactInfo, UdpSocket, Option<TcpListener>) {
        let bind_ip_addr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let (port, (gossip_socket, ip_echo)) =
            bind_gossip_port_in_range(gossip_addr, VALIDATOR_PORT_RANGE, bind_ip_addr);
        let contact_info =
            Self::gossip_contact_info(id, SocketAddr::new(gossip_addr.ip(), port), shred_version);

        (contact_info, gossip_socket, Some(ip_echo))
    }

    /// A Node with dummy ports to spy on gossip via pull requests
    pub fn spy_node(
        id: Pubkey,
        shred_version: u16,
    ) -> (ContactInfo, UdpSocket, Option<TcpListener>) {
        let bind_ip_addr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let (port, gossip_socket) = bind_in_range(bind_ip_addr, VALIDATOR_PORT_RANGE).unwrap();
        let contact_info = Self::gossip_contact_info(
            id,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            shred_version,
        );
        (contact_info, gossip_socket, None)
    }
}

#[derive(Debug)]
pub struct Sockets {
    pub gossip: Arc<[UdpSocket]>,     // udp read/write
    pub ip_echo: Option<TcpListener>, // read/write (tcp)
    pub tvu: Vec<UdpSocket>,          // udp read only
    pub tpu_vote: Vec<UdpSocket>,     // udp read only
    pub broadcast: Vec<UdpSocket>,    // udp write only
    // Socket sending out local repair requests,
    // and receiving repair responses from the cluster.
    pub repair: UdpSocket,                  // udp read/write
    pub retransmit_sockets: Vec<UdpSocket>, // udp write only
    // Socket receiving remote repair requests from the cluster,
    // and sending back repair responses.
    pub serve_repair: UdpSocket, // udp read/write
    // Socket sending out local RepairProtocol::AncestorHashes,
    // and receiving AncestorHashesResponse from the cluster.
    pub ancestor_hashes_requests: UdpSocket, // udp read/write
    pub tpu_quic: Vec<UdpSocket>,            // quic read only
    pub tpu_forwards_quic: Vec<UdpSocket>,   // quic read only
    pub tpu_vote_quic: Vec<UdpSocket>,       // quic read only
    // Socket sending out BlockIdRepairType requests,
    // and receiving BlockIdRepairResponse from the cluster.
    pub block_id_repair: UdpSocket,

    /// Client-side socket for ForwardingStage vote transactions
    pub tpu_vote_forwarding_client: UdpSocket, // udp write only
    /// Client-side socket for ForwardingStage non-vote transactions
    pub tpu_transaction_forwarding_clients: Box<[UdpSocket]>, // quic write only
    /// UDP sockets for the alpenglow votor QUIC server endpoints.
    pub votor_server: Vec<UdpSocket>, // quic read only
    /// Connection cache endpoint for QUIC-based Vote
    pub quic_vote_client: UdpSocket, // quic write only
    /// Client-side socket for the alpenglow votor QUIC endpoint.
    pub quic_votor_client: UdpSocket, // quic write only
    /// Client-side socket for RPC/SendTransactionService.
    pub rpc_sts_client: UdpSocket, // quic write only
}

pub struct NodeConfig {
    /// The IP address advertised to the cluster in gossip
    pub advertised_ip: IpAddr,
    /// The gossip port advertised to the cluster
    pub gossip_port: u16,
    pub port_range: PortRange,
    /// Multihoming: The IP addresses the node can bind to
    pub bind_ip_addrs: BindIpAddrs,
    pub public_tpu_addr: Option<SocketAddr>,
    pub public_tpu_forwards_addr: Option<SocketAddr>,
    pub public_tvu_addr: Option<SocketAddr>,

    /// The number of TVU receive sockets to create
    pub num_tvu_receive_sockets: NonZeroUsize,
    /// The number of TVU retransmit sockets to create
    pub num_tvu_retransmit_sockets: NonZeroUsize,
    /// The number of QUIC tpu endpoints
    pub num_quic_endpoints: NonZeroUsize,
    /// The number of QUIC endpoints for the votor transport.
    pub num_votor_quic_endpoints: NonZeroUsize,
}

pub fn push_messages_to_peer_for_tests(
    messages: Vec<CrdsValue>,
    self_id: Pubkey,
    peer_gossip: SocketAddr,
    socket_addr_space: &SocketAddrSpace,
) -> Result<(), GossipError> {
    let reqs: Vec<_> = split_gossip_messages(PUSH_MESSAGE_MAX_PAYLOAD_SIZE, messages)
        .map(move |payload| (peer_gossip, Protocol::PushMessage(self_id, payload)))
        .collect();
    let packet_batch = make_gossip_packet_batch(reqs, &GossipStats::default());
    let sock = bind_to_localhost_unique().expect("should bind");
    packet::send_to(&packet_batch, &sock, socket_addr_space)?;
    Ok(())
}

// Checks shred-version of a pull-request caller and returns false if the
// pull-request should be ignored and discarded.
#[inline]
#[must_use]
fn check_pull_request_shred_version(self_shred_version: u16, caller: &CrdsValue) -> bool {
    let shred_version = match caller.data() {
        CrdsData::ContactInfo(node) => node.shred_version(),
        _ => return false,
    };
    shred_version == self_shred_version
}

// Returns false if the value is from a node with a different shred-version, or
// isn't a ContactInfo and the table has nothing from its node.
fn matches_shred_version(value: &CrdsValue, self_shred_version: u16, crds: &Crds) -> bool {
    match value.data() {
        CrdsData::ContactInfo(ci) => ci.shred_version() == self_shred_version,
        // for any other CRDS types we check if we store anything already
        // for this pubkey, if we do we allow more values in
        _ => crds.has_records(&value.pubkey()),
    }
}

#[inline]
fn get_node_addr(
    pubkey: Pubkey,
    query: impl Fn(&ContactInfo) -> Option<SocketAddr>,
    crds: &Crds,
    socket_addr_space: &SocketAddrSpace,
) -> Option<SocketAddr> {
    let node = crds.get::<&ContactInfo>(pubkey)?;
    query(node).filter(|addr| socket_addr_space.check(addr))
}

// If the CRDS value is an unstaked contact-info, verifies if
// it has responded to ping on its gossip socket address.
// Returns false if the CRDS value should be discarded.
#[must_use]
fn verify_gossip_addr<R: Rng + CryptoRng>(
    rng: &mut R,
    keypair: &Keypair,
    value: &CrdsValue,
    socket_addr_space: &SocketAddrSpace,
    ping_cache: &Mutex<PingCache>,
    pings: &mut Vec<(SocketAddr, Ping)>,
) -> bool {
    let (pubkey, addr) = match value.data() {
        CrdsData::ContactInfo(node) => (node.pubkey(), node.gossip()),
        _ => return true, // If not a contact-info, nothing to verify.
    };
    // Invalid addresses are not verifiable.
    let Some(addr) = addr.filter(|addr| socket_addr_space.check(addr)) else {
        return false;
    };
    let (out, ping) = {
        let node = (*pubkey, addr);
        let mut ping_cache = ping_cache.lock().unwrap();
        ping_cache.check(rng, keypair, Instant::now(), node)
    };
    if let Some(ping) = ping {
        pings.push((addr, ping));
    }
    out
}

fn send_gossip_packets<S: Borrow<SocketAddr>>(
    pkts: impl IntoIterator<Item = (S, Protocol), IntoIter: ExactSizeIterator>,
    sender: &impl ChannelSend<PacketBatch>,
    stats: &GossipStats,
) {
    let pkts = pkts.into_iter();
    if pkts.len() != 0 {
        let pkts = make_gossip_packet_batch(pkts, stats);
        if let Err(TrySendError::Full(pkts)) = sender.try_send(pkts.into()) {
            stats
                .gossip_packets_dropped_count
                .add_relaxed(pkts.len() as u64);
        }
    }
}

fn make_gossip_packet_batch<S: Borrow<SocketAddr>>(
    pkts: impl IntoIterator<Item = (S, Protocol), IntoIter: ExactSizeIterator>,
    stats: &GossipStats,
) -> BytesPacketBatch {
    let pkts = pkts.into_iter();
    let mut batch = BytesPacketBatch::with_capacity(pkts.len());
    for (addr, pkt) in pkts {
        let addr = addr.borrow();
        if !addr.ip().is_unspecified() && addr.port() != 0 {
            if let Some(packet) = make_gossip_packet(addr, &pkt, stats) {
                batch.push(packet);
            }
        } else {
            trace!("Dropping packet, as destination is unknown");
        }
    }
    batch
}

#[inline]
fn make_gossip_packet(
    addr: impl Borrow<SocketAddr>,
    pkt: &Protocol,
    stats: &GossipStats,
) -> Option<BytesPacket> {
    let packet = bytes_packet_from_data_with_config(
        Some(addr.borrow()),
        pkt,
        GossipProtocolWincodeConfig::new(),
    )
    .inspect_err(|err| error!("failed to write gossip packet: {err:?}"))
    .ok()?;
    stats.record_gossip_packet(pkt);
    Some(packet)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            crds_gossip_pull::tests::MIN_NUM_BLOOM_FILTERS,
            crds_value::{CrdsValue, CrdsValueLabel},
            duplicate_shred::tests::new_rand_shred,
            node::Node,
            protocol::{MAX_CRDS_VALUES_PER_PACKET, tests::new_rand_remote_node},
            socketaddr,
        },
        itertools::izip,
        rand::{SeedableRng, rngs::StdRng},
        solana_keypair::Keypair,
        solana_ledger::shred::Shredder,
        solana_net_utils::sockets::localhost_port_range_for_tests,
        solana_signer::Signer,
        solana_streamer::quic::DEFAULT_QUIC_ENDPOINTS,
        solana_vote_program::{
            vote_instruction,
            vote_state::{MAX_LOCKOUT_HISTORY, Vote},
        },
        std::{
            iter::repeat_with,
            net::{IpAddr, Ipv4Addr},
            ops::Deref,
            panic,
            sync::Arc,
        },
        test_case::test_case,
    };
    const DEFAULT_NUM_QUIC_ENDPOINTS: NonZeroUsize =
        NonZeroUsize::new(DEFAULT_QUIC_ENDPOINTS).unwrap();

    impl ClusterInfo {
        // Wrapper for ClusterInfo.new_pull_requests replicating old return
        // type for legacy tests.
        #[allow(clippy::type_complexity)]
        fn old_pull_requests(
            &self,
            thread_pool: &ThreadPool,
            gossip_validators: Option<&HashSet<Pubkey>>,
            stakes: &HashMap<Pubkey, u64>,
        ) -> (
            Vec<(SocketAddr, Ping)>,     // Ping packets
            Vec<(SocketAddr, Protocol)>, // Pull requests
        ) {
            self.new_pull_requests(thread_pool, gossip_validators, stakes)
                .filter(|(_, protocol)| !matches!(protocol, Protocol::PushMessage(..)))
                .partition_map(|(addr, protocol)| {
                    if let Protocol::PingMessage(ping) = protocol {
                        Either::Left((addr, ping))
                    } else {
                        Either::Right((addr, protocol))
                    }
                })
        }
    }

    #[test]
    fn test_pull_request_scan_cost() {
        assert_eq!(pull_request_scan_cost(0, 0), 8);
        assert_eq!(pull_request_scan_cost(16, 8), 128);
        assert_eq!(pull_request_scan_cost(16, 12), 192);
        assert_eq!(pull_request_scan_cost(2, 8), 16);
    }

    #[test]
    fn test_pull_request_scan_budget_production_config() {
        assert_eq!(GOSSIP_PULL_SCAN_BUDGET_CAPACITY, 1_048_576);
        assert_eq!(GOSSIP_PULL_SCAN_BUDGET_REFILL_PER_SEC, 262_144);
    }

    #[test]
    fn test_pull_request_scan_budget_exhaustion_isolated_per_ip() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let mut cluster_info =
            ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);
        // Keep the test independent of wall-clock refill.
        cluster_info.pull_request_budget = KeyedRateLimiter::new(
            GOSSIP_PULL_SCAN_BUDGET_CACHE_CAPACITY,
            TokenBucket::new(
                GOSSIP_PULL_SCAN_BUDGET_CAPACITY,
                GOSSIP_PULL_SCAN_BUDGET_CAPACITY,
                f64::MIN_POSITIVE,
            ),
            GOSSIP_PULL_SCAN_BUDGET_SHARD_COUNT,
        );
        let request = PullRequest {
            pubkey: Pubkey::new_unique(),
            addr: SocketAddr::from(([127, 0, 0, 1], 12_345)),
            wallclock: timestamp(),
            filter: CrdsFilter::new_rand(
                crds_gossip_pull::MIN_NUM_BLOOM_ITEMS,
                solana_packet::PACKET_DATA_SIZE,
            ),
        };
        let second_ip_request = PullRequest {
            pubkey: request.pubkey,
            addr: SocketAddr::from(([127, 0, 0, 2], request.addr.port())),
            wallclock: request.wallclock,
            filter: request.filter.clone(),
        };
        request.filter.sanitize().unwrap();
        let crds_len = crds_gossip_pull::MIN_NUM_BLOOM_ITEMS;
        let cost = pull_request_scan_cost(crds_len, request.filter.bloom_hash_count());
        let successful_requests = GOSSIP_PULL_SCAN_BUDGET_CAPACITY / cost;

        assert!(cost <= GOSSIP_PULL_SCAN_BUDGET_CAPACITY);
        assert_eq!(
            cluster_info
                .stats
                .pull_request_scan_budget_exhausted
                .load_relaxed(),
            0,
        );
        for _ in 0..successful_requests {
            assert!(cluster_info.try_consume_pull_request_scan_budget(&request, crds_len));
        }
        assert!(!cluster_info.try_consume_pull_request_scan_budget(&request, crds_len));
        assert!(cluster_info.try_consume_pull_request_scan_budget(&second_ip_request, crds_len));
        assert_eq!(
            cluster_info
                .stats
                .pull_request_scan_budget_exhausted
                .load_relaxed(),
            1,
        );
    }

    #[test]
    fn test_gossip_node() {
        //check that a gossip nodes always show up as spies
        let (node, _, _) = ClusterInfo::spy_node(solana_pubkey::new_rand(), 0);
        assert!(ClusterInfo::is_spy_node(
            &node,
            &SocketAddrSpace::Unspecified
        ));
        let (node, _, _) =
            ClusterInfo::gossip_node(solana_pubkey::new_rand(), &"1.1.1.1:0".parse().unwrap(), 0);
        assert!(ClusterInfo::is_spy_node(
            &node,
            &SocketAddrSpace::Unspecified
        ));
    }

    #[test]
    fn test_handle_pull() {
        agave_logger::setup();
        let cluster_info = Arc::new({
            let keypair = Arc::new(Keypair::new());
            let node = Node::new_localhost_with_pubkey(&keypair.pubkey());
            ClusterInfo::new(node.info, keypair, SocketAddrSpace::Unspecified)
        });
        let stakes = HashMap::from([(Pubkey::new_unique(), 1u64)]);
        let timeouts = CrdsTimeouts::new(
            cluster_info.id(),
            CRDS_GOSSIP_PULL_CRDS_TIMEOUT_MS, // default_timeout
            CRDS_GOSSIP_PURGE_DURATION,
            &stakes,
        );

        // Generate CRDS value w/ expired timestamp.
        let entrypoint_pubkey = solana_pubkey::new_rand();
        let entrypoint_ci = ContactInfo::new_localhost(&entrypoint_pubkey, 0);
        let entrypoint_crdsvalue = CrdsValue::new_unsigned(CrdsData::from(entrypoint_ci));
        let data = vec![entrypoint_crdsvalue];

        // Should fail for expired timestamp.
        assert_eq!(
            (1, 1, 0),
            cluster_info.handle_pull_response(data, &timeouts)
        );

        // Expect pull response to be successfully inserted.
        let data = test_crds_values(entrypoint_pubkey);
        assert_eq!(
            (0, 0, 1),
            cluster_info.handle_pull_response(data.clone(), &timeouts)
        );

        // Should fail insertion because it was already inserted.
        assert_eq!(
            (1, 0, 0),
            cluster_info.handle_pull_response(data, &timeouts)
        );
    }

    #[test]
    fn test_handle_pong_messages() {
        let now = Instant::now();
        let mut rng = rand::rng();
        let this_node = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&this_node.pubkey(), timestamp()),
            this_node.clone(),
            SocketAddrSpace::Unspecified,
        );
        let remote_nodes: Vec<(Keypair, SocketAddr)> =
            repeat_with(|| new_rand_remote_node(&mut rng))
                .take(128)
                .collect();
        let pings: Vec<_> = {
            let mut ping_cache = cluster_info.ping_cache.lock().unwrap();
            remote_nodes
                .iter()
                .map(|(keypair, socket)| {
                    let node = (keypair.pubkey(), *socket);
                    let (check, ping) = ping_cache.check(&mut rng, &this_node, now, node);
                    // Assert that initially remote nodes will not pass the
                    // ping/pong check.
                    assert!(!check);
                    ping.unwrap()
                })
                .collect()
        };
        let pongs: Vec<(SocketAddr, Pong)> = pings
            .iter()
            .zip(&remote_nodes)
            .map(|(ping, (keypair, socket))| (*socket, Pong::new(ping, keypair)))
            .collect();
        let now = now + Duration::from_millis(1);
        cluster_info.handle_batch_pong_messages(pongs, now);
        // Assert that remote nodes now pass the ping/pong check.
        {
            let mut ping_cache = cluster_info.ping_cache.lock().unwrap();
            for (keypair, socket) in &remote_nodes {
                let node = (keypair.pubkey(), *socket);
                let (check, _) = ping_cache.check(&mut rng, &this_node, now, node);
                assert!(check);
            }
        }
        // Assert that a new random remote node still will not pass the check.
        {
            let mut ping_cache = cluster_info.ping_cache.lock().unwrap();
            let (keypair, socket) = new_rand_remote_node(&mut rng);
            let node = (keypair.pubkey(), socket);
            let (check, _) = ping_cache.check(&mut rng, &this_node, now, node);
            assert!(!check);
        }
    }

    #[test]
    fn test_handle_ping_messages() {
        let mut rng = rand::rng();
        let this_node = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&this_node.pubkey(), timestamp()),
            this_node.clone(),
            SocketAddrSpace::Unspecified,
        );
        let remote_nodes: Vec<(Keypair, SocketAddr)> =
            repeat_with(|| new_rand_remote_node(&mut rng))
                .filter(|(_, socket)| socket.port() != 0)
                .take(128)
                .collect();
        let pings: Vec<_> = remote_nodes
            .iter()
            .map(|(keypair, _)| Ping::new(rng.random(), keypair))
            .collect();
        let pongs: Vec<_> = pings
            .iter()
            .map(|ping| Pong::new(ping, &this_node))
            .collect();
        let packets = {
            let (sender, receiver) = crossbeam_channel::bounded(1024);
            cluster_info.handle_batch_ping_messages(
                remote_nodes.iter().map(|(_, socket)| socket).zip(pings),
                &sender,
            );
            receiver.recv().unwrap()
        };
        assert_eq!(remote_nodes.len(), packets.len());
        for (packet, (_, socket), pong) in izip!(
            packets.into_iter(),
            remote_nodes.into_iter(),
            pongs.into_iter()
        ) {
            assert_eq!(packet.meta().socket_addr(), socket);
            let bytes = wincode::serialize(&pong).unwrap();
            match deserialize_protocol(packet.data(..).unwrap_or_default()).unwrap() {
                Protocol::PongMessage(pong) => {
                    let pong_bytes = wincode::serialize(&pong).unwrap();
                    assert_eq!(pong_bytes, bytes);
                }
                _ => panic!("invalid packet!"),
            }
        }
    }

    fn test_crds_values(pubkey: Pubkey) -> Vec<CrdsValue> {
        let entrypoint = ContactInfo::new_localhost(&pubkey, timestamp());
        let entrypoint_crdsvalue = CrdsValue::new_unsigned(CrdsData::from(entrypoint));
        vec![entrypoint_crdsvalue]
    }

    #[test]
    fn test_cluster_spy_gossip() {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        //check that gossip doesn't try to push to invalid addresses
        let (spy, _, _) = ClusterInfo::spy_node(solana_pubkey::new_rand(), 0);
        let cluster_info = Arc::new({
            let keypair = Arc::new(Keypair::new());
            let node = Node::new_localhost_with_pubkey(&keypair.pubkey());
            ClusterInfo::new(node.info, keypair, SocketAddrSpace::Unspecified)
        });
        cluster_info.insert_info(spy);
        cluster_info.gossip.refresh_push_active_set(
            &cluster_info.keypair(),
            cluster_info.my_shred_version(),
            &HashMap::new(), // stakes
            None,            // gossip validators
            &cluster_info.ping_cache,
            &mut Vec::new(), // pings
            &SocketAddrSpace::Unspecified,
        );
        let mut reqs = cluster_info.generate_new_gossip_requests(
            &thread_pool,
            None,            // gossip_validators
            &HashMap::new(), // stakes
            true,            // generate_pull_requests
        );
        //assert none of the addrs are invalid.
        assert!(reqs.all(|(addr, _)| {
            ContactInfo::is_valid_address(&addr, &SocketAddrSpace::Unspecified)
        }));
    }

    #[test]
    fn test_cluster_info_new() {
        let keypair = Arc::new(Keypair::new());
        let d = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let cluster_info = ClusterInfo::new(d.clone(), keypair, SocketAddrSpace::Unspecified);
        assert_eq!(d.pubkey(), &cluster_info.id());
    }

    #[test]
    fn insert_info_test() {
        let keypair = Arc::new(Keypair::new());
        let d = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let cluster_info = ClusterInfo::new(d, keypair, SocketAddrSpace::Unspecified);
        let d = ContactInfo::new_localhost(&solana_pubkey::new_rand(), timestamp());
        let label = CrdsValueLabel::ContactInfo(*d.pubkey());
        cluster_info.insert_info(d);
        let gossip_crds = cluster_info.gossip.crds.read();
        assert!(gossip_crds.get::<&CrdsValue>(&label).is_some());
    }

    #[test]
    fn test_save_restore_contact_info_round_trip() {
        let tmpdir = tempfile::tempdir().unwrap();

        let self_keypair = Arc::new(Keypair::new());
        let self_ci = ContactInfo::new_localhost(&self_keypair.pubkey(), timestamp());
        let mut cluster_info_a =
            ClusterInfo::new(self_ci, self_keypair, SocketAddrSpace::Unspecified);
        // Sets contact_info_path; no file to load yet.
        cluster_info_a.restore_contact_info(tmpdir.path(), 0);

        let peer1 = ContactInfo::new_localhost(&solana_pubkey::new_rand(), timestamp());
        let peer2 = ContactInfo::new_localhost(&solana_pubkey::new_rand(), timestamp());
        let peer1_pubkey = *peer1.pubkey();
        let peer2_pubkey = *peer2.pubkey();
        cluster_info_a.insert_info(peer1);
        cluster_info_a.insert_info(peer2);
        cluster_info_a.save_contact_info();

        let other_keypair = Arc::new(Keypair::new());
        let other_ci = ContactInfo::new_localhost(&other_keypair.pubkey(), timestamp());
        let mut cluster_info_b =
            ClusterInfo::new(other_ci, other_keypair, SocketAddrSpace::Unspecified);
        cluster_info_b.restore_contact_info(tmpdir.path(), 0);

        let gossip_crds = cluster_info_b.gossip.crds.read();
        assert!(
            gossip_crds
                .get::<&CrdsValue>(&CrdsValueLabel::ContactInfo(peer1_pubkey))
                .is_some(),
            "peer1 missing after restore"
        );
        assert!(
            gossip_crds
                .get::<&CrdsValue>(&CrdsValueLabel::ContactInfo(peer2_pubkey))
                .is_some(),
            "peer2 missing after restore"
        );
    }

    fn assert_in_range(x: u16, range: (u16, u16)) {
        assert!(x >= range.0);
        assert!(x < range.1);
    }

    fn check_sockets<T>(sockets: &[T], ip: IpAddr, range: (u16, u16))
    where
        T: Borrow<UdpSocket>,
    {
        assert!(!sockets.is_empty());
        let port = sockets[0].borrow().local_addr().unwrap().port();
        for s in sockets {
            let s = s.borrow();
            let local_addr = s.local_addr().unwrap();
            assert_eq!(local_addr.ip(), ip);
            assert_in_range(local_addr.port(), range);
            assert_eq!(local_addr.port(), port);
        }
    }

    fn check_socket<T>(socket: &T, ip: IpAddr, range: (u16, u16))
    where
        T: Borrow<UdpSocket>,
    {
        check_sockets(std::slice::from_ref(socket), ip, range);
    }

    fn check_node_sockets(node: &Node, ip: IpAddr, range: (u16, u16)) {
        check_socket(&node.sockets.repair, ip, range);
        check_sockets(&node.sockets.votor_server, ip, range);
        check_sockets(&node.sockets.gossip, ip, range);
        check_sockets(&node.sockets.tvu, ip, range);
        check_sockets(&node.sockets.tpu_quic, ip, range);
    }

    #[test]
    fn new_with_external_ip_test_random() {
        let ip = Ipv4Addr::LOCALHOST;
        let port_range = localhost_port_range_for_tests();
        let config = NodeConfig {
            advertised_ip: IpAddr::V4(ip),
            gossip_port: 0,
            port_range,
            bind_ip_addrs: BindIpAddrs::new(vec![IpAddr::V4(ip)]).unwrap(),
            public_tpu_addr: None,
            public_tpu_forwards_addr: None,
            public_tvu_addr: None,
            num_tvu_receive_sockets: MINIMUM_NUM_TVU_RECEIVE_SOCKETS,
            num_tvu_retransmit_sockets: MINIMUM_NUM_TVU_RECEIVE_SOCKETS,
            num_quic_endpoints: DEFAULT_NUM_QUIC_ENDPOINTS,
            num_votor_quic_endpoints: DEFAULT_NUM_VOTOR_QUIC_ENDPOINTS,
        };

        let node = Node::new_with_external_ip(&solana_pubkey::new_rand(), config);

        check_node_sockets(&node, IpAddr::V4(ip), port_range);
    }

    #[test]
    fn new_with_external_ip_test_gossip() {
        // Can't use VALIDATOR_PORT_RANGE because if this test runs in parallel with others, the
        // port returned by `bind_in_range()` might be snatched up before `Node::new_with_external_ip()` runs
        let port_range = localhost_port_range_for_tests();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let port = port_range.0;
        let config = NodeConfig {
            advertised_ip: ip,
            gossip_port: port,
            port_range,
            bind_ip_addrs: BindIpAddrs::new(vec![ip]).unwrap(),
            public_tpu_addr: None,
            public_tpu_forwards_addr: None,
            public_tvu_addr: None,
            num_tvu_receive_sockets: MINIMUM_NUM_TVU_RECEIVE_SOCKETS,
            num_tvu_retransmit_sockets: MINIMUM_NUM_TVU_RECEIVE_SOCKETS,
            num_quic_endpoints: DEFAULT_NUM_QUIC_ENDPOINTS,
            num_votor_quic_endpoints: DEFAULT_NUM_VOTOR_QUIC_ENDPOINTS,
        };

        let node = Node::new_with_external_ip(&solana_pubkey::new_rand(), config);

        check_node_sockets(&node, ip, port_range);
        check_sockets(&node.sockets.gossip, ip, port_range);
    }

    //test that all cluster_info objects only generate signed messages
    //when constructed with keypairs
    #[test]
    fn test_gossip_signature_verification() {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        //create new cluster info, leader, and peer
        let keypair = Keypair::new();
        let peer_keypair = Keypair::new();
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let peer = ContactInfo::new_localhost(&peer_keypair.pubkey(), 0);
        let cluster_info = ClusterInfo::new(
            contact_info,
            Arc::new(keypair),
            SocketAddrSpace::Unspecified,
        );
        let stakes = HashMap::<Pubkey, u64>::default();
        cluster_info.ping_cache.lock().unwrap().mock_pong(
            *peer.pubkey(),
            peer.gossip().unwrap(),
            Instant::now(),
        );
        cluster_info.insert_info(peer);
        cluster_info.gossip.refresh_push_active_set(
            &cluster_info.keypair(),
            cluster_info.my_shred_version(),
            &stakes,
            None, // gossip validators
            &cluster_info.ping_cache,
            &mut Vec::new(), // pings
            &SocketAddrSpace::Unspecified,
        );
        //check that all types of gossip messages are signed correctly
        cluster_info.flush_push_queue();
        let (entries, push_messages, _) = cluster_info.gossip.new_push_messages(
            &cluster_info.id(),
            timestamp(),
            &stakes,
            |_| true, // should_retain_crds_value
        );
        let push_messages = push_messages
            .into_iter()
            .map(|(pubkey, indices)| {
                let values = indices.into_iter().map(|k| entries[k].clone()).collect();
                (pubkey, values)
            })
            .collect::<HashMap<_, Vec<_>>>();
        // there should be some pushes ready
        assert!(!push_messages.is_empty());
        let sigverify_cache = SigVerifyCache::new();
        push_messages.values().for_each(|v| {
            v.par_iter()
                .for_each(|v| assert!(v.verify_with_cache(&sigverify_cache, false)))
        });

        let mut pings = Vec::new();
        let _ = cluster_info
            .gossip
            .new_pull_request(
                &thread_pool,
                cluster_info.keypair().deref(),
                cluster_info.my_shred_version(),
                timestamp(),
                None,
                &HashMap::new(),
                992, // max_bloom_filter_bytes
                &cluster_info.ping_cache,
                &mut pings,
                &cluster_info.socket_addr_space,
            )
            .ok()
            .unwrap();
    }

    #[test]
    fn test_refresh_vote_eviction() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);

        // Push MAX_LOCKOUT_HISTORY votes into gossip, one for each slot between
        // [lowest_vote_slot, lowest_vote_slot + MAX_LOCKOUT_HISTORY)
        let lowest_vote_slot = 1;
        let max_vote_slot = lowest_vote_slot + MAX_LOCKOUT_HISTORY as Slot;
        let mut first_vote = None;
        let mut prev_votes = vec![];
        for slot in lowest_vote_slot..max_vote_slot {
            prev_votes.push(slot);
            let unrefresh_vote = Vote::new(vec![slot], Hash::new_unique());
            let vote_ix = vote_instruction::vote(
                &Pubkey::new_unique(), // vote_pubkey
                &Pubkey::new_unique(), // authorized_voter_pubkey
                unrefresh_vote,
            );
            let vote_tx = Transaction::new_with_payer(
                &[vote_ix], // instructions
                None,       // payer
            );
            if first_vote.is_none() {
                first_vote = Some(vote_tx.clone());
            }
            cluster_info.push_vote(&prev_votes, vote_tx);
            // Sleep to avoid votes with same timestamp causing the insert to
            // fail when wallclocks collide (find_vote_index_to_evict breaks
            // ties by ms timestamp during eviction).
            // Since we only store MAX_VOTES, when conflict occurs we may end up evicting
            // the newer votes if all timestamps are the same.
            std::thread::sleep(Duration::from_millis(2));
        }

        // We should now have the MAX_VOTES most recent votes in CRDS, for slots
        // [max_vote_slot - MAX_VOTES, max_vote_slot)
        let initial_votes = cluster_info.get_votes(&mut Cursor::default());
        assert_eq!(initial_votes.len(), MAX_VOTES as usize);

        // Trying to refresh a vote less than all votes in gossip should do nothing
        let refresh_slot = lowest_vote_slot - 1;
        let refresh_vote = Vote::new(vec![refresh_slot], Hash::new_unique());
        let refresh_ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            refresh_vote,
        );
        let refresh_tx = Transaction::new_with_payer(
            &[refresh_ix], // instructions
            None,          // payer
        );
        cluster_info.refresh_vote(refresh_tx.clone(), refresh_slot);
        let current_votes = cluster_info.get_votes(&mut Cursor::default());
        assert_eq!(initial_votes, current_votes);
        assert!(
            !current_votes.contains(&refresh_tx),
            "Refresh on outdated vote should fail"
        );

        // Trying to refresh a vote should evict the first slot less than the refreshed vote slot
        let refresh_slot = max_vote_slot + 1;
        let refresh_vote = Vote::new(vec![refresh_slot], Hash::new_unique());
        let refresh_ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            refresh_vote,
        );
        let refresh_tx = Transaction::new_with_payer(
            &[refresh_ix], // instructions
            None,          // payer
        );
        cluster_info.refresh_vote(refresh_tx.clone(), refresh_slot);

        // This should evict the latest vote since it's for a slot less than refresh_slot
        let votes = cluster_info.get_votes(&mut Cursor::default());
        assert_eq!(votes.len(), MAX_VOTES as usize);
        assert!(votes.contains(&refresh_tx), "Refresh vote not found");
        assert!(!votes.contains(&first_vote.unwrap()));
    }

    #[test]
    fn test_refresh_vote() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);

        // Construct and push a vote for some other slot
        let unrefresh_slot = 5;
        let unrefresh_tower = vec![1, 3, unrefresh_slot];
        let unrefresh_vote = Vote::new(unrefresh_tower.clone(), Hash::new_unique());
        let unrefresh_ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            unrefresh_vote,
        );
        let unrefresh_tx = Transaction::new_with_payer(
            &[unrefresh_ix], // instructions
            None,            // payer
        );
        cluster_info.push_vote(&unrefresh_tower, unrefresh_tx.clone());
        let mut cursor = Cursor::default();
        let votes = cluster_info.get_votes(&mut cursor);
        assert_eq!(votes, vec![unrefresh_tx.clone()]);

        // Now construct vote for the slot to be refreshed later.
        let refresh_slot = unrefresh_slot + 1;
        let refresh_tower = vec![1, 3, unrefresh_slot, refresh_slot];
        let refresh_vote = Vote::new(refresh_tower, Hash::new_unique());
        let refresh_ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            refresh_vote.clone(),
        );
        let refresh_tx = Transaction::new_with_payer(
            &[refresh_ix], // instructions
            None,          // payer
        );

        // Trying to refresh vote when it doesn't yet exist in gossip
        // should add the vote without eviction if there is room in the gossip table.
        cluster_info.refresh_vote(refresh_tx.clone(), refresh_slot);

        // Should be two votes in gossip
        cursor = Cursor::default();
        let votes = cluster_info.get_votes(&mut cursor);
        assert_eq!(votes.len(), 2);
        assert!(votes.contains(&unrefresh_tx));
        assert!(votes.contains(&refresh_tx));

        // Refresh a few times, we should only have the latest update
        let mut latest_refresh_tx = refresh_tx;
        for _ in 0..10 {
            let latest_refreshed_recent_blockhash = Hash::new_unique();
            let new_signer = Keypair::new();
            let refresh_ix = vote_instruction::vote(
                &new_signer.pubkey(), // vote_pubkey
                &new_signer.pubkey(), // authorized_voter_pubkey
                refresh_vote.clone(),
            );
            latest_refresh_tx = Transaction::new_signed_with_payer(
                &[refresh_ix],
                None,
                &[&new_signer],
                latest_refreshed_recent_blockhash,
            );
            cluster_info.refresh_vote(latest_refresh_tx.clone(), refresh_slot);
            // Sleep to avoid votes with same timestamp causing later vote to not override prior vote
            std::thread::sleep(Duration::from_millis(1));
        }
        // The diff since `max_ts` should only be the latest refreshed vote
        let votes = cluster_info.get_votes(&mut cursor);
        assert_eq!(votes.len(), 1);
        assert_eq!(votes[0], latest_refresh_tx);

        // Should still be two votes in gossip
        let votes = cluster_info.get_votes(&mut Cursor::default());
        assert_eq!(votes.len(), 2);
        assert!(votes.contains(&unrefresh_tx));
        assert!(votes.contains(&latest_refresh_tx));
    }

    #[test]
    fn test_push_vote() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info =
            ClusterInfo::new(contact_info, keypair.clone(), SocketAddrSpace::Unspecified);

        // make sure empty crds is handled correctly
        let mut cursor = Cursor::default();
        let votes = cluster_info.get_votes(&mut cursor);
        assert_eq!(votes, vec![]);

        // add a vote
        let vote = Vote::new(
            vec![1, 3, 7], // slots
            Hash::new_unique(),
        );
        let ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            vote,
        );
        let tx = Transaction::new_with_payer(
            &[ix], // instructions
            None,  // payer
        );
        let tower = vec![7]; // Last slot in the vote.
        cluster_info.push_vote(&tower, tx.clone());

        let (labels, votes) = cluster_info.get_votes_with_labels(&mut cursor);
        assert_eq!(votes, vec![tx]);
        assert_eq!(labels.len(), 1);
        match labels[0] {
            CrdsValueLabel::Vote(_, pubkey) => {
                assert_eq!(pubkey, keypair.pubkey());
            }

            _ => panic!("Bad match"),
        }
        // make sure timestamp filter works
        let votes = cluster_info.get_votes(&mut cursor);
        assert_eq!(votes, vec![]);
    }

    fn new_vote_transaction(slots: Vec<Slot>) -> Transaction {
        let vote = Vote::new(slots, Hash::new_unique());
        let ix = vote_instruction::vote(
            &Pubkey::new_unique(), // vote_pubkey
            &Pubkey::new_unique(), // authorized_voter_pubkey
            vote,
        );
        Transaction::new_with_payer(
            &[ix], // instructions
            None,  // payer
        )
    }

    #[test]
    fn test_push_votes_with_tower() {
        let get_vote_slots = |cluster_info: &ClusterInfo| -> Vec<Slot> {
            let (labels, _) = cluster_info.get_votes_with_labels(&mut Cursor::default());
            let gossip_crds = cluster_info.gossip.crds.read();
            let mut vote_slots = HashSet::new();
            for label in labels {
                let CrdsData::Vote(_, vote) = &gossip_crds.get::<&CrdsData>(&label).unwrap() else {
                    panic!("this should not happen!");
                };
                assert!(vote_slots.insert(vote.slot().unwrap()));
            }
            vote_slots.into_iter().sorted().collect()
        };
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);
        let mut tower = Vec::new();

        // Evict the oldest vote
        for k in 0..2 * MAX_LOCKOUT_HISTORY {
            let slot = k as Slot;
            tower.push(slot);
            let vote = new_vote_transaction(vec![slot]);
            cluster_info.push_vote(&tower, vote);

            let vote_slots = get_vote_slots(&cluster_info);
            let min_vote = k.saturating_sub(MAX_VOTES as usize - 1) as u64;
            assert!(vote_slots.into_iter().eq(min_vote..=(k as u64)));
            sleep(Duration::from_millis(1));
        }

        // Attempting to push an older vote will panic
        let slot = 30;
        tower.clear();
        tower.extend(0..=slot);
        let vote = new_vote_transaction(vec![slot]);
        // `KeyedRateLimiter` is not unwind-safe; this test only checks the panic.
        assert!(
            panic::catch_unwind(panic::AssertUnwindSafe(|| {
                cluster_info.push_vote(&tower, vote)
            }))
            .err()
            .and_then(|a| a
                .downcast_ref::<String>()
                .map(|s| { s.starts_with("Submitting old vote") }))
            .unwrap_or_default()
        );
    }

    #[test]
    fn test_push_epoch_slots() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);
        let slots = cluster_info.get_epoch_slots(&mut Cursor::default());
        assert!(slots.is_empty());
        cluster_info.push_epoch_slots(&[0]);

        let mut cursor = Cursor::default();
        let slots = cluster_info.get_epoch_slots(&mut cursor);
        assert_eq!(slots.len(), 1);

        let slots = cluster_info.get_epoch_slots(&mut cursor);
        assert!(slots.is_empty());
    }

    #[test]
    fn test_push_epoch_slots_wraps() {
        let keypair = Arc::new(Keypair::new());
        let pubkey = keypair.pubkey();
        let contact_info = ContactInfo::new_localhost(&pubkey, 0);
        let cluster_info =
            ClusterInfo::new(contact_info, keypair.clone(), SocketAddrSpace::Unspecified);
        let mut rng = StdRng::seed_from_u64(0);
        let slots: Vec<Slot> = repeat_with(|| rng.random_range(1..32))
            .scan(0, |slot, step| {
                *slot += step;
                Some(*slot)
            })
            .take(32_000)
            .collect();
        let mut epoch_slots = EpochSlots::new(pubkey, timestamp());
        let num_slots = epoch_slots.fill(&slots, timestamp());
        assert!(num_slots < slots.len());
        let next_slot = slots[num_slots];
        assert_eq!(epoch_slots.clone().fill(&[next_slot], timestamp()), 0);

        let value = CrdsValue::new(
            CrdsData::EpochSlots(crds_data::MAX_EPOCH_SLOTS - 1, epoch_slots),
            keypair.as_ref(),
        );
        cluster_info
            .gossip
            .crds
            .write()
            .insert(value, timestamp(), GossipRoute::LocalMessage)
            .unwrap();
        cluster_info.push_epoch_slots(&[next_slot]);

        let crds = cluster_info.gossip.crds.read();
        let label = CrdsValueLabel::EpochSlots(0, pubkey);
        let value = crds.get::<&CrdsValue>(&label).unwrap();
        assert!(value.sanitize().is_ok());
        assert_eq!(
            value.epoch_slots().unwrap().to_slots(next_slot).next(),
            Some(next_slot)
        );
        let invalid_label = CrdsValueLabel::EpochSlots(crds_data::MAX_EPOCH_SLOTS, pubkey);
        assert!(crds.get::<&CrdsValue>(&invalid_label).is_none());
    }

    #[test]
    fn test_append_entrypoint_to_pulls() {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        let entrypoint_pubkey = solana_pubkey::new_rand();
        let entrypoint = ContactInfo::new_localhost(&entrypoint_pubkey, timestamp());
        cluster_info.set_entrypoint(entrypoint.clone());
        let (pings, pulls) = cluster_info.old_pull_requests(&thread_pool, None, &HashMap::new());
        assert!(pings.is_empty());
        assert_eq!(pulls.len(), MIN_NUM_BLOOM_FILTERS);
        for (addr, msg) in pulls {
            assert_eq!(addr, entrypoint.gossip().unwrap());
            match msg {
                Protocol::PullRequest(_, value) => {
                    assert!(value.verify_with_cache(&SigVerifyCache::new(), false));
                    assert_eq!(value.pubkey(), cluster_info.id())
                }
                _ => panic!("wrong protocol"),
            }
        }
        // now add this message back to the table and make sure after the next pull, the entrypoint is unset
        let entrypoint_crdsvalue = CrdsValue::new_unsigned(CrdsData::from(&entrypoint));
        let cluster_info = Arc::new(cluster_info);
        let stakes = HashMap::from([(Pubkey::new_unique(), 1u64)]);
        let timeouts = cluster_info.gossip.make_timeouts(
            cluster_info.id(),
            &stakes,
            Duration::from_millis(cluster_info.gossip.pull.crds_timeout),
        );
        cluster_info.handle_pull_response(vec![entrypoint_crdsvalue], &timeouts);
        let (pings, pulls) = cluster_info.old_pull_requests(&thread_pool, None, &HashMap::new());
        assert_eq!(pings.len(), 1);
        assert_eq!(pulls.len(), MIN_NUM_BLOOM_FILTERS);
        assert_eq!(*cluster_info.entrypoints.read(), vec![entrypoint]);
    }

    /// The intro push goes to an entrypoint only while its contact info is absent from CRDS.
    /// Once it is there, with or without a cached pong, pull rounds send no push to it.
    #[test_case(false; "without_cached_pong")]
    #[test_case(true; "with_cached_pong")]
    fn test_push_contact_info_to_unknown_entrypoint(cached_pong: bool) {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        let mut entrypoint = ContactInfo::new_localhost(&solana_pubkey::new_rand(), timestamp());
        entrypoint
            .set_gossip(socketaddr!("127.0.0.2:1234"))
            .unwrap();
        let entrypoint_addr = entrypoint.gossip().unwrap();
        let pushes = |cluster_info: &ClusterInfo| {
            cluster_info
                .new_pull_requests(&thread_pool, None, &HashMap::new())
                .filter_map(|(addr, msg)| match msg {
                    Protocol::PushMessage(from, values) => Some((addr, from, values)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // The entrypoint's contact info is not in CRDS: our contact info is pushed to it.
        let mut entrypoint_entry = ContactInfo::new_gossip_entry_point(&entrypoint_addr);
        entrypoint_entry.set_wallclock(0); // never throttled
        cluster_info.set_entrypoint(entrypoint_entry);
        let [(addr, from, values)] = pushes(&cluster_info).try_into().unwrap();
        assert_eq!(addr, entrypoint_addr);
        assert_eq!(from, cluster_info.id());
        let [value] = values.try_into().unwrap();
        assert_eq!(value.contact_info().unwrap().pubkey(), &cluster_info.id());

        // The entrypoint's contact info is in CRDS, with or without a pong: nothing is pushed.
        let entrypoint_pubkey = *entrypoint.pubkey();
        cluster_info.insert_info(entrypoint);
        if cached_pong {
            cluster_info.ping_cache.lock().unwrap().mock_pong(
                entrypoint_pubkey,
                entrypoint_addr,
                Instant::now(),
            );
        }
        cluster_info.entrypoints.write()[0].set_wallclock(0); // never throttled
        assert!(
            pushes(&cluster_info).is_empty(),
            "entrypoint in CRDS, should not push own contact info (cached_pong={cached_pong})"
        );
    }

    /// An entrypoint whose address fails the socket sanitizer gets neither a pull request
    /// nor the intro push.
    #[test]
    fn test_entrypoint_without_gossip_addr_is_skipped() {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        // `--entrypoint 0.0.0.0:8001` passes the CLI check but not the socket
        // sanitizer, so the entry has no gossip address to pull from or push to.
        let entrypoint = ContactInfo::new_gossip_entry_point(&socketaddr!("0.0.0.0:8001"));
        assert_eq!(entrypoint.gossip(), None);
        cluster_info.set_entrypoint(entrypoint);
        assert_eq!(
            cluster_info
                .new_pull_requests(&thread_pool, None, &HashMap::new())
                .count(),
            0
        );
    }

    #[test]
    fn test_tvu_peers_and_stakes() {
        let keypair = Arc::new(Keypair::new());
        let d = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let cluster_info = ClusterInfo::new(d.clone(), keypair, SocketAddrSpace::Unspecified);
        let mut stakes = HashMap::new();

        // no stake
        let id = Pubkey::from([1u8; 32]);
        let contact_info = ContactInfo::new_localhost(&id, timestamp());
        cluster_info.insert_info(contact_info);

        // normal
        let id2 = Pubkey::from([2u8; 32]);
        let mut contact_info = ContactInfo::new_localhost(&id2, timestamp());
        cluster_info.insert_info(contact_info.clone());
        stakes.insert(id2, 10);

        // duplicate
        contact_info.set_wallclock(timestamp() + 1);
        cluster_info.insert_info(contact_info);

        // no tvu
        let id3 = Pubkey::from([3u8; 32]);
        let mut contact_info = ContactInfo::new_localhost(&id3, timestamp());
        contact_info.remove_tvu();
        cluster_info.insert_info(contact_info);
        stakes.insert(id3, 10);

        // normal but with different shred version
        let id4 = Pubkey::from([4u8; 32]);
        let mut contact_info = ContactInfo::new_localhost(&id4, timestamp());
        contact_info.set_shred_version(1);
        assert_ne!(contact_info.shred_version(), d.shred_version());
        cluster_info.insert_info(contact_info);
        stakes.insert(id4, 10);
    }

    #[test]
    fn test_pull_from_entrypoint_if_not_present() {
        let thread_pool = ThreadPoolBuilder::new().build().unwrap();
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        let entrypoint_pubkey = solana_pubkey::new_rand();
        let mut entrypoint = ContactInfo::new_localhost(&entrypoint_pubkey, timestamp());
        entrypoint
            .set_gossip(socketaddr!("127.0.0.2:1234"))
            .unwrap();
        cluster_info.set_entrypoint(entrypoint.clone());

        let mut stakes = HashMap::new();

        let other_node_pubkey = solana_pubkey::new_rand();
        let other_node = ContactInfo::new_localhost(&other_node_pubkey, timestamp());
        assert_ne!(other_node.gossip().unwrap(), entrypoint.gossip().unwrap());
        cluster_info.ping_cache.lock().unwrap().mock_pong(
            *other_node.pubkey(),
            other_node.gossip().unwrap(),
            Instant::now(),
        );
        cluster_info.insert_info(other_node.clone());
        stakes.insert(other_node_pubkey, 10);

        // Pull request 1:  `other_node` is present but `entrypoint` was just added (so it has a
        // fresh timestamp).  There should only be one pull request to `other_node`
        let (pings, pulls) = cluster_info.old_pull_requests(&thread_pool, None, &stakes);
        assert!(pings.is_empty());
        assert_eq!(pulls.len(), MIN_NUM_BLOOM_FILTERS);
        assert!(
            pulls
                .into_iter()
                .all(|(addr, _)| addr == other_node.gossip().unwrap())
        );

        // Pull request 2: pretend it's been a while since we've pulled from `entrypoint`.  There should
        // now be two pull requests
        cluster_info.entrypoints.write()[0].set_wallclock(0);
        let (pings, pulls) = cluster_info.old_pull_requests(&thread_pool, None, &stakes);
        assert!(pings.is_empty());
        assert_eq!(pulls.len(), 2 * MIN_NUM_BLOOM_FILTERS);
        for node in [&other_node, &entrypoint] {
            assert_eq!(
                pulls
                    .iter()
                    .filter(|(addr, _)| *addr == node.gossip().unwrap())
                    .count(),
                MIN_NUM_BLOOM_FILTERS
            );
        }
        // Pull request 3:  `other_node` is present and `entrypoint` was just pulled from.  There should
        // only be one pull request to `other_node`
        let (pings, pulls) = cluster_info.old_pull_requests(&thread_pool, None, &stakes);
        assert!(pings.is_empty());
        assert_eq!(pulls.len(), MIN_NUM_BLOOM_FILTERS);
        assert!(
            pulls
                .into_iter()
                .all(|(addr, _)| addr == other_node.gossip().unwrap())
        );
    }

    #[test]
    fn test_query_contact_infos() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);
        let present = Pubkey::new_unique();
        cluster_info.insert_info(ContactInfo::new_localhost(&present, timestamp()));
        let absent = Pubkey::new_unique();
        let non_contact = Pubkey::new_unique();
        cluster_info
            .gossip
            .crds
            .write()
            .insert(
                CrdsValue::new_unsigned(CrdsData::EpochSlots(0, EpochSlots::new(non_contact, 0))),
                0,
                GossipRoute::LocalMessage,
            )
            .expect("the first EpochSlots value for this pubkey should be accepted");
        let peers = [absent, present, cluster_info.id(), present, non_contact];
        let results = cluster_info.query_contact_infos(&peers, |node| *node.pubkey());
        assert_eq!(
            results,
            vec![
                (absent, None),
                (present, Some(present)),
                (cluster_info.id(), Some(cluster_info.id())),
                (present, Some(present)),
                (non_contact, None),
            ],
            "results must preserve input order, duplicates, and missing ContactInfo"
        );
        assert!(
            cluster_info
                .query_contact_infos([], |_| {
                    unreachable!("an empty peer list must not invoke the query")
                })
                .is_empty(),
            "an empty peer list must yield no results"
        );
    }

    #[test]
    fn test_collect_nodes() {
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
        let cluster_info = ClusterInfo::new(contact_info, keypair, SocketAddrSpace::Unspecified);
        // More nodes than fit in one chunk.
        let pubkeys: Vec<Pubkey> = repeat_with(Pubkey::new_unique)
            .take(LOCK_CHUNK_SIZE + 1)
            .collect();
        for pubkey in &pubkeys {
            cluster_info.insert_info(ContactInfo::new_localhost(pubkey, timestamp()));
        }
        let mut expected = pubkeys.clone();
        expected.sort_unstable();
        let check = |nodes: Vec<ContactInfo>| {
            let mut nodes: Vec<Pubkey> = nodes.iter().map(|node| *node.pubkey()).collect();
            nodes.sort_unstable();
            assert_eq!(
                nodes, expected,
                "query must return each other node exactly once"
            );
        };
        check(cluster_info.rpc_peers());
        check(cluster_info.gossip_peers());
        check(cluster_info.tvu_peers(ContactInfo::clone));
        check(cluster_info.repair_peers());
        check(cluster_info.tpu_peers());
        let all_peers = cluster_info.all_peers();
        assert_eq!(
            all_peers.len(),
            pubkeys.len() + 1,
            "all_peers must include this node"
        );
        check(
            all_peers
                .into_iter()
                .map(|(node, _)| node)
                .filter(|node| node.pubkey() != &cluster_info.id())
                .collect(),
        );
    }

    #[test]
    fn test_repair_peers() {
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        for _ in 0..10 {
            let other_node_pubkey = solana_pubkey::new_rand();
            let other_node = ContactInfo::new_localhost(&other_node_pubkey, timestamp());
            cluster_info.insert_info(other_node);
        }
        assert_eq!(cluster_info.repair_peers().len(), 10);
    }

    #[test]
    fn test_push_epoch_slots_large() {
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = ClusterInfo::new(
            ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp()),
            node_keypair,
            SocketAddrSpace::Unspecified,
        );
        //random should be hard to compress
        let mut rng = rand::rng();
        let range: Vec<Slot> = repeat_with(|| rng.random_range(1..32))
            .scan(0, |slot, step| {
                *slot += step;
                Some(*slot)
            })
            .take(32000)
            .collect();
        cluster_info.push_epoch_slots(&range[..16000]);
        cluster_info.push_epoch_slots(&range[16000..]);
        let slots = cluster_info.get_epoch_slots(&mut Cursor::default());
        let slots: Vec<_> = slots.iter().flat_map(|x| x.to_slots(0)).collect();
        assert_eq!(slots, range);
    }

    #[test]
    fn test_process_entrypoint_without_adopt_shred_version() {
        let node_keypair = Arc::new(Keypair::new());
        let cluster_info = Arc::new(ClusterInfo::new(
            {
                let mut contact_info =
                    ContactInfo::new_localhost(&node_keypair.pubkey(), timestamp());
                contact_info.set_shred_version(2);
                contact_info
            },
            node_keypair,
            SocketAddrSpace::Unspecified,
        ));
        assert_eq!(cluster_info.my_shred_version(), 2);

        // Simulating starting up with default entrypoint, no known id, only a gossip
        // address
        let entrypoint_gossip_addr = socketaddr!("127.0.0.2:1234");
        let mut entrypoint = ContactInfo::new_localhost(&Pubkey::default(), timestamp());
        entrypoint.set_gossip(entrypoint_gossip_addr).unwrap();
        assert_eq!(entrypoint.shred_version(), 0);
        cluster_info.set_entrypoint(entrypoint);

        // Simulate getting entrypoint ContactInfo from gossip
        let mut gossiped_entrypoint_info =
            ContactInfo::new_localhost(&solana_pubkey::new_rand(), timestamp());
        gossiped_entrypoint_info
            .set_gossip(entrypoint_gossip_addr)
            .unwrap();
        gossiped_entrypoint_info.set_shred_version(1);
        cluster_info.insert_info(gossiped_entrypoint_info.clone());

        // Adopt the entrypoint's gossiped contact info and verify
        let entrypoints_processed = ClusterInfo::process_entrypoints(&cluster_info);
        assert_eq!(cluster_info.entrypoints.read().len(), 1);
        assert_eq!(cluster_info.entrypoints.read()[0], gossiped_entrypoint_info,);
        assert!(entrypoints_processed);
        assert_eq!(cluster_info.my_shred_version(), 2); // <--- No change to shred version
    }

    #[test]
    fn test_get_duplicate_shreds() {
        let host1_key = Arc::new(Keypair::new());
        let node = Node::new_localhost_with_pubkey(&host1_key.pubkey());
        let cluster_info = Arc::new(ClusterInfo::new(
            node.info,
            host1_key.clone(),
            SocketAddrSpace::Unspecified,
        ));
        let mut cursor = Cursor::default();
        assert!(cluster_info.get_duplicate_shreds(&mut cursor).is_empty());

        let mut rng = rand::rng();
        let (slot, parent_slot, reference_tick, version) = (53084024, 53084023, 0, 0);
        let shredder = Shredder::new(slot, parent_slot, reference_tick, version).unwrap();
        let next_shred_index = 352;
        let leader = Arc::new(Keypair::new());
        let shred1 = new_rand_shred(&mut rng, next_shred_index, &shredder, &leader);
        let shred2 = new_rand_shred(&mut rng, next_shred_index, &shredder, &leader);
        assert!(
            cluster_info
                .push_duplicate_shred(&shred1, shred2.payload())
                .is_ok()
        );
        cluster_info.flush_push_queue();
        let entries = cluster_info.get_duplicate_shreds(&mut cursor);
        // One duplicate shred proof is split into 3 chunks.
        assert_eq!(3, entries.len());
        for (i, shred_data) in entries.iter().enumerate() {
            assert_eq!(shred_data.from, host1_key.pubkey());
            assert_eq!(shred_data.slot, 53084024);
            assert_eq!(shred_data.chunk_index() as usize, i);
        }

        let slot = 53084025;
        let shredder = Shredder::new(slot, parent_slot, reference_tick, version).unwrap();
        let next_shred_index = 384;
        let shred3 = new_rand_shred(&mut rng, next_shred_index, &shredder, &leader);
        let shred4 = new_rand_shred(&mut rng, next_shred_index, &shredder, &leader);
        assert!(
            cluster_info
                .push_duplicate_shred(&shred3, shred4.payload())
                .is_ok()
        );
        cluster_info.flush_push_queue();
        let entries1 = cluster_info.get_duplicate_shreds(&mut cursor);
        // One duplicate shred proof is split into 3 chunks.
        assert_eq!(3, entries1.len());
        for (i, shred_data) in entries1.iter().enumerate() {
            assert_eq!(shred_data.from, host1_key.pubkey());
            assert_eq!(shred_data.slot, 53084025);
            assert_eq!(shred_data.chunk_index() as usize, i);
        }
    }

    #[test]
    fn test_contact_trace() {
        agave_logger::setup();
        let keypair44 = Arc::new(
            Keypair::try_from(
                [
                    66, 88, 3, 70, 228, 215, 125, 64, 130, 183, 180, 98, 22, 166, 201, 234, 89, 80,
                    135, 24, 228, 35, 20, 52, 105, 130, 50, 51, 46, 229, 244, 108, 70, 57, 45, 247,
                    57, 177, 39, 126, 190, 238, 50, 96, 186, 208, 28, 168, 148, 56, 9, 106, 92,
                    213, 63, 205, 252, 225, 244, 101, 77, 182, 4, 2,
                ]
                .as_ref(),
            )
            .unwrap(),
        );

        let cluster_info44 = Arc::new({
            let node = Node::new_localhost_with_pubkey(&keypair44.pubkey());
            ClusterInfo::new(node.info, keypair44.clone(), SocketAddrSpace::Unspecified)
        });

        fn check_table_layout(trace: String) {
            let line_lengths = trace.lines().map(|l| l.len()).collect::<Vec<_>>();
            for &ll in line_lengths.iter().take(3) {
                assert_eq!(
                    ll, line_lengths[0],
                    "Line length mismatch, check table layout!"
                );
            }
        }

        let trace = cluster_info44.contact_info_trace();
        info!("cluster:\n{trace}");
        check_table_layout(trace);

        let trace = cluster_info44.rpc_info_trace();
        info!("rpc:\n{trace}");
        check_table_layout(trace);
    }

    #[test]
    fn test_rpc_info_trace() {
        let mut rpc_node = ContactInfo::new_localhost(&Pubkey::new_unique(), timestamp());
        rpc_node.set_rpc((Ipv4Addr::new(1, 2, 3, 4), 1234)).unwrap();
        rpc_node
            .set_rpc_pubsub((Ipv4Addr::new(5, 6, 7, 8), 5678))
            .unwrap();
        let rpc_info_trace = |socket_addr_space| {
            let keypair = Arc::new(Keypair::new());
            let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), timestamp());
            let cluster_info = ClusterInfo::new(contact_info, keypair, socket_addr_space);
            // More nodes than fit in one chunk.
            for _ in 0..LOCK_CHUNK_SIZE {
                let node = ContactInfo::new_localhost(&Pubkey::new_unique(), timestamp());
                cluster_info.insert_info(node);
                let (spy, _, _) = ClusterInfo::spy_node(Pubkey::new_unique(), 0);
                cluster_info.insert_info(spy);
            }
            cluster_info.insert_info(rpc_node.clone());
            cluster_info.rpc_info_trace()
        };
        let is_rpc_node_row = |line: &str| {
            line.starts_with("1.2.3.4 ")
                && line.contains(&rpc_node.pubkey().to_string())
                && line.contains("| 1234 |5.6.7.8:5678|")
        };

        let trace = rpc_info_trace(SocketAddrSpace::Unspecified);
        let lines: Vec<_> = trace.lines().collect();
        let rows = &lines[2..lines.len() - 2];
        assert_eq!(rows.len(), LOCK_CHUNK_SIZE + 2, "{trace}");
        assert_eq!(rows.iter().filter(|l| is_rpc_node_row(l)).count(), 1);
        assert_eq!(rows.iter().filter(|l| l.contains(" me|")).count(), 1);
        for line in rows.iter().filter(|l| !is_rpc_node_row(l)) {
            assert!(line.starts_with("127.0.0.1 "), "{line}");
            assert_eq!(line.len(), lines[0].len(), "{line}");
        }
        let footer = format!("\nRPC Enabled Nodes: {}\n", LOCK_CHUNK_SIZE + 2);
        assert!(trace.ends_with(&footer), "{trace}");

        let trace = rpc_info_trace(SocketAddrSpace::Global);
        let lines: Vec<_> = trace.lines().collect();
        assert_eq!(lines.len(), 5, "{trace}");
        assert!(is_rpc_node_row(lines[2]), "{trace}");
        assert!(trace.ends_with("\nRPC Enabled Nodes: 1\n"), "{trace}");
    }

    #[test]
    fn test_retain_matching_shred_versions() {
        let self_shred_version = 5555;
        let keypair = Arc::new(Keypair::new());
        let contact_info = ContactInfo::new_localhost(&keypair.pubkey(), 0);
        let caller = CrdsValue::new(CrdsData::from(contact_info.clone()), &keypair);
        let cluster_info =
            ClusterInfo::new(contact_info, keypair.clone(), SocketAddrSpace::Unspecified);
        let known_pubkey = Pubkey::new_unique();
        let unknown_pubkey = Pubkey::new_unique();
        // Four reusable values and whether the filter must keep each one.
        let fixtures = [
            (
                CrdsData::from(ContactInfo::new(unknown_pubkey, 0, self_shred_version)),
                true,
            ),
            (
                CrdsData::from(ContactInfo::new(known_pubkey, 0, self_shred_version + 1)),
                false,
            ),
            (
                CrdsData::EpochSlots(0, EpochSlots::new(known_pubkey, 0)),
                true,
            ),
            (
                CrdsData::EpochSlots(0, EpochSlots::new(unknown_pubkey, 0)),
                false,
            ),
        ]
        .map(|(data, keep)| (CrdsValue::new_unsigned(data), keep));
        cluster_info
            .gossip
            .crds
            .write()
            .insert(fixtures[1].0.clone(), 0, GossipRoute::LocalMessage)
            .unwrap();
        // The first two chunks span batch boundaries and fill both scratch
        // buffers. Include more empty messages than fit in a chunk and end
        // with a partial chunk.
        let message_lengths = [
            vec![1; LOCK_CHUNK_SIZE - 1],
            vec![MAX_CRDS_VALUES_PER_PACKET],
            vec![1; LOCK_CHUNK_SIZE - 1],
            vec![MAX_CRDS_VALUES_PER_PACKET],
            vec![0; LOCK_CHUNK_SIZE + 1],
            vec![0, 1, 2, 3, 4, 0],
            vec![LOCK_CHUNK_SIZE + 1],
        ];
        let addr = SocketAddr::from(([127, 0, 0, 1], 8000));
        let mut packets = vec![];
        let mut expected = vec![];
        let mut num_push_skipped = 0;
        let mut num_pull_skipped = 0;
        for lengths in message_lengths {
            let mut batch = vec![];
            for (k, num_values) in lengths.into_iter().enumerate() {
                let mut values = vec![];
                let mut kept = vec![];
                for (value, keep) in fixtures
                    .iter()
                    .cycle()
                    .skip(k % fixtures.len())
                    .take(num_values)
                {
                    if *keep {
                        kept.push(value.clone());
                    }
                    values.push(value.clone());
                }
                if values.len() > LOCK_CHUNK_SIZE {
                    kept.clear();
                }
                let num_skipped = (values.len() - kept.len()) as u64;
                expected.push(kept);
                let msg = if k % 2 == 0 {
                    num_push_skipped += num_skipped;
                    Protocol::PushMessage(keypair.pubkey(), values)
                } else {
                    num_pull_skipped += num_skipped;
                    Protocol::PullResponse(keypair.pubkey(), values)
                };
                batch.push((addr, msg));
            }
            let ping = Ping::new([0; 32], &keypair);
            batch.push((addr, Protocol::PongMessage(Pong::new(&ping, &keypair))));
            batch.push((addr, Protocol::PingMessage(ping)));
            let request = Protocol::PullRequest(CrdsFilter::default(), caller.clone());
            batch.push((addr, request));
            batch.push((
                addr,
                Protocol::PruneMessage(Pubkey::default(), PruneData::default()),
            ));
            packets.push(batch);
        }
        let layout = |packets: &[Vec<(SocketAddr, Protocol)>]| -> Vec<Vec<_>> {
            packets
                .iter()
                .map(|batch| {
                    batch
                        .iter()
                        .map(|(addr, msg)| (*addr, std::mem::discriminant(msg)))
                        .collect()
                })
                .collect()
        };
        let expected_layout = layout(&packets);
        cluster_info.retain_matching_shred_versions(&mut packets, self_shred_version);
        assert_eq!(
            layout(&packets),
            expected_layout,
            "filter must keep every message, in order and of the same type"
        );
        let retained: Vec<Vec<CrdsValue>> = packets
            .into_iter()
            .flatten()
            .filter_map(|(_, msg)| match msg {
                Protocol::PushMessage(_, values) | Protocol::PullResponse(_, values) => {
                    Some(values)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            retained, expected,
            "filter must keep exactly the values marked to keep"
        );
        let stats = &cluster_info.stats;
        assert_eq!(
            (
                stats.skip_push_message_shred_version.load_relaxed(),
                stats.skip_pull_response_shred_version.load_relaxed(),
            ),
            (num_push_skipped, num_pull_skipped),
            "skip counts must match the values discarded"
        );
    }

    #[test]
    fn test_matches_shred_version() {
        let self_shred_version = 5555;
        let mut crds = Crds::default();
        let mut rng = rand::rng();
        let keypair = Keypair::new();

        // create contact info with matching shred version
        let contact_info = ContactInfo::new(
            keypair.pubkey(),
            /*wallclock:*/ 1234567890,
            self_shred_version,
        );
        let ci = CrdsValue::new(CrdsData::ContactInfo(contact_info), &keypair);

        assert!(
            matches_shred_version(&ci, self_shred_version, &crds),
            "ContactInfo with a matching shred version must be kept"
        );

        let contact_info_wrong_shred_version =
            ContactInfo::new(keypair.pubkey(), /*wallclock:*/ 1234567890, 1);
        let ci_wrong_shred_version = CrdsValue::new(
            CrdsData::ContactInfo(contact_info_wrong_shred_version),
            &keypair,
        );

        assert!(
            !matches_shred_version(&ci_wrong_shred_version, self_shred_version, &crds),
            "ContactInfo with a different shred version must be discarded"
        );

        let epoch_slots = EpochSlots::new_rand(&mut rng, Some(keypair.pubkey()));
        let es = CrdsValue::new_unsigned(CrdsData::EpochSlots(0, epoch_slots));
        assert!(
            !matches_shred_version(&es, self_shred_version, &crds),
            "EpochSlots must be discarded while the table has nothing from its node"
        );

        // Insert ContactInfo with different pubkey than EpochSlot
        let keypair2 = Keypair::new();
        let ci_wrong_pubkey = CrdsValue::new(
            CrdsData::ContactInfo(ContactInfo::new(
                keypair2.pubkey(),
                /*wallclock:*/ 1234567890,
                self_shred_version,
            )),
            &keypair2,
        );
        crds.insert(ci_wrong_pubkey, /*now=*/ 0, GossipRoute::LocalMessage)
            .expect("table has nothing from keypair2");

        let epoch_slots = EpochSlots::new_rand(&mut rng, Some(keypair.pubkey()));
        let es: CrdsValue = CrdsValue::new_unsigned(CrdsData::EpochSlots(0, epoch_slots));
        assert!(
            !matches_shred_version(&es, self_shred_version, &crds),
            "EpochSlots must be discarded while the table only has other nodes' values"
        );

        // Now insert ContactInfo with same pubkey as EpochSlot
        crds.insert(ci.clone(), /*now=*/ 0, GossipRoute::LocalMessage)
            .expect("table has nothing from keypair");
        assert!(
            matches_shred_version(&es, self_shred_version, &crds),
            "EpochSlots must be kept once the table has a value from its node"
        );

        // Test multiple ContactInfo/EpochSlot with various shred versions. Crds table contains ContactInfo from `keypair`
        let keypair3 = Keypair::new();
        let keypair4 = Keypair::new();
        let entries = [
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair2.pubkey(),
                    /*wallclock:*/ 1234567890,
                    self_shred_version,
                )),
                &keypair2,
            ),
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair3.pubkey(),
                    /*wallclock:*/ 1234567890,
                    1,
                )),
                &keypair3,
            ),
            CrdsValue::new_unsigned(CrdsData::EpochSlots(
                0,
                EpochSlots::new_rand(&mut rng, Some(keypair.pubkey())),
            )),
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair.pubkey(),
                    /*wallclock:*/ 1234567890,
                    self_shred_version,
                )),
                &keypair4,
            ),
        ];
        assert_eq!(
            entries.map(|value| matches_shred_version(&value, self_shred_version, &crds)),
            [true, false, true, true],
            "only the ContactInfo with a different shred version must be discarded"
        );

        // Remove ContactInfo with matching pubkey as EpochSlot
        crds.remove(&ci.label(), /* now */ 0);

        // Test multiple ContactInfo with various shred versions. Crds table has nothing from `keypair`
        let entries = [
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair2.pubkey(),
                    /*wallclock:*/ 1234567890,
                    self_shred_version,
                )),
                &keypair2,
            ),
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair3.pubkey(),
                    /*wallclock:*/ 1234567890,
                    1,
                )),
                &keypair3,
            ),
            CrdsValue::new_unsigned(CrdsData::EpochSlots(
                0,
                EpochSlots::new_rand(&mut rng, Some(keypair.pubkey())),
            )),
            CrdsValue::new(
                CrdsData::ContactInfo(ContactInfo::new(
                    keypair.pubkey(),
                    /*wallclock:*/ 1234567890,
                    self_shred_version,
                )),
                &keypair,
            ),
        ];
        assert_eq!(
            entries.map(|value| matches_shred_version(&value, self_shred_version, &crds)),
            [true, false, false, true],
            "the ContactInfo with a different shred version and the EpochSlots must be discarded"
        );
    }
}
