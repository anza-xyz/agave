//! The `sigverify_stage` implements the signature verification stage of the TPU. It
//! receives packet batches, marks rejected packets as discarded, and forwards
//! only batches containing at least one valid packet. It assumes each packet
//! contains one transaction. All processing is done on the CPU by default.

use {
    crate::{
        banking_channels::BankingPacketSender,
        sigverify::{SigVerifyWorkerPool, SigVerifyWorkerState, SigVerifyWorkerStats},
    },
    agave_banking_stage_ingress_types::{BankingPacketBatch, SchedulerPriorityFloor},
    agave_wake_channel::Receiver,
    core::time::Duration,
    crossbeam_channel::Sender,
    solana_perf::{deduper::Deduper, packet::PacketBatch},
    solana_runtime::bank_forks::SharableBanks,
    std::{
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread::{self, Builder, JoinHandle},
        time::Instant,
    },
};

const DEDUPER_NUM_BITS: u64 = 63_999_979;
const MAX_DEDUPER_AGE: Duration = Duration::from_secs(2);
const DEDUPER_FALSE_POSITIVE_RATE: f64 = 0.001;

pub struct SigVerifyStage {
    exit: Arc<AtomicBool>,
    servicer_thread_hdl: Option<JoinHandle<()>>,
    // Joins the workers on drop.
    _worker_pool: SigVerifyWorkerPool,
}

#[derive(Default)]
struct SigVerifierStats {
    num_deduper_saturations: usize,
    total_batches: Arc<AtomicUsize>,
    total_packets: Arc<AtomicUsize>,
    total_dedup: Arc<AtomicUsize>,
    total_valid_packets: Arc<AtomicUsize>,
    total_dedup_time_us: Arc<AtomicUsize>,
    total_verify_time_us: Arc<AtomicUsize>,
    /// Max occupancy of the banking_stage output channel since last report.
    max_pre_send_len: Arc<AtomicUsize>,
    /// Count of sends in which the EvictingSender had to drop a batch.
    eviction_drops: Arc<AtomicUsize>,
    total_dropped_below_priority_floor: Arc<AtomicUsize>,
    total_priority_floor_time_us: Arc<AtomicUsize>,
}

struct ServicerState {
    deduper: Arc<Deduper<2, [u8]>>,
    metrics_name: &'static str,
    stats: SigVerifierStats,
}

impl SigVerifierStats {
    const REPORT_INTERVAL: Duration = Duration::from_secs(2);

    fn maybe_report_and_reset(&mut self, name: &'static str) {
        // No need to report a datapoint if no batches/packets received
        if self.total_batches.load(Ordering::Relaxed) == 0 {
            return;
        }

        datapoint_info!(
            name,
            (
                "num_deduper_saturations",
                core::mem::take(&mut self.num_deduper_saturations),
                i64
            ),
            (
                "total_batches",
                self.total_batches.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_packets",
                self.total_packets.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_dedup",
                self.total_dedup.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_dedup_time_us",
                self.total_dedup_time_us.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_dropped_below_priority_floor",
                self.total_dropped_below_priority_floor
                    .swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_priority_floor_time_us",
                self.total_priority_floor_time_us.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_valid_packets",
                self.total_valid_packets.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "total_verify_time_us",
                self.total_verify_time_us.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "max_pre_send_len",
                self.max_pre_send_len.swap(0, Ordering::Relaxed) as i64,
                i64
            ),
            (
                "eviction_drops",
                self.eviction_drops.swap(0, Ordering::Relaxed) as i64,
                i64
            ),
        );
    }
}

impl SigVerifyStage {
    /// Joining or dropping the stage blocks until all senders of `packet_receiver` are dropped.
    pub fn new(
        packet_receiver: Receiver<PacketBatch>,
        transaction_sender: BankingPacketSender,
        forward_stage_sender: Sender<BankingPacketBatch>,
        num_workers: NonZeroUsize,
        should_forward: bool,
        sharable_banks: SharableBanks,
        scheduler_priority_floor: Option<Arc<SchedulerPriorityFloor>>,
    ) -> Self {
        let transaction_stats = SigVerifierStats::default();
        let exit = Arc::new(AtomicBool::new(false));
        let mut rng = rand::rng();
        let transaction_deduper = Arc::new(Deduper::<2, [u8]>::new(&mut rng, DEDUPER_NUM_BITS));
        let worker_pool = SigVerifyWorkerPool::new(
            num_workers,
            packet_receiver,
            forward_stage_sender,
            should_forward,
            sharable_banks,
            SigVerifyWorkerState::new(
                transaction_sender,
                transaction_deduper.clone(),
                SigVerifyWorkerStats {
                    total_batches: transaction_stats.total_batches.clone(),
                    total_packets: transaction_stats.total_packets.clone(),
                    total_dedup: transaction_stats.total_dedup.clone(),
                    total_dedup_time_us: transaction_stats.total_dedup_time_us.clone(),
                    total_valid_packets: transaction_stats.total_valid_packets.clone(),
                    total_verify_time_us: transaction_stats.total_verify_time_us.clone(),
                    max_pre_send_len: transaction_stats.max_pre_send_len.clone(),
                    eviction_drops: transaction_stats.eviction_drops.clone(),
                    total_dropped_below_priority_floor: transaction_stats
                        .total_dropped_below_priority_floor
                        .clone(),
                    total_priority_floor_time_us: transaction_stats
                        .total_priority_floor_time_us
                        .clone(),
                },
                scheduler_priority_floor,
            ),
        );
        let servicer_thread_hdl = Self::servicer(
            exit.clone(),
            ServicerState {
                deduper: transaction_deduper,
                metrics_name: "tpu-verifier",
                stats: transaction_stats,
            },
        );
        Self {
            exit,
            servicer_thread_hdl: Some(servicer_thread_hdl),
            _worker_pool: worker_pool,
        }
    }

    pub fn join(mut self) -> thread::Result<()> {
        self.join_servicer_thread()
    }

    fn join_servicer_thread(&mut self) -> thread::Result<()> {
        self.exit.store(true, Ordering::Relaxed);
        self.servicer_thread_hdl
            .take()
            .map(JoinHandle::join)
            .unwrap_or(Ok(()))
    }

    /// Drives deduper reset and metrics reporting for the sigverify packet stream.
    fn servicer(exit: Arc<AtomicBool>, mut state: ServicerState) -> JoinHandle<()> {
        let mut last_print = Instant::now();
        Builder::new()
            .name("solSigVerSvc".to_string())
            .spawn(move || {
                let mut rng = rand::rng();
                while !exit.load(Ordering::Relaxed) {
                    if state.deduper.maybe_reset(
                        &mut rng,
                        DEDUPER_FALSE_POSITIVE_RATE,
                        MAX_DEDUPER_AGE,
                    ) {
                        state.stats.num_deduper_saturations += 1;
                    }
                    if last_print.elapsed() > SigVerifierStats::REPORT_INTERVAL {
                        state.stats.maybe_report_and_reset(state.metrics_name);
                        last_print = Instant::now();
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            })
            .unwrap()
    }
}

impl Drop for SigVerifyStage {
    fn drop(&mut self) {
        if let Err(err) = self.join_servicer_thread() {
            error!("sigverify servicer encountered unexpected error: {err:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::banking_channels,
        crossbeam_channel::bounded,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_message::{VersionedMessage, v0, v1},
        solana_perf::{
            packet::{BytesPacket, BytesPacketBatch, to_packet_batches},
            test_tx::test_tx,
        },
        solana_pubkey::Pubkey,
        solana_runtime::{bank::Bank, genesis_utils::create_genesis_config},
        solana_signer::Signer,
        solana_system_interface::instruction as system_instruction,
        solana_transaction::versioned::VersionedTransaction,
        test_case::test_case,
    };

    fn test_tx_v0() -> VersionedTransaction {
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let instruction = system_instruction::transfer(&payer.pubkey(), &recipient, 1);
        let message =
            v0::Message::try_compile(&payer.pubkey(), &[instruction], &[], Hash::new_unique())
                .unwrap();

        VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap()
    }

    fn test_tx_v1() -> VersionedTransaction {
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let instruction = system_instruction::transfer(&payer.pubkey(), &recipient, 1);
        let message = v1::Message::try_compile_with_config(
            &payer.pubkey(),
            &[instruction],
            Hash::new_unique(),
            v1::TransactionConfig::empty(),
        )
        .unwrap();

        VersionedTransaction::try_new(VersionedMessage::V1(message), &[&payer]).unwrap()
    }

    fn gen_batches(
        use_same_tx: bool,
        packets_per_batch: usize,
        total_packets: usize,
    ) -> Vec<PacketBatch> {
        if use_same_tx {
            let tx = test_tx();
            to_packet_batches(&vec![tx; total_packets], packets_per_batch)
        } else {
            let txs: Vec<_> = (0..total_packets).map(|_| test_tx()).collect();
            to_packet_batches(&txs, packets_per_batch)
        }
    }

    #[test]
    fn test_sigverify_stage_with_same_tx() {
        test_sigverify_stage(true)
    }

    #[test]
    fn test_sigverify_stage_without_same_tx() {
        test_sigverify_stage(false)
    }

    fn test_sigverify_stage(use_same_tx: bool) {
        agave_logger::setup();
        trace!("start");
        let (_bank, bank_forks) =
            Bank::new_with_bank_forks_for_tests(&create_genesis_config(1).genesis_config);
        let sharable_banks = bank_forks.read().unwrap().sharable_banks();
        let (packet_s, packet_r) = agave_wake_channel::bounded(1024);
        let (verified_s, verified_r) = banking_channels::channel_for_test();
        let (forward_stage_s, _forward_stage_r) = bounded(1024);
        let stage = SigVerifyStage::new(
            packet_r,
            verified_s,
            forward_stage_s,
            NonZeroUsize::new(4).unwrap(),
            false,
            sharable_banks,
            None,
        );

        let now = Instant::now();
        let packets_per_batch = 128;
        let total_packets = 1920;

        let batches = gen_batches(use_same_tx, packets_per_batch, total_packets);
        trace!(
            "starting... generation took: {} ms batches: {}",
            now.elapsed().as_millis(),
            batches.len()
        );

        let mut sent_len = 0;
        for batch in batches.into_iter() {
            sent_len += batch.len();
            assert_eq!(batch.len(), packets_per_batch);
            packet_s.send(batch).unwrap();
        }
        let mut valid_received = 0;
        trace!("sent: {sent_len}");
        drop(packet_s);
        loop {
            if let Ok(verifieds) = verified_r.recv_timeout(Duration::from_secs(30)) {
                valid_received += verifieds.iter().filter(|p| !p.meta().discard()).count();
            } else {
                break;
            }

            if valid_received >= if use_same_tx { 1 } else { total_packets } {
                break;
            }
        }
        trace!("received: {valid_received}");

        if use_same_tx {
            assert_eq!(valid_received, 1);
        } else {
            assert_eq!(valid_received, total_packets);
        }
        stage.join().unwrap();
    }

    #[test_case(test_tx().into(), true; "tx_legacy")]
    #[test_case(test_tx_v0(), false; "tx_v0_enabled")]
    #[test_case(test_tx_v0(), true; "tx_v0_disabled")]
    #[test_case(test_tx_v1(), true; "tx_v1")]
    fn test_sigverify_stage_tx_version(tx: VersionedTransaction, remove_transaction_v0: bool) {
        let genesis_config = create_genesis_config(1).genesis_config;
        let mut bank = Bank::new_for_tests(&genesis_config);
        if !remove_transaction_v0 {
            bank.deactivate_feature(&agave_feature_set::remove_transaction_v0::id());
        }
        let (_bank, bank_forks) = bank.wrap_with_bank_forks_for_tests();
        let sharable_banks = bank_forks.read().unwrap().sharable_banks();
        let (packet_s, packet_r) = agave_wake_channel::bounded(1024);
        let (verified_s, verified_r) = banking_channels::channel_for_test();
        let (forward_stage_s, _forward_stage_r) = bounded(1024);
        let stage = SigVerifyStage::new(
            packet_r,
            verified_s,
            forward_stage_s,
            NonZeroUsize::new(1).unwrap(),
            false,
            sharable_banks,
            None,
        );

        let tx_bytes = wincode::serialize(&tx).unwrap();
        let mut bytes_batch = BytesPacketBatch::with_capacity(1);
        bytes_batch.push(BytesPacket::from_bytes(None, tx_bytes.clone()));
        packet_s.send(PacketBatch::from(bytes_batch)).unwrap();
        let sentinel_batch = to_packet_batches(&[test_tx()], 1).pop().unwrap();
        let sentinel_bytes = sentinel_batch.first().unwrap().data(..).unwrap().to_vec();
        packet_s.send(sentinel_batch).unwrap();

        if !remove_transaction_v0 || !matches!(tx.message, VersionedMessage::V0(_)) {
            let verified_batch = verified_r.recv_timeout(Duration::from_secs(30)).unwrap();
            assert_eq!(verified_batch.len(), 1);
            assert!(!verified_batch.first().unwrap().meta().discard());
            assert_eq!(verified_batch.first().unwrap().data(..).unwrap(), tx_bytes);
        }
        // Receiving the sentinel proves that the preceding packet was processed.
        let verified_batch = verified_r.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(verified_batch.len(), 1);
        assert!(!verified_batch.first().unwrap().meta().discard());
        assert_eq!(
            verified_batch.first().unwrap().data(..).unwrap(),
            sentinel_bytes
        );

        drop(packet_s);
        stage.join().unwrap();
    }
}
