#![allow(clippy::implicit_hasher)]
use {
    crate::shred::{self, filter::feature_first_effective_slot},
    agave_feature_set::verify_signatures_simd0376,
    solana_clock::Slot,
    solana_hash::Hash,
    solana_nohash_hasher::BuildNoHashHasher,
    solana_perf::{packet::BytesPacket, sigverify::verify_signature},
    solana_pubkey::Pubkey,
    solana_runtime::bank::Bank,
    solana_signature::Signature,
    std::{collections::HashMap, sync::RwLock},
};
#[cfg(test)]
use {solana_keypair::Keypair, solana_signer::Signer};

pub type LruCache = lazy_lru::LruCache<(Signature, Pubkey, /*merkle root:*/ Hash), ()>;

pub type SlotPubkeys = HashMap<Slot, Pubkey, BuildNoHashHasher<Slot>>;

/// Returns the first shred slot whose signature is verified under the
/// SIMD-0376 rules, or `None` if SIMD-0376 is not yet active in `root_bank`.
///
/// Like other shred feature flags, SIMD-0376 takes effect for shreds one epoch
/// after activation: if activated in epoch `E`, shreds of slots in epoch `E + 1`
/// and later use the SIMD-0376 rules, regardless of how they are obtained
/// (turbine, repair or a duplicate-shred proof).
#[must_use]
pub fn simd0376_first_effective_shred_slot(root_bank: &Bank) -> Option<Slot> {
    feature_first_effective_slot(&verify_signatures_simd0376::id(), root_bank)
}

/// Returns true if the signature of a shred of `slot` is verified under the
/// SIMD-0376 rules, given the first effective slot returned by
/// [`simd0376_first_effective_shred_slot`].
#[inline]
#[must_use]
pub fn use_simd0376_for_shred(slot: Slot, simd0376_first_slot: Option<Slot>) -> bool {
    simd0376_first_slot.is_some_and(|first_slot| slot >= first_slot)
}

/// `simd0376_first_slot` is the first shred slot verified under the SIMD-0376
/// rules, see [`simd0376_first_effective_shred_slot`].
#[must_use]
pub fn verify_shred_cpu(
    packet: &BytesPacket,
    slot_leaders: &SlotPubkeys,
    cache: &RwLock<LruCache>,
    simd0376_first_slot: Option<Slot>,
) -> bool {
    if packet.meta().discard() {
        return false;
    }
    let Some(shred) = shred::layout::get_shred(packet) else {
        return false;
    };
    let Some(slot) = shred::layout::get_slot(shred) else {
        return false;
    };
    trace!("slot {slot}");
    let Some(pubkey) = slot_leaders.get(&slot) else {
        return false;
    };
    let Some(signature) = shred::layout::get_signature(shred) else {
        return false;
    };
    trace!("signature {signature}");
    let Some(data) = shred::layout::get_merkle_root(shred) else {
        return false;
    };

    // The Merkle root commits to the shred's slot, so the verification rules
    // are the same for every shred matching a cached key.
    let key = (signature, *pubkey, data);
    if cache.read().unwrap().get(&key).is_some() {
        true
    } else if verify_signature(
        &key.0,
        key.1.as_ref(),
        key.2.as_ref(),
        use_simd0376_for_shred(slot, simd0376_first_slot),
    ) {
        cache.write().unwrap().put(key, ());
        true
    } else {
        false
    }
}

#[cfg(test)]
fn sign_shred_cpu(keypair: &Keypair, packet: &mut BytesPacket) {
    let sig = shred::layout::SIGNATURE_RANGE;
    let msg = shred::layout::get_shred(packet)
        .and_then(shred::layout::get_merkle_root)
        .unwrap();
    assert!(
        packet.meta().size >= sig.end,
        "packet is not large enough for a signature"
    );
    let signature = keypair.sign_message(msg.as_ref());
    trace!("signature {signature:?}");
    let mut buffer = packet
        .data(..)
        .expect("packet should not be discarded")
        .to_vec();
    buffer[sig].copy_from_slice(signature.as_ref());
    packet.copy_from_slice(&buffer);
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            shred::{DATA_SHREDS_PER_FEC_BLOCK, ProcessShredsStats, Shred},
            shredder::Shredder,
        },
        assert_matches::assert_matches,
        itertools::Itertools,
        rand::{Rng, seq::SliceRandom},
        solana_entry::entry::Entry,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_perf::packet::{BytesPacketBatch, PacketBatch},
        solana_signer::Signer,
        solana_system_transaction as system_transaction,
        solana_transaction::Transaction,
        std::iter::{once, repeat_with},
        test_case::test_case,
    };

    fn verify_batches(
        batches: &mut [PacketBatch],
        slot_leaders: &SlotPubkeys,
        cache: &RwLock<LruCache>,
    ) {
        for batch in batches {
            for packet in batch.iter_mut() {
                if !packet.meta().discard() && !verify_shred_cpu(packet, slot_leaders, cache, None)
                {
                    packet.meta_mut().set_discard(true);
                }
            }
        }
    }

    fn sign_shreds(keypair: &Keypair, batches: &mut [PacketBatch]) {
        for batch in batches {
            for packet in batch.iter_mut() {
                sign_shred_cpu(keypair, packet);
            }
        }
    }

    fn run_test_sigverify_shred_cpu(slot: Slot) {
        agave_logger::setup();
        let cache = RwLock::new(LruCache::new(/*capacity:*/ 128));
        let shredder = Shredder::new(slot, slot.saturating_sub(1), 0, 0).unwrap();
        let keypair = Keypair::new();
        let (mut shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &keypair,
            &[],
            true,
            Hash::default(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );
        let shred = shreds.pop().unwrap();
        assert_eq!(shred.slot(), slot);
        trace!("signature {}", shred.signature());
        let packet = shred.payload().to_bytes_packet(None);

        let leader_slots: SlotPubkeys = [(slot, keypair.pubkey())].into_iter().collect();
        assert!(verify_shred_cpu(&packet, &leader_slots, &cache, None));

        let wrong_keypair = Keypair::new();
        let leader_slots: SlotPubkeys = [(slot, wrong_keypair.pubkey())].into_iter().collect();
        assert!(!verify_shred_cpu(&packet, &leader_slots, &cache, None));

        let leader_slots: SlotPubkeys = HashMap::default();
        assert!(!verify_shred_cpu(&packet, &leader_slots, &cache, None));
    }

    #[test]
    fn test_sigverify_shred_cpu() {
        run_test_sigverify_shred_cpu(0xdead_c0de);
    }

    #[test]
    fn test_use_simd0376_for_shred() {
        assert!(!use_simd0376_for_shred(0, None));
        assert!(!use_simd0376_for_shred(Slot::MAX, None));
        assert!(!use_simd0376_for_shred(99, Some(100)));
        assert!(use_simd0376_for_shred(100, Some(100)));
        assert!(use_simd0376_for_shred(101, Some(100)));
    }

    #[test]
    fn test_sigverify_shred_cpu_simd0376() {
        let slot = 0xdead_c0de;
        let shredder = Shredder::new(slot, slot - 1, 0, 0).unwrap();
        let keypair = Keypair::new();
        let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            &keypair,
            &[],
            true,
            Hash::default(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );
        let shred = shreds.last().unwrap();
        let mut packet = shred.payload().to_bytes_packet(None);

        // Re-sign the shred with a torsion component in `R`.
        let merkle_root = shred::layout::get_shred(&packet)
            .and_then(shred::layout::get_merkle_root)
            .unwrap();
        let signature = solana_perf::test_tx::sign_with_torsion_r(&keypair, merkle_root.as_ref());
        let mut buffer = packet.data(..).unwrap().to_vec();
        buffer[shred::layout::SIGNATURE_RANGE].copy_from_slice(signature.as_ref());
        packet.copy_from_slice(&buffer);

        let leader_slots: SlotPubkeys = [(slot, keypair.pubkey())].into_iter().collect();
        // Not active, or effective only from a later slot: strict rules reject.
        for simd0376_first_slot in [None, Some(slot + 1)] {
            let cache = RwLock::new(LruCache::new(/*capacity:*/ 128));
            assert!(!verify_shred_cpu(
                &packet,
                &leader_slots,
                &cache,
                simd0376_first_slot
            ));
        }
        // Effective for the shred's slot: SIMD-0376 rules accept.
        for simd0376_first_slot in [Some(slot), Some(slot - 1)] {
            let cache = RwLock::new(LruCache::new(/*capacity:*/ 128));
            assert!(verify_shred_cpu(
                &packet,
                &leader_slots,
                &cache,
                simd0376_first_slot
            ));
        }

        // `Shred::verify_with_rules` agrees.
        let shred = Shred::new_from_serialized_shred(buffer).unwrap();
        assert!(!shred.verify(&keypair.pubkey()));
        assert!(!shred.verify_with_rules(&keypair.pubkey(), false));
        assert!(shred.verify_with_rules(&keypair.pubkey(), true));
    }

    fn make_packet_batch(keypair: &Keypair, slot: Slot) -> PacketBatch {
        let shredder = Shredder::new(slot, slot.saturating_sub(1), 0, 0).unwrap();
        let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
            keypair,
            &[],
            true,
            Hash::default(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        );
        shreds
            .iter()
            .map(|shred| shred.payload().to_bytes_packet(None))
            .collect::<BytesPacketBatch>()
            .into()
    }

    #[test]
    fn test_verify_batches_missing_slot_leader() {
        let slot = 0xdead_c0de;
        let keypair = Keypair::new();
        let cache = RwLock::new(LruCache::new(128));

        let mut batches = [make_packet_batch(&keypair, slot)];
        assert!(!batches[0].is_empty());

        let leaders: SlotPubkeys = [(slot, keypair.pubkey())].into_iter().collect();
        verify_batches(&mut batches, &leaders, &cache);
        assert!(batches.iter().flatten().all(|p| !p.meta().discard()));

        let mut batches = [make_packet_batch(&keypair, slot)];
        verify_batches(&mut batches, &SlotPubkeys::default(), &cache);
        assert!(batches.iter().flatten().all(|p| p.meta().discard()));
    }

    #[test]
    fn test_verify_batches_zero_size_packets() {
        let slot = 0xdead_c0de;
        let keypair = Keypair::new();
        let cache = RwLock::new(LruCache::new(128));
        let leaders: SlotPubkeys = [(slot, keypair.pubkey())].into_iter().collect();

        let mut batches = [make_packet_batch(&keypair, slot)];
        assert!(!batches[0].is_empty());

        for packet in batches[0].iter_mut() {
            packet.copy_from_slice(&[]);
            packet.meta_mut().size = 0;
        }

        verify_batches(&mut batches, &leaders, &cache);
        assert!(batches.iter().flatten().all(|p| p.meta().discard()));
    }

    fn make_transaction<R: Rng>(rng: &mut R) -> Transaction {
        let block = rng.random::<[u8; 32]>();
        let recent_blockhash = solana_sha256_hasher::hashv(&[&block]);
        system_transaction::transfer(
            &Keypair::new(),       // from
            &Pubkey::new_unique(), // to
            rng.random(),          // lamports
            recent_blockhash,
        )
    }

    fn make_entry<R: Rng>(rng: &mut R, prev_hash: &Hash) -> Entry {
        let size = rng.random_range(16..32);
        let txs = repeat_with(|| make_transaction(rng)).take(size).collect();
        Entry::new(
            prev_hash,
            rng.random_range(1..64), // num_hashes
            txs,
        )
    }

    fn make_entries<R: Rng>(rng: &mut R, num_entries: usize) -> Vec<Entry> {
        let prev_hash = solana_sha256_hasher::hashv(&[&rng.random::<[u8; 32]>()]);
        let entry = make_entry(rng, &prev_hash);
        std::iter::successors(Some(entry), |entry| Some(make_entry(rng, &entry.hash)))
            .take(num_entries)
            .collect()
    }

    fn make_shreds<R: Rng>(
        rng: &mut R,
        is_last_in_slot: bool,
        keypairs: &HashMap<Slot, Keypair>,
    ) -> Vec<Shred> {
        let mut shreds: Vec<_> = keypairs
            .iter()
            .flat_map(|(&slot, keypair)| {
                let parent_slot = slot - rng.random::<u16>().max(1) as Slot;
                let num_entries = rng.random_range(64..128);
                let next_shred_index = rng.random_range(0..83) * DATA_SHREDS_PER_FEC_BLOCK as u32;
                let next_code_index = next_shred_index;
                Shredder::new(
                    slot,
                    parent_slot,
                    rng.random_range(0..0x40), // reference_tick
                    rng.random(),              // version
                )
                .unwrap()
                .make_merkle_shreds_from_entries(
                    keypair,
                    &make_entries(rng, num_entries),
                    is_last_in_slot,
                    Hash::new_from_array(rng.random()), // chained_merkle_root
                    next_shred_index,
                    next_code_index,
                    &mut ProcessShredsStats::default(),
                )
                .into_iter()
            })
            .collect();
        shreds.shuffle(rng);
        // Assert that all shreds verify and sanitize.
        for shred in &shreds {
            let pubkey = keypairs[&shred.slot()].pubkey();
            assert!(shred.verify(&pubkey));
            assert_matches!(shred.sanitize(), Ok(()));
        }
        // Verify using layout api.
        for shred in &shreds {
            let shred = shred.payload();
            let slot = shred::layout::get_slot(shred).unwrap();
            let signature = shred::layout::get_signature(shred).unwrap();
            let pubkey = keypairs[&slot].pubkey();
            let data = shred::layout::get_merkle_root(shred).unwrap();
            assert!(signature.verify(pubkey.as_ref(), data.as_ref()));
        }
        shreds
    }

    fn make_packets<R: Rng>(rng: &mut R, shreds: &[Shred]) -> Vec<PacketBatch> {
        let mut packets = shreds
            .iter()
            .map(|shred| shred.payload().to_bytes_packet(None));
        let packets: Vec<PacketBatch> = repeat_with(|| {
            let size = rng.random_range(0..16);
            let batch = packets.by_ref().take(size).collect::<BytesPacketBatch>();
            (size == 0 || !batch.is_empty()).then_some(batch.into())
        })
        .while_some()
        .collect();
        assert_eq!(
            shreds.len(),
            packets.iter().map(|batch| batch.len()).sum::<usize>()
        );
        packets
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_verify_shreds_fuzz(is_last_in_slot: bool) {
        let mut rng = rand::rng();
        let cache = RwLock::new(LruCache::new(/*capacity:*/ 128));
        let keypairs = repeat_with(|| rng.random_range(169_367_809..169_906_789))
            .map(|slot| (slot, Keypair::new()))
            .take(3)
            .collect();
        let shreds = make_shreds(&mut rng, is_last_in_slot, &keypairs);
        let pubkeys: SlotPubkeys = keypairs
            .iter()
            .map(|(&slot, keypair)| (slot, keypair.pubkey()))
            .chain(once((Slot::MAX, Pubkey::default())))
            .collect();
        let mut packets = make_packets(&mut rng, &shreds);
        verify_batches(&mut packets, &pubkeys, &cache);
        assert!(
            packets
                .iter()
                .flatten()
                .all(|packet| !packet.meta().discard())
        );
        // Invalidate signatures for a random number of packets.
        let expected_discards = packets
            .iter_mut()
            .map(|packets| {
                packets
                    .iter_mut()
                    .map(|packet| {
                        let coin_flip: bool = rng.random();
                        if !coin_flip {
                            shred::layout::corrupt_packet(&mut rng, packet, &keypairs);
                        }
                        !coin_flip
                    })
                    .collect::<Vec<bool>>()
            })
            .collect::<Vec<_>>();
        verify_batches(&mut packets, &pubkeys, &cache);
        assert!(
            packets
                .iter()
                .zip(expected_discards.iter())
                .all(|(batch, expected)| {
                    batch
                        .iter()
                        .zip(expected)
                        .all(|(packet, should_discard)| packet.meta().discard() == *should_discard)
                })
        );
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_sign_shreds(is_last_in_slot: bool) {
        let mut rng = rand::rng();
        let cache = RwLock::new(LruCache::new(/*capacity:*/ 128));
        let shreds = {
            let keypairs = repeat_with(|| rng.random_range(169_367_809..169_906_789))
                .map(|slot| (slot, Keypair::new()))
                .take(3)
                .collect();
            make_shreds(&mut rng, is_last_in_slot, &keypairs)
        };
        let keypair = Keypair::new();
        let pubkeys: SlotPubkeys = {
            let pubkey = keypair.pubkey();
            shreds
                .iter()
                .map(Shred::slot)
                .map(|slot| (slot, pubkey))
                .chain(once((Slot::MAX, Pubkey::default())))
                .collect()
        };
        let mut packets = make_packets(&mut rng, &shreds);
        // Assert that initially all signatures are invalid.
        verify_batches(&mut packets, &pubkeys, &cache);
        assert!(
            packets
                .iter()
                .flatten()
                .all(|packet| packet.meta().discard())
        );
        // Sign and verify shreds signatures.
        packets.iter_mut().for_each(|batch| {
            batch
                .iter_mut()
                .for_each(|packet| packet.meta_mut().set_discard(false));
        });
        sign_shreds(&keypair, &mut packets);
        verify_batches(&mut packets, &pubkeys, &cache);
        assert!(
            packets
                .iter()
                .flatten()
                .all(|packet| !packet.meta().discard())
        );
    }
}
