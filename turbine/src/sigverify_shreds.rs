use {
    agave_shred_wire_format::constants::Nonce,
    agave_worker_pool::{ResultRecvError, ResultWorkerPool, TrySendError, WorkerPoolConfig},
    crossbeam_channel::{Receiver, RecvTimeoutError, SendError, Sender},
    itertools::Itertools,
    solana_clock::Slot,
    solana_gossip::cluster_info::ClusterInfo,
    solana_hash::Hash,
    solana_ledger::{
        blockstore_meta::BlockLocation,
        leader_schedule_cache::LeaderScheduleCache,
        shred::{
            self, Shred,
            filter::{RETRANSMIT_SHRED_BATCH_SIZE, RetransmitSender},
            layout::{is_retransmitter_signed_variant, set_retransmitter_signature},
        },
        sigverify_shreds::{LruCache, SlotPubkeys, VerifiedShred, verify_shred_cpu},
    },
    solana_perf::{
        deduper::Deduper,
        packet::{BytesPacket, PacketBatch},
    },
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::Bank,
        bank_forks::{BankForks, SharableBanks},
    },
    solana_signature::Signature,
    solana_signer::Signer,
    std::{
        num::NonZeroUsize,
        sync::{Arc, RwLock},
        thread::{Builder, JoinHandle},
        time::{Duration, Instant},
    },
};

// 34MB where each cache entry is 136 bytes.
const SIGVERIFY_LRU_CACHE_CAPACITY: usize = 1 << 18;

const DEDUPER_FALSE_POSITIVE_RATE: f64 = 0.001;
const DEDUPER_NUM_BITS: u64 = 637_534_199; // 76MB
const DEDUPER_RESET_CYCLE: Duration = Duration::from_secs(5 * 60);

/// Maximum number of packet batches processed in a single sigverify iteration.
///
/// In case of legitimate sigverify traffic sigverify stage keeps up with fetch stage and processes
/// one packet batch per iteration. If a backlog accumulates, this limits each iteration to
/// `SIGVERIFY_SHRED_BATCH_SIZE` batches, each up to `PACKETS_PER_BATCH` shreds.
const SIGVERIFY_SHRED_BATCH_SIZE: NonZeroUsize = NonZeroUsize::new(128).unwrap();

#[allow(clippy::enum_variant_names)]
enum ShredSigverifyError {
    RecvDisconnected,
    RecvTimeout,
    SendError,
}

pub type RepairNonceLocationLookup = dyn Fn(Nonce) -> Option<BlockLocation> + Send + Sync;

#[derive(Default)]
struct WorkerStats {
    num_discards_post: usize,
    num_duplicates: usize,
    /// This means the OutstandingRequests cache is saturated and we
    /// threw away a verified shred due to lack of the storage location matching it
    num_unknown_block_location: usize,
    num_invalid_shreds: usize,
}

impl WorkerStats {
    fn accumulate(&mut self, stats: Self) {
        self.num_discards_post += stats.num_discards_post;
        self.num_duplicates += stats.num_duplicates;
        self.num_unknown_block_location += stats.num_unknown_block_location;
        self.num_invalid_shreds += stats.num_invalid_shreds;
    }

    fn add_batch(&mut self, counters: WorkerCounters) {
        self.accumulate(Self {
            num_discards_post: usize::from(counters.num_discards_post),
            num_duplicates: usize::from(counters.num_duplicates),
            num_unknown_block_location: usize::from(counters.num_unknown_block_location),
            num_invalid_shreds: usize::from(counters.num_invalid_shreds),
        });
    }
}

#[derive(Default)]
struct WorkerCounters {
    num_discards_post: u16,
    num_duplicates: u16,
    num_unknown_block_location: u16,
    num_invalid_shreds: u16,
}

#[derive(Clone)]
struct WorkerContext {
    sigverify_cache: Arc<RwLock<LruCache>>,
    sharable_banks: SharableBanks,
    leader_schedule_cache: Arc<LeaderScheduleCache>,
    deduper: Arc<Deduper<2, [u8]>>,
    repair_nonce_location_lookup: Arc<RepairNonceLocationLookup>,
}

fn verify_batch(
    batch: &mut PacketBatch,
    ctx: &WorkerContext,
    self_pubkey: &Pubkey,
    shreds: &mut Vec<VerifiedShred>,
) -> WorkerCounters {
    debug_assert!(batch.len() <= usize::from(u16::MAX));
    let mut counters = WorkerCounters::default();

    // Repair shreds include a randomly generated u32 nonce, so it does not
    // make sense to deduplicate the entire packet payload (i.e. they are not
    // duplicate of any other packet.data(..)).
    // If the nonce is excluded from the deduper then false positives might
    // prevent us from repairing a block until the deduper is reset after
    // DEDUPER_RESET_CYCLE. A workaround is to also repair "coding" shreds to
    // add some redundancy but that is not implemented at the moment.
    // Because the repair nonce is already verified in shred-fetch-stage we can
    // exclude repair shreds from the deduper, but we still need to pass the
    // repair shred to the deduper to filter out duplicates from the turbine
    // path once a shred is repaired.
    // For backward compatibility we need to allow trailing bytes in the packet
    // after the shred payload, but have to exclude them here from the deduper.
    // The retransmitter signature is hop-specific, so it is also excluded from
    // the deduper.
    for packet in batch.iter_mut() {
        if packet.meta().discard() {
            continue;
        }

        let duplicate = shred::wire::get_shred_without_retransmitter_signature(packet)
            .map(|shred| ctx.deduper.dedup(shred))
            .unwrap_or(true);

        if duplicate && !packet.meta().repair() {
            packet.meta_mut().set_discard(true);
            counters.num_duplicates += 1;
        }
    }

    let working_bank = ctx.sharable_banks.load().working_bank;

    let slot_leaders = get_slot_leaders(
        self_pubkey,
        batch,
        ctx.leader_schedule_cache.as_ref(),
        working_bank.as_ref(),
    )
    .filter_map(|(slot, pubkey)| pubkey.map(|pubkey| (slot, pubkey)))
    .chain(std::iter::once((Slot::MAX, Pubkey::default())))
    .collect::<SlotPubkeys>();

    for packet in batch.iter_mut() {
        if packet.meta().discard() {
            counters.num_discards_post += 1;
            continue;
        }

        let Some(merkle_root) =
            verify_shred_cpu(packet, &slot_leaders, ctx.sigverify_cache.as_ref())
        else {
            counters.num_discards_post += 1;
            continue;
        };

        if let Some(shred) = parse_verified_shred(
            packet,
            merkle_root,
            ctx.repair_nonce_location_lookup.as_ref(),
            &mut counters,
        ) {
            shreds.push(shred);
        }
    }

    counters
}

/// Builds a `VerifiedShred` from sigverified `packet`: resolves repair block location,
/// clears retransmitter signature.
fn parse_verified_shred(
    packet: &BytesPacket,
    merkle_root: Hash,
    repair_nonce_location_lookup: &RepairNonceLocationLookup,
    counters: &mut WorkerCounters,
) -> Option<VerifiedShred> {
    let (shred_bytes, repair_nonce) = shred::layout::get_shred_and_repair_nonce(packet)?;
    let (is_repaired, location) = match repair_nonce {
        None => (false, BlockLocation::Original),
        Some(nonce) => {
            let Some(location) = repair_nonce_location_lookup(nonce) else {
                counters.num_unknown_block_location += 1;
                return None;
            };
            (true, location)
        }
    };
    let mut payload = shred::Payload::from(packet.buffer().slice(..shred_bytes.len()));
    // Shreds which fail to parse here are neither inserted nor retransmitted.
    let shred = maybe_clear_retransmitter_signature(&mut payload)
        .and_then(|()| Shred::new_from_serialized_shred(payload));
    let Ok(shred) = shred else {
        counters.num_invalid_shreds += 1;
        return None;
    };
    Some(VerifiedShred {
        shred,
        is_repaired,
        location,
        merkle_root,
    })
}

struct BatchJob {
    batch: PacketBatch,
    self_pubkey: Pubkey,
}

struct BatchResult {
    shreds: Vec<VerifiedShred>,
    counters: WorkerCounters,
}

struct ShredSigverifyWorkers {
    pool: ResultWorkerPool<BatchJob, BatchResult>,
}

impl ShredSigverifyWorkers {
    fn new(
        num_workers: NonZeroUsize,
        sigverify_cache: Arc<RwLock<LruCache>>,
        deduper: Arc<Deduper<2, [u8]>>,
        bank_forks: Arc<RwLock<BankForks>>,
        leader_schedule_cache: Arc<LeaderScheduleCache>,
        repair_nonce_location_lookup: Arc<RepairNonceLocationLookup>,
    ) -> Self {
        // Keep a cheap lock-free handle to the current working bank.
        let sharable_banks = bank_forks.read().unwrap().sharable_banks();

        let worker_context = WorkerContext {
            sigverify_cache,
            sharable_banks,
            leader_schedule_cache,
            deduper,
            repair_nonce_location_lookup,
        };

        let config = WorkerPoolConfig {
            job_queue_capacity: SIGVERIFY_SHRED_BATCH_SIZE,
            ..WorkerPoolConfig::new("solSvrfyShred", num_workers)
        };
        let pool = ResultWorkerPool::spawn(config, SIGVERIFY_SHRED_BATCH_SIZE, |_worker_id| {
            let ctx = worker_context.clone();
            move |job: BatchJob| {
                let BatchJob {
                    mut batch,
                    self_pubkey,
                } = job;
                // Allocate assuming shreds will not be discarded.
                let mut shreds = Vec::with_capacity(batch.len());
                let counters = verify_batch(&mut batch, &ctx, &self_pubkey, &mut shreds);
                BatchResult { shreds, counters }
            }
        })
        .expect("failed to spawn shred sigverify workers");

        Self { pool }
    }

    fn process_batches(
        &self,
        packets: &mut Vec<PacketBatch>,
        self_pubkey: &Pubkey,
    ) -> (WorkerStats, Vec<VerifiedShred>) {
        if packets.is_empty() {
            return (WorkerStats::default(), Vec::new());
        }

        debug_assert!(
            packets.len() <= SIGVERIFY_SHRED_BATCH_SIZE.get(),
            "run_shred_sigverify collects one batch plus at most SIGVERIFY_SHRED_BATCH_SIZE - 1 \
             additional batches"
        );

        let num_batches = packets.len();
        let mut verified_shreds = Vec::with_capacity(packets.iter().map(|batch| batch.len()).sum());

        for batch in packets.drain(..) {
            self.pool.send(BatchJob {
                batch,
                self_pubkey: *self_pubkey,
            });
        }

        let mut worker_stats = WorkerStats::default();

        for _ in 0..num_batches {
            match self.pool.recv() {
                Ok(BatchResult { shreds, counters }) => {
                    worker_stats.add_batch(counters);
                    verified_shreds.extend(shreds);
                }
                Err(ResultRecvError::WorkerPanicked) => {
                    panic!("shred sigverify worker panicked");
                }
                Err(ResultRecvError::Disconnected) => {
                    panic!("all shred sigverify workers died");
                }
            }
        }

        (worker_stats, verified_shreds)
    }
}

pub fn spawn_shred_sigverify(
    cluster_info: Arc<ClusterInfo>,
    bank_forks: Arc<RwLock<BankForks>>,
    leader_schedule_cache: Arc<LeaderScheduleCache>,
    shred_fetch_receiver: Receiver<PacketBatch>,
    retransmit_sender: RetransmitSender,
    verified_sender: Sender<Vec<VerifiedShred>>,
    repair_nonce_location_lookup: Arc<RepairNonceLocationLookup>,
    num_sigverify_threads: NonZeroUsize,
) -> JoinHandle<()> {
    let mut stats = ShredSigVerifyStats::new(Instant::now());

    let sigverify_cache = Arc::new(RwLock::new(LruCache::new(SIGVERIFY_LRU_CACHE_CAPACITY)));

    let deduper = {
        let mut rng = rand::rng();
        Arc::new(Deduper::<2, [u8]>::new(&mut rng, DEDUPER_NUM_BITS))
    };

    let workers = ShredSigverifyWorkers::new(
        num_sigverify_threads,
        sigverify_cache,
        deduper.clone(),
        bank_forks.clone(),
        leader_schedule_cache.clone(),
        repair_nonce_location_lookup,
    );

    let run_shred_sigverify = move || {
        let mut rng = rand::rng();
        let mut shred_buffer = Vec::with_capacity(SIGVERIFY_SHRED_BATCH_SIZE.get());

        loop {
            if deduper.maybe_reset(&mut rng, DEDUPER_FALSE_POSITIVE_RATE, DEDUPER_RESET_CYCLE) {
                stats.num_deduper_saturations += 1;
            }

            // Read the identity on every iteration because it might be hot swapped.
            let self_pubkey = cluster_info.keypair().pubkey();

            match run_shred_sigverify(
                &workers,
                &self_pubkey,
                &shred_fetch_receiver,
                &retransmit_sender,
                &verified_sender,
                &mut stats,
                &mut shred_buffer,
            ) {
                Ok(()) => (),
                Err(ShredSigverifyError::RecvTimeout) => (),
                Err(ShredSigverifyError::RecvDisconnected) => break,
                Err(ShredSigverifyError::SendError) => break,
            }

            stats.maybe_submit();
        }
    };

    Builder::new()
        .name("solShredVerifr".to_string())
        .spawn(run_shred_sigverify)
        .expect("failed to spawn shred sigverify coordinator thread")
}

fn run_shred_sigverify(
    workers: &ShredSigverifyWorkers,
    self_pubkey: &Pubkey,
    shred_fetch_receiver: &Receiver<PacketBatch>,
    retransmit_sender: &RetransmitSender,
    verified_sender: &Sender<Vec<VerifiedShred>>,
    stats: &mut ShredSigVerifyStats,
    shred_buffer: &mut Vec<PacketBatch>,
) -> Result<(), ShredSigverifyError> {
    const RECV_TIMEOUT: Duration = Duration::from_secs(1);

    let packets = shred_fetch_receiver.recv_timeout(RECV_TIMEOUT)?;
    stats.num_packets += packets.len();
    shred_buffer.push(packets);

    for packets in shred_fetch_receiver
        .try_iter()
        .take(SIGVERIFY_SHRED_BATCH_SIZE.get() - 1)
    {
        stats.num_packets += packets.len();
        shred_buffer.push(packets);
    }

    let now = Instant::now();

    stats.num_iters += 1;
    stats.num_batches += shred_buffer.len();
    stats.num_discards_pre += count_discards(shred_buffer);

    let (worker_stats, verified_shreds) = workers.process_batches(shred_buffer, self_pubkey);
    stats.worker_stats.accumulate(worker_stats);

    stats.verify_micros += now.elapsed().as_micros() as u64;

    // Repaired shreds are not retransmitted.
    let retransmit_shreds: Vec<_> = verified_shreds
        .iter()
        .filter(|verified_shred| !verified_shred.is_repaired)
        .map(|verified_shred| verified_shred.shred.payload().clone())
        .collect();

    stats.num_retransmit_shreds += retransmit_shreds.len();

    for shreds in &retransmit_shreds
        .into_iter()
        .chunks(RETRANSMIT_SHRED_BATCH_SIZE)
    {
        if let Err(send_err) = retransmit_sender.try_send(shreds.collect()) {
            match send_err {
                TrySendError::Full(shreds) => {
                    stats.num_retransmit_stage_overflow_shreds += shreds.len();
                }
                TrySendError::Disconnected(_) => {
                    return Err(ShredSigverifyError::SendError);
                }
            }
        }
        stats.max_retransmit_queue_len = stats
            .max_retransmit_queue_len
            .max(retransmit_sender.queue_len());
    }

    verified_sender.send(verified_shreds)?;
    stats.max_verified_queue_len = stats.max_verified_queue_len.max(verified_sender.len());

    stats.elapsed_micros += now.elapsed().as_micros() as u64;

    Ok(())
}

/// Zeroes the retransmitter signature of the `shred` if it is of resigned variant.
///
/// `verify_retransmitter_signature` feature will never be activated, so we do not need to make
/// them. The signature is outside of the Merkle tree and the leader signed data, so its
/// contents do not affect shred validity. Writing zeros is ensuring all offsets are valid.
///
/// Overwriting the signature with zeros ensures we do not forward untrusted bytes.
fn maybe_clear_retransmitter_signature(shred: &mut shred::Payload) -> Result<(), shred::Error> {
    if is_retransmitter_signed_variant(shred.as_ref())? {
        let mut payload = shred.as_mut();
        set_retransmitter_signature(payload.as_mut(), &Signature::default())?;
    }
    Ok(())
}

// Returns pubkey of leaders for shred slots referenced in the packets.
// Marks packets as discard if:
//   - fails to deserialize the shred slot.
//   - slot leader is unknown.
//   - slot leader is the node itself (circular transmission).
fn get_slot_leaders<'a>(
    self_pubkey: &'a Pubkey,
    batch: &'a mut PacketBatch,
    leader_schedule_cache: &'a LeaderScheduleCache,
    bank: &'a Bank,
) -> impl Iterator<Item = (Slot, Option<Pubkey>)> + 'a {
    batch
        .iter_mut()
        .filter(|packet| !packet.meta().discard())
        .filter_map(move |packet| {
            let shred = shred::layout::get_shred(packet);
            let slot = shred.and_then(shred::layout::get_slot)?;
            let leader = leader_schedule_cache
                .slot_leader_at(slot, Some(bank))
                .map(|leader| leader.id)
                .filter(|leader| leader != self_pubkey);

            if leader.is_none() {
                packet.meta_mut().set_discard(true);
            }

            Some((slot, leader))
        })
}

fn count_discards(packets: &[PacketBatch]) -> usize {
    packets
        .iter()
        .flat_map(|batch| batch.iter())
        .filter(|packet| packet.meta().discard())
        .count()
}

impl From<RecvTimeoutError> for ShredSigverifyError {
    fn from(err: RecvTimeoutError) -> Self {
        match err {
            RecvTimeoutError::Timeout => Self::RecvTimeout,
            RecvTimeoutError::Disconnected => Self::RecvDisconnected,
        }
    }
}

impl<T> From<SendError<T>> for ShredSigverifyError {
    fn from(_: SendError<T>) -> Self {
        Self::SendError
    }
}

struct ShredSigVerifyStats {
    since: Instant,
    num_iters: usize,
    num_batches: usize,
    num_packets: usize,
    num_deduper_saturations: usize,
    num_discards_pre: usize,
    worker_stats: WorkerStats,
    num_retransmit_stage_overflow_shreds: usize,
    num_retransmit_shreds: usize,
    /// Maximum observed number of queued retransmit batches since the previous report.
    max_retransmit_queue_len: usize,
    /// Maximum observed number of queued verified shred batches since the previous report.
    max_verified_queue_len: usize,
    elapsed_micros: u64,
    verify_micros: u64,
}

impl ShredSigVerifyStats {
    const METRICS_SUBMIT_CADENCE: Duration = Duration::from_secs(2);

    fn new(now: Instant) -> Self {
        Self {
            since: now,
            num_iters: 0,
            num_batches: 0,
            num_packets: 0,
            num_deduper_saturations: 0,
            num_discards_pre: 0,
            worker_stats: WorkerStats::default(),
            num_retransmit_stage_overflow_shreds: 0,
            num_retransmit_shreds: 0,
            max_retransmit_queue_len: 0,
            max_verified_queue_len: 0,
            elapsed_micros: 0,
            verify_micros: 0,
        }
    }

    fn maybe_submit(&mut self) {
        if self.since.elapsed() <= Self::METRICS_SUBMIT_CADENCE {
            return;
        }

        datapoint_info!(
            "shred_sigverify",
            ("num_iters", self.num_iters, i64),
            ("num_batches", self.num_batches, i64),
            ("num_packets", self.num_packets, i64),
            ("num_discards_pre", self.num_discards_pre, i64),
            ("num_deduper_saturations", self.num_deduper_saturations, i64),
            (
                "num_discards_post",
                self.worker_stats.num_discards_post,
                i64
            ),
            ("num_duplicates", self.worker_stats.num_duplicates, i64),
            (
                "num_retransmit_stage_overflow_shreds",
                self.num_retransmit_stage_overflow_shreds,
                i64
            ),
            ("num_retransmit_shreds", self.num_retransmit_shreds, i64),
            ("retransmit_queue_len", self.max_retransmit_queue_len, i64),
            ("verified_queue_len", self.max_verified_queue_len, i64),
            (
                "num_unknown_block_location",
                self.worker_stats.num_unknown_block_location,
                i64
            ),
            (
                "num_invalid_shreds",
                self.worker_stats.num_invalid_shreds,
                i64
            ),
            ("elapsed_micros", self.elapsed_micros, i64),
            ("verify_micros", self.verify_micros, i64),
        );

        *self = Self::new(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        agave_worker_pool::WorkerPool,
        crossbeam_channel::{bounded, unbounded},
        rand::Rng,
        solana_entry::entry::{Entry, create_ticks},
        solana_keypair::Keypair,
        solana_ledger::{
            genesis_utils::create_genesis_config_with_leader,
            shred::{
                ProcessShredsStats, Shredder, filter::ShredBatch,
                layout::get_retransmitter_signature,
            },
        },
        solana_perf::packet::{BytesPacketBatch, PacketFlags},
        solana_runtime::bank::Bank,
        solana_signer::Signer,
        test_case::test_case,
    };

    // Keep the cache small for unit tests.
    const TEST_SIGVERIFY_LRU_CACHE_CAPACITY: usize = 128;

    fn new_sigverify_workers(
        bank_forks: Arc<RwLock<BankForks>>,
        leader_schedule_cache: Arc<LeaderScheduleCache>,
        num_workers: usize,
    ) -> ShredSigverifyWorkers {
        let sigverify_cache = Arc::new(RwLock::new(LruCache::new(
            TEST_SIGVERIFY_LRU_CACHE_CAPACITY,
        )));

        new_sigverify_workers_with_cache(
            bank_forks,
            leader_schedule_cache,
            sigverify_cache,
            Arc::new(|_| Some(BlockLocation::Original)),
            num_workers,
        )
    }

    // Allows tests to inject a poisoned cache or a custom repair nonce lookup.
    fn new_sigverify_workers_with_cache(
        bank_forks: Arc<RwLock<BankForks>>,
        leader_schedule_cache: Arc<LeaderScheduleCache>,
        sigverify_cache: Arc<RwLock<LruCache>>,
        repair_nonce_location_lookup: Arc<RepairNonceLocationLookup>,
        num_workers: usize,
    ) -> ShredSigverifyWorkers {
        let deduper = {
            let mut rng = rand::rng();
            Arc::new(Deduper::<2, [u8]>::new(&mut rng, DEDUPER_NUM_BITS))
        };

        ShredSigverifyWorkers::new(
            NonZeroUsize::new(num_workers).unwrap(),
            sigverify_cache,
            deduper,
            bank_forks,
            leader_schedule_cache,
            repair_nonce_location_lookup,
        )
    }

    #[test]
    fn test_dedup_ignores_retransmitter_signature() {
        let mut rng = rand::rng();
        let leader_keypair = Keypair::new();
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();
        let entries = create_ticks(1, 1, Hash::new_unique());
        let (shreds_data, _) = shredder.entries_to_resigned_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            true, // is_last_in_slot
            Hash::new_unique(),
            0,
            0,
        );
        let shred = shreds_data.into_iter().next().unwrap();
        let mut other_shred = shred.clone().into_payload();
        let mut shred = shred.into_payload();

        shred::wire::set_retransmitter_signature(shred.as_mut().as_mut(), &Signature::new_unique())
            .unwrap();
        shred::wire::set_retransmitter_signature(
            other_shred.as_mut().as_mut(),
            &Signature::new_unique(),
        )
        .unwrap();

        let shred_packet = shred.to_bytes_packet(None);
        let other_packet = other_shred.to_bytes_packet(None);
        assert_ne!(shred_packet.data(..), other_packet.data(..));

        let deduper = Deduper::<2, [u8]>::new(&mut rng, /*num_bits:*/ 1024);
        let shred_bytes =
            shred::wire::get_shred_without_retransmitter_signature(&shred_packet).unwrap();
        let other_bytes =
            shred::wire::get_shred_without_retransmitter_signature(&other_packet).unwrap();
        assert_eq!(shred_bytes, other_bytes);
        assert!(!deduper.dedup(shred_bytes));
        assert!(deduper.dedup(other_bytes));
    }

    #[test]
    #[should_panic(expected = "shred sigverify worker panicked")]
    fn test_sigverify_worker_panic_is_propagated() {
        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let sigverify_cache = Arc::new(RwLock::new(LruCache::new(
            TEST_SIGVERIFY_LRU_CACHE_CAPACITY,
        )));
        let sigverify_cache_to_poison = sigverify_cache.clone();

        let poison_result = std::thread::spawn(move || {
            let _guard = sigverify_cache_to_poison.write().unwrap();
            panic!("poison shred sigverify cache");
        })
        .join();

        assert!(poison_result.is_err());

        let workers = new_sigverify_workers_with_cache(
            bank_forks,
            leader_schedule_cache,
            sigverify_cache,
            Arc::new(|_| Some(BlockLocation::Original)),
            1,
        );

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let shred = &shreds[0];
        let batch = BytesPacketBatch::from(vec![shred.payload().to_bytes_packet(None)]);
        let mut batches = vec![PacketBatch::from(batch)];

        workers.process_batches(&mut batches, &node_pubkey);
    }

    #[test]
    fn test_sigverify_shreds_verify_batches() {
        let leader_keypair = Arc::new(Keypair::new());
        let wrong_keypair = Keypair::new();
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, 3);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let (valid_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let (invalid_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &wrong_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let batch = BytesPacketBatch::from(vec![
            valid_shreds[0].payload().to_bytes_packet(None),
            invalid_shreds[0].payload().to_bytes_packet(None),
        ]);
        let mut batches = vec![PacketBatch::from(batch)];

        let (worker_stats, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        assert_eq!(worker_stats.num_discards_post, 1);
        assert_eq!(verified_shreds.len(), 1);
        assert_eq!(
            verified_shreds[0].shred.signature(),
            valid_shreds[0].signature()
        );
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_maybe_clear_retransmitter_signature(is_last_in_slot: bool) {
        let mut rng = rand::rng();

        let leader_keypair = Keypair::new();
        let chained_merkle_root = Hash::new_from_array(rng.random());

        let shredder = Shredder::new(0, 0, 0, 0).unwrap();
        let entries = vec![Entry::new(&Hash::default(), 0, vec![])];
        let (data_shreds, coding_shreds) = shredder.entries_to_resigned_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            is_last_in_slot,
            chained_merkle_root,
            0,
            0,
        );
        let shreds: Vec<_> = data_shreds.into_iter().chain(coding_shreds).collect();

        let upstream_signature = Signature::from([1u8; 64]);
        for shred in shreds {
            let mut payload = shred.into_payload();

            if is_last_in_slot {
                set_retransmitter_signature(payload.as_mut().as_mut(), &upstream_signature)
                    .expect("last FEC set in slot should be of resigned variant");
            }

            let original = payload.clone();
            maybe_clear_retransmitter_signature(&mut payload)
                .expect("valid shred should not be rejected");

            if is_last_in_slot {
                assert_eq!(
                    get_retransmitter_signature(payload.as_ref())
                        .expect("resigned variant should have retransmitter signature"),
                    Signature::default(),
                    "retransmitter signature should be zeroed"
                );
            } else {
                assert_eq!(payload, original, "shred should not be modified");
            }
        }
    }

    #[test]
    fn test_parse_verified_shred_bytes_packet_is_zero_copy() {
        let leader_keypair = Keypair::new();

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let bytes_packet = shreds[0].payload().to_bytes_packet(None);
        let buffer_ptr = bytes_packet.buffer().as_ptr();

        let merkle_root = shreds[0].merkle_root().unwrap();
        let repair_nonce_location_lookup = |_| None;
        let mut counters = WorkerCounters::default();

        let VerifiedShred {
            shred, location, ..
        } = parse_verified_shred(
            &bytes_packet,
            merkle_root,
            &repair_nonce_location_lookup,
            &mut counters,
        )
        .unwrap();

        assert_eq!(location, BlockLocation::Original);
        assert_eq!(shred.payload().bytes.as_ptr(), buffer_ptr);
        assert_eq!(
            shred.payload().bytes.as_ref(),
            shreds[0].payload().bytes.as_ref()
        );
    }

    #[test]
    fn test_sigverify_workers_fanout_aggregates_stats() {
        const NUM_WORKERS: usize = 3;
        const NUM_BATCHES: usize = NUM_WORKERS;

        let leader_keypair = Arc::new(Keypair::new());
        let wrong_keypair = Keypair::new();
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, NUM_WORKERS);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let mut batches = Vec::with_capacity(NUM_BATCHES);

        for index in 0..NUM_BATCHES {
            let signing_keypair = if index % 2 == 0 {
                leader_keypair.as_ref()
            } else {
                &wrong_keypair
            };

            // Use a different chained Merkle root for every batch so that
            // otherwise-valid shreds are not treated as duplicates.
            let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
                signing_keypair,
                &entries,
                false,
                Hash::new_unique(),
                0,
                0,
                &mut ProcessShredsStats::default(),
            );

            let shred = &shreds[0];
            let batch = BytesPacketBatch::from(vec![shred.payload().to_bytes_packet(None)]);
            batches.push(PacketBatch::from(batch));
        }

        let (worker_stats, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        let num_discards = NUM_BATCHES / 2;
        assert_eq!(verified_shreds.len(), NUM_BATCHES - num_discards);
        assert_eq!(worker_stats.num_discards_post, num_discards);
        assert_eq!(worker_stats.num_duplicates, 0);
    }

    #[test]
    fn test_sigverify_workers_dedup_across_batches() {
        const NUM_WORKERS: usize = 4;
        const NUM_BATCHES: usize = NUM_WORKERS;

        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, NUM_WORKERS);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let shred = &shreds[0];
        let mut batches = Vec::with_capacity(NUM_BATCHES);

        for _ in 0..NUM_BATCHES {
            let batch = BytesPacketBatch::from(vec![shred.payload().to_bytes_packet(None)]);
            batches.push(PacketBatch::from(batch));
        }

        let (worker_stats, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        let num_survivors = verified_shreds.len();
        let num_discards = NUM_BATCHES - num_survivors;

        // Deduper<2> sets two atomic bits for each payload. Concurrent workers can
        // race while setting those bits, so at most two copies may be accepted.
        assert!((1..=2).contains(&num_survivors));

        assert_eq!(worker_stats.num_duplicates, num_discards);
        assert_eq!(worker_stats.num_discards_post, num_discards);
    }

    #[test]
    fn test_sigverify_workers_repair_shreds_are_deduped_but_not_discarded() {
        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, 3);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let (shreds_a, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let (shreds_b, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );

        let shred_a = &shreds_a[0];
        let shred_b = &shreds_b[0];

        let turbine_a = shred_a.payload().to_bytes_packet(None);

        let mut repair_a = shred_a.payload().to_bytes_packet(Some(1));
        repair_a.meta_mut().flags |= PacketFlags::REPAIR;

        let mut repair_b = shred_b.payload().to_bytes_packet(Some(2));
        repair_b.meta_mut().flags |= PacketFlags::REPAIR;

        let turbine_b = shred_b.payload().to_bytes_packet(None);

        let batch = BytesPacketBatch::from(vec![turbine_a, repair_a, repair_b, turbine_b]);
        let mut batches = vec![PacketBatch::from(batch)];

        let (worker_stats, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        let survivors: Vec<_> = verified_shreds
            .iter()
            .map(|verified_shred| {
                (
                    *verified_shred.shred.signature(),
                    verified_shred.is_repaired,
                )
            })
            .collect();
        assert_eq!(
            survivors,
            [
                (*shred_a.signature(), false),
                (*shred_a.signature(), true),
                (*shred_b.signature(), true),
            ],
            "turbine_b must be deduped against repair_b, all others must survive"
        );

        assert_eq!(worker_stats.num_duplicates, 1);
        assert_eq!(worker_stats.num_discards_post, 1);
    }

    #[test]
    fn test_sigverify_workers_merkle_root_matches_shred() {
        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, 2);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let is_last_in_slot = true;
        let next_shred_index = 0;
        let next_code_index = 0;
        let (data_shreds, coding_shreds) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            is_last_in_slot,
            Hash::new_unique(),
            next_shred_index,
            next_code_index,
            &mut ProcessShredsStats::default(),
        );
        let (resigned_data_shreds, resigned_coding_shreds) = shredder
            .entries_to_resigned_merkle_shreds_for_tests(
                &leader_keypair,
                &entries,
                is_last_in_slot,
                Hash::new_unique(),
                next_shred_index,
                next_code_index,
            );

        let shreds: Vec<_> = [
            data_shreds,
            coding_shreds,
            resigned_data_shreds,
            resigned_coding_shreds,
        ]
        .into_iter()
        .flatten()
        .collect();
        assert!(shreds.iter().any(|shred| shred.is_code()));
        assert!(shreds.iter().any(|shred| shred.is_data()));
        assert!(
            shreds
                .iter()
                .any(|shred| get_retransmitter_signature(shred.payload().as_ref()).is_ok()),
            "test must cover resigned shreds"
        );

        let batch: BytesPacketBatch = shreds
            .iter()
            .map(|shred| shred.payload().to_bytes_packet(None))
            .collect::<Vec<_>>()
            .into();
        let mut batches = vec![PacketBatch::from(batch)];

        let (_, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        assert_eq!(verified_shreds.len(), shreds.len());
        for verified_shred in &verified_shreds {
            assert_eq!(
                verified_shred.merkle_root,
                verified_shred.shred.merkle_root().unwrap(),
                "merkle root from sigverify must match the root computed from the parsed shred"
            );
        }
    }

    #[test]
    fn test_sigverify_workers_repair_unknown_block_location() {
        const KNOWN_NONCE: Nonce = 1;
        const UNKNOWN_NONCE: Nonce = 2;

        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers_with_cache(
            bank_forks,
            leader_schedule_cache,
            Arc::new(RwLock::new(LruCache::new(
                TEST_SIGVERIFY_LRU_CACHE_CAPACITY,
            ))),
            Arc::new(|nonce| (nonce == KNOWN_NONCE).then_some(BlockLocation::Original)),
            1,
        );

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let is_last_in_slot = false;
        let next_shred_index = 0;
        let next_code_index = 0;
        let (data_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            is_last_in_slot,
            Hash::new_unique(),
            next_shred_index,
            next_code_index,
            &mut ProcessShredsStats::default(),
        );
        let shred = &data_shreds[0];

        let mut known = shred.payload().to_bytes_packet(Some(KNOWN_NONCE));
        known.meta_mut().flags |= PacketFlags::REPAIR;
        let mut unknown = shred.payload().to_bytes_packet(Some(UNKNOWN_NONCE));
        unknown.meta_mut().flags |= PacketFlags::REPAIR;

        let batch = BytesPacketBatch::from(vec![known, unknown]);
        let mut batches = vec![PacketBatch::from(batch)];

        let (worker_stats, verified_shreds) = workers.process_batches(&mut batches, &node_pubkey);

        assert_eq!(worker_stats.num_unknown_block_location, 1);
        assert_eq!(worker_stats.num_discards_post, 0);
        assert_eq!(verified_shreds.len(), 1);
        assert!(verified_shreds[0].is_repaired);
        assert_eq!(verified_shreds[0].location, BlockLocation::Original);
        assert_eq!(verified_shreds[0].shred.signature(), shred.signature());
    }

    #[test]
    fn test_run_shred_sigverify_does_not_retransmit_repaired_shreds() {
        let leader_keypair = Arc::new(Keypair::new());
        let node_pubkey = Pubkey::new_unique();
        let leader_pubkey = leader_keypair.pubkey();

        let bank = Bank::new_for_tests(
            &create_genesis_config_with_leader(100, &leader_pubkey, 10).genesis_config,
        );
        let leader_schedule_cache = Arc::new(LeaderScheduleCache::new_from_bank(&bank));
        let bank_forks = BankForks::new_rw_arc(bank);

        let workers = new_sigverify_workers(bank_forks, leader_schedule_cache, 1);

        let entries = create_ticks(1, 1, Hash::new_unique());
        let shredder = Shredder::new(1, 0, 1, 0).unwrap();

        let is_last_in_slot = false;
        let next_shred_index = 0;
        let next_code_index = 0;
        let (data_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &leader_keypair,
            &entries,
            is_last_in_slot,
            Hash::new_unique(),
            next_shred_index,
            next_code_index,
            &mut ProcessShredsStats::default(),
        );
        let turbine_shred = &data_shreds[0];
        let repaired_shred = &data_shreds[1];

        let turbine_packet = turbine_shred.payload().to_bytes_packet(None);
        let mut repair_packet = repaired_shred.payload().to_bytes_packet(Some(1));
        repair_packet.meta_mut().flags |= PacketFlags::REPAIR;

        let (fetch_tx, fetch_rx) = unbounded();
        fetch_tx
            .send(PacketBatch::from(BytesPacketBatch::from(vec![
                turbine_packet,
                repair_packet,
            ])))
            .unwrap();

        let (retransmit_tx, retransmit_rx) = unbounded::<ShredBatch>();
        let retransmit_sender = Arc::new(
            WorkerPool::spawn(
                WorkerPoolConfig::new("solTestRetrans", NonZeroUsize::MIN),
                move |_| {
                    let retransmit_tx = retransmit_tx.clone();
                    move |batch| retransmit_tx.send(batch).unwrap()
                },
            )
            .unwrap(),
        );
        let (verified_tx, verified_rx) = bounded(1);
        let mut stats = ShredSigVerifyStats::new(Instant::now());

        let result = run_shred_sigverify(
            &workers,
            &node_pubkey,
            &fetch_rx,
            &retransmit_sender,
            &verified_tx,
            &mut stats,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "sigverify iteration must succeed");
        assert_eq!(stats.max_verified_queue_len, 1);

        let verified_shreds = verified_rx.try_recv().unwrap();
        let verified: Vec<_> = verified_shreds
            .iter()
            .map(|verified_shred| {
                (
                    *verified_shred.shred.signature(),
                    verified_shred.is_repaired,
                )
            })
            .collect();
        assert_eq!(
            verified,
            [
                (*turbine_shred.signature(), false),
                (*repaired_shred.signature(), true),
            ]
        );

        // Dropping the last owner drains queued jobs and joins the retransmit worker.
        drop(retransmit_sender);
        let retransmitted: Vec<_> = retransmit_rx.iter().flatten().collect();
        assert_eq!(stats.num_retransmit_shreds, 1);
        assert_eq!(retransmitted.len(), 1);
        assert_eq!(
            retransmitted[0].as_ref(),
            turbine_shred.payload().as_ref(),
            "only the turbine shred must be retransmitted"
        );
    }
}
