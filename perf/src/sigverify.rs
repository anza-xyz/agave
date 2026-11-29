//! The `sigverify` module provides digital signature verification functions.
//! By default, signatures are verified in parallel using all available CPU
//! cores.
use {
    crate::packet::{BytesPacket, PacketBatch, PacketFlags},
    agave_transaction_view::{
        transaction_version::TransactionVersion, transaction_view::SanitizedTransactionView,
    },
    rayon::prelude::*,
    solana_signature::Signature,
};

// Empirically derived to constrain max verify latency to ~8ms at lower packet counts
pub const VERIFY_PACKET_CHUNK_SIZE: usize = 128;

/// Verifies `signature` over `message` against the Ed25519 public key
/// `pubkey`.
///
/// When `use_simd0376` is false this is [`Signature::verify`], the existing
/// strict (`verify_strict`) rules. When it is true this is
/// [`Signature::verify_simd0376`], the cofactored rules of [SIMD-0376].
///
/// [SIMD-0376]: https://github.com/solana-foundation/solana-improvement-documents/blob/main/proposals/0376-verify-strict.md
#[inline]
#[must_use]
pub fn verify_signature(
    signature: &Signature,
    pubkey: &[u8],
    message: &[u8],
    use_simd0376: bool,
) -> bool {
    if use_simd0376 {
        signature.verify_simd0376(pubkey, message)
    } else {
        signature.verify(pubkey, message)
    }
}

/// Returns true if `bytes` is a canonical encoding of an Edwards25519 point's
/// `y` coordinate, i.e. `y < 2^255 - 19`.
///
/// This does not check the sign bit of an `x = 0` point: the only such
/// non-canonical encodings are of small-order points, which both the strict
/// and the SIMD-0376 rules reject anyway.
fn is_canonical_y(bytes: &[u8; 32]) -> bool {
    // y >= p iff the low 255 bits are in [2^255 - 19, 2^255 - 1], i.e. the
    // top byte (sign bit masked) is 0x7f, the middle bytes are 0xff and the
    // lowest byte is >= 0xed.
    !(bytes[31] & 0x7f == 0x7f && bytes[1..31].iter().all(|&b| b == 0xff) && bytes[0] >= 0xed)
}

/// Returns true if the signature on the packet verifies.
/// Caller must do packet.set_discard(true) if this returns false.
#[must_use]
fn verify_packet(packet: &mut BytesPacket, reject_non_vote: bool, use_simd0376: bool) -> bool {
    // If this packet was already marked as discard, drop it
    if packet.meta().discard() {
        return false;
    }

    let Some(data) = packet.data(..) else {
        return false;
    };

    let (is_simple_vote_tx, verified) = {
        let Ok(view) = SanitizedTransactionView::try_new_sanitized(data) else {
            return false;
        };

        let is_simple_vote_tx = is_simple_vote_transaction_view(&view);
        if reject_non_vote && !is_simple_vote_tx {
            (is_simple_vote_tx, false)
        } else {
            (
                is_simple_vote_tx,
                verify_ingest_transaction_view_signatures(&view, use_simd0376),
            )
        }
    };

    if is_simple_vote_tx {
        packet.meta_mut().flags |= PacketFlags::SIMPLE_VOTE_TX;
    }

    verified
}

/// Returns true if every signature on the sanitized transaction verifies
/// against its corresponding static account key. Short circuit on first bad signature
///
/// `use_simd0376` selects the verification rules, see [`verify_signature`].
pub fn verify_transaction_view_signatures<D: AsRef<[u8]>>(
    view: &SanitizedTransactionView<D>,
    use_simd0376: bool,
) -> bool {
    let message = view.message_data();
    view.signatures()
        .iter()
        .zip(view.static_account_keys())
        .all(|(signature, pubkey)| {
            verify_signature(signature, pubkey.as_ref(), message, use_simd0376)
        })
}

/// Signature verification for transactions entering the leader's ingest
/// pipeline, ahead of execution.
///
/// SIMD-0376 requires that a transaction verified before the activation slot
/// and still buffered once it is reached is valid under the new rules. A
/// signature accepted by the strict rules is also accepted by the SIMD-0376
/// rules provided its public key and `R` are canonically encoded, and the
/// strict rules already reject a non-canonical `R`. So, until SIMD-0376 is
/// active, this also rejects non-canonical public keys, which keeps every
/// ingested transaction valid under both rules. Honestly generated keys are
/// always canonical.
fn verify_ingest_transaction_view_signatures<D: AsRef<[u8]>>(
    view: &SanitizedTransactionView<D>,
    use_simd0376: bool,
) -> bool {
    if use_simd0376 {
        return verify_transaction_view_signatures(view, true);
    }
    let message = view.message_data();
    view.signatures()
        .iter()
        .zip(view.static_account_keys())
        .all(|(signature, pubkey)| {
            is_canonical_y(pubkey.as_array()) && signature.verify(pubkey.as_ref(), message)
        })
}

pub fn count_packets_in_batches(batches: &[PacketBatch]) -> usize {
    batches.iter().map(|batch| batch.len()).sum()
}

pub fn count_valid_packets<'a>(batches: impl IntoIterator<Item = &'a PacketBatch>) -> usize {
    batches
        .into_iter()
        .map(|batch| batch.into_iter().filter(|p| !p.meta().discard()).count())
        .sum()
}

fn is_simple_vote_transaction_view<D: AsRef<[u8]>>(view: &SanitizedTransactionView<D>) -> bool {
    // vote could have 1 or 2 sigs; zero sig has already been excluded by sanitization.
    if view.num_signatures() > 2 {
        return false;
    }

    // simple vote should only be legacy message
    if !matches!(view.version(), TransactionVersion::Legacy) {
        return false;
    }

    // skip if has more than 1 instruction
    if view.num_instructions() != 1 {
        return false;
    }

    let mut instructions = view.instructions_iter();
    let Some(instruction) = instructions.next() else {
        return false;
    };
    if instructions.next().is_some() {
        return false;
    }

    let program_id_index = usize::from(instruction.program_id_index);
    let Some(program_id) = view.static_account_keys().get(program_id_index) else {
        return false;
    };

    *program_id == solana_sdk_ids::vote::id()
}

pub fn ed25519_verify(
    thread_pool: &rayon::ThreadPool,
    batches: &mut [PacketBatch],
    reject_non_vote: bool,
    packet_count: usize,
    use_simd0376: bool,
) {
    debug!("CPU ECDSA for {packet_count}");
    thread_pool.install(|| {
        batches.par_iter_mut().flatten().for_each(|packet| {
            if !packet.meta().discard() && !verify_packet(packet, reject_non_vote, use_simd0376) {
                packet.meta_mut().set_discard(true);
            }
        });
    });
}

pub fn ed25519_verify_serial(batch: &mut PacketBatch, reject_non_vote: bool, use_simd0376: bool) {
    for packet in batch.iter_mut() {
        if !packet.meta().discard() && !verify_packet(packet, reject_non_vote, use_simd0376) {
            packet.meta_mut().set_discard(true);
        }
    }
}

#[cfg(feature = "dev-context-only-utils")]
pub fn threadpool_for_tests() -> rayon::ThreadPool {
    // Four threads is sufficient for unit tests
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .thread_name(|i| format!("solSigVerTest{i:02}"))
        .build()
        .expect("new rayon threadpool")
}

#[cfg(feature = "dev-context-only-utils")]
pub fn threadpool_for_benches() -> rayon::ThreadPool {
    let num_threads = (num_cpus::get() / 2).max(1);
    rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .thread_name(|i| format!("solSigVerBnch{i:02}"))
        .build()
        .expect("new rayon threadpool")
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::*,
        crate::{
            packet::{BytesPacket, BytesPacketBatch},
            sigverify::{self},
            test_tx::{new_test_vote_tx, test_multisig_tx, test_tx},
        },
        agave_transaction_view::result::TransactionViewError,
        assert_matches::assert_matches,
        bytes::Bytes,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_message::{
            AccountMeta, Instruction, MESSAGE_VERSION_PREFIX, Message, MessageHeader,
            VersionedMessage, compiled_instruction::CompiledInstruction,
        },
        solana_pubkey::Pubkey,
        solana_signature::Signature,
        solana_signer::Signer,
        solana_system_interface::instruction as system_instruction,
        solana_transaction::{Transaction, versioned::VersionedTransaction},
    };

    fn new_test_vote_tx_v0() -> VersionedTransaction {
        let payer = Keypair::new();
        let instruction = Instruction {
            program_id: solana_vote_program::id(),
            accounts: vec![AccountMeta::new(payer.pubkey(), true)],
            data: vec![1, 2, 3],
        };
        let message = solana_message::v0::Message::try_compile(
            &payer.pubkey(),
            &[instruction],
            &[],
            Hash::new_unique(),
        )
        .unwrap();
        VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap()
    }

    fn test_tx_v1() -> VersionedTransaction {
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let instruction = system_instruction::transfer(&payer.pubkey(), &recipient, 1);
        let message = solana_message::v1::Message::try_compile_with_config(
            &payer.pubkey(),
            &[instruction],
            Hash::new_unique(),
            solana_message::v1::TransactionConfig::empty(),
        )
        .unwrap();

        VersionedTransaction::try_new(VersionedMessage::V1(message), &[&payer]).unwrap()
    }

    fn packet_from_num_sigs(required_num_sigs: u8, actual_num_sigs: usize) -> BytesPacket {
        let message = Message {
            header: MessageHeader {
                num_required_signatures: required_num_sigs,
                num_readonly_signed_accounts: 12,
                num_readonly_unsigned_accounts: 11,
            },
            account_keys: vec![],
            recent_blockhash: Hash::default(),
            instructions: vec![],
        };
        let mut tx = Transaction::new_unsigned(message);
        tx.signatures = vec![Signature::default(); actual_num_sigs];
        BytesPacket::from_data(tx).unwrap()
    }

    #[test]
    fn test_untrustworthy_sigs() {
        let required_num_sigs = 14;
        let actual_num_sigs = 5;

        let mut packet = packet_from_num_sigs(required_num_sigs, actual_num_sigs);
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_small_packet() {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        data[0] = 0xff;
        data[1] = 0xff;
        data.truncate(2);

        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_pubkey_too_small() {
        agave_logger::setup();
        let mut tx = test_tx();
        let sig = tx.signatures[0];
        const NUM_SIG: usize = 18;
        tx.signatures = vec![sig; NUM_SIG];
        tx.message.account_keys = vec![];
        tx.message.header.num_required_signatures = NUM_SIG as u8;
        let mut packet = BytesPacket::from_data(tx).unwrap();

        assert!(!verify_packet(&mut packet, false, false));

        packet.meta_mut().set_discard(false);
        let mut batches = generate_packet_batches(&packet, 1, 1);
        ed25519_verify(&mut batches);
        assert!(batches[0].first().unwrap().meta().discard());
    }

    #[test]
    fn test_pubkey_len() {
        // See that the verify cannot walk off the end of the packet
        // trying to index into the account_keys to access pubkey.
        agave_logger::setup();

        const NUM_SIG: usize = 17;
        let keypair1 = Keypair::new();
        let pubkey1 = keypair1.pubkey();
        let mut message = Message::new(&[], Some(&pubkey1));
        message.account_keys.push(pubkey1);
        message.account_keys.push(pubkey1);
        message.header.num_required_signatures = NUM_SIG as u8;
        message.recent_blockhash = Hash::new_from_array(pubkey1.to_bytes());
        let mut tx = Transaction::new_unsigned(message);

        info!("message: {:?}", tx.message_data());
        info!("tx: {tx:?}");
        let sig = keypair1.try_sign_message(&tx.message_data()).unwrap();
        tx.signatures = vec![sig; NUM_SIG];

        let mut packet = BytesPacket::from_data(tx).unwrap();

        assert!(!verify_packet(&mut packet, false, false));

        packet.meta_mut().set_discard(false);
        let mut batches = generate_packet_batches(&packet, 1, 1);
        ed25519_verify(&mut batches);
        assert!(batches[0].first().unwrap().meta().discard());
    }

    #[test]
    fn test_large_sig_len() {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        // Make the signatures len huge
        data[0] = 0x7f;

        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_really_large_sig_len() {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        // Make the signatures len huge
        data[0] = 0xff;
        data[1] = 0xff;
        data[2] = 0xff;
        data[3] = 0xff;

        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_invalid_pubkey_len() {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        // make pubkey len huge
        const PUBKEY_OFFSET: usize =
            1 + core::mem::size_of::<Signature>() + core::mem::size_of::<MessageHeader>();
        data[PUBKEY_OFFSET] = 0x7f;

        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_fee_payer_is_debitable() {
        let message = Message {
            header: MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 1,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![],
            recent_blockhash: Hash::default(),
            instructions: vec![],
        };
        let mut tx = Transaction::new_unsigned(message);
        tx.signatures = vec![Signature::default()];
        let mut packet = BytesPacket::from_data(tx).unwrap();
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_unsupported_version() {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        // Set message version to 2. V1 is supported by transaction-view, but
        // still explicitly feature-gated by sigverify.
        const MESSAGE_OFFSET: usize = 1 + core::mem::size_of::<Signature>();
        data[MESSAGE_OFFSET] = MESSAGE_VERSION_PREFIX + 2;

        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!sigverify::verify_packet(&mut packet, false, false));
    }

    fn generate_bytes_packet_batches(
        packet: &BytesPacket,
        num_packets_per_batch: usize,
        num_batches: usize,
    ) -> Vec<BytesPacketBatch> {
        let batches: Vec<BytesPacketBatch> = (0..num_batches)
            .map(|_| {
                let mut packet_batch = BytesPacketBatch::with_capacity(num_packets_per_batch);
                for _ in 0..num_packets_per_batch {
                    packet_batch.push(packet.clone());
                }
                assert_eq!(packet_batch.len(), num_packets_per_batch);
                packet_batch
            })
            .collect();
        assert_eq!(batches.len(), num_batches);

        batches
    }

    fn generate_packet_batches(
        packet: &BytesPacket,
        num_packets_per_batch: usize,
        num_batches: usize,
    ) -> Vec<PacketBatch> {
        // generate packet vector
        let batches: Vec<PacketBatch> = (0..num_batches)
            .map(|_| {
                let mut packet_batch = BytesPacketBatch::with_capacity(num_packets_per_batch);
                for _ in 0..num_packets_per_batch {
                    packet_batch.push(packet.clone());
                }
                assert_eq!(packet_batch.len(), num_packets_per_batch);
                packet_batch.into()
            })
            .collect();
        assert_eq!(batches.len(), num_batches);

        batches
    }

    fn test_verify_n(n: usize, modify_data: bool) {
        let tx = test_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        // jumble some data to test failure
        if modify_data {
            data[20] = data[20].wrapping_add(10);
        }

        let packet = BytesPacket::from_bytes(None, Bytes::from(data));
        let mut batches = generate_packet_batches(&packet, n, 2);

        // verify packets
        ed25519_verify(&mut batches);

        // check result
        let should_discard = modify_data;
        assert!(
            batches
                .iter()
                .flat_map(|batch| batch.iter())
                .all(|p| p.meta().discard() == should_discard)
        );
    }

    fn ed25519_verify(batches: &mut [PacketBatch]) {
        let threadpool = threadpool_for_tests();
        let packet_count = sigverify::count_packets_in_batches(batches);
        sigverify::ed25519_verify(&threadpool, batches, false, packet_count, false);
    }

    #[test]
    fn test_verify_tampered_sig_len() {
        let mut tx = test_tx();
        // pretend malicious leader dropped a signature...
        tx.signatures.pop();
        let packet = BytesPacket::from_data(tx).unwrap();

        let mut batches = generate_packet_batches(&packet, 1, 1);

        // verify packets
        ed25519_verify(&mut batches);
        assert!(
            batches
                .iter()
                .flat_map(|batch| batch.iter())
                .all(|p| p.meta().discard())
        );
    }

    #[test]
    fn test_verify_zero() {
        test_verify_n(0, false);
    }

    #[test]
    fn test_verify_one() {
        test_verify_n(1, false);
    }

    #[test]
    fn test_verify_seventy_one() {
        test_verify_n(71, false);
    }

    #[test]
    fn test_verify_medium_pass() {
        test_verify_n(VERIFY_PACKET_CHUNK_SIZE, false);
    }

    #[test]
    fn test_verify_large_pass() {
        test_verify_n(VERIFY_PACKET_CHUNK_SIZE * 32, false);
    }

    #[test]
    fn test_verify_medium_fail() {
        test_verify_n(VERIFY_PACKET_CHUNK_SIZE, true);
    }

    #[test]
    fn test_verify_large_fail() {
        test_verify_n(VERIFY_PACKET_CHUNK_SIZE * 32, true);
    }

    #[test]
    fn test_verify_multisig() {
        agave_logger::setup();

        let tx = test_multisig_tx();
        let mut data = wincode::serialize(&tx).unwrap();

        let n = 4;
        let num_batches = 3;
        let packet = BytesPacket::from_bytes(None, Bytes::from(data.clone()));
        let mut batches = generate_bytes_packet_batches(&packet, n, num_batches);

        data[40] = data[40].wrapping_add(8);
        let packet = BytesPacket::from_bytes(None, Bytes::from(data.clone()));

        batches[0].push(packet);

        // verify packets
        let mut batches: Vec<PacketBatch> = batches.into_iter().map(PacketBatch::from).collect();
        ed25519_verify(&mut batches);

        // check result
        let ref_ans = 1u8;
        let mut ref_vec = vec![vec![ref_ans; n]; num_batches];
        ref_vec[0].push(0u8);
        assert!(
            batches
                .iter()
                .flat_map(|batch| batch.iter())
                .zip(ref_vec.into_iter().flatten())
                .all(|(p, discard)| {
                    if discard == 0 {
                        p.meta().discard()
                    } else {
                        !p.meta().discard()
                    }
                })
        );
    }

    #[test]
    fn test_verify_fail() {
        test_verify_n(5, true);
    }

    #[test]
    fn test_is_simple_vote_transaction() {
        agave_logger::setup();
        let mut rng = rand::rng();

        // transfer tx is not
        {
            let mut tx = test_tx();
            tx.message.instructions[0].data = vec![1, 2, 3];
            let packet = BytesPacket::from_data(tx).unwrap();
            let view =
                SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
            assert!(!is_simple_vote_transaction_view(&view));
        }

        // single legacy vote tx is
        {
            let mut tx = new_test_vote_tx(&mut rng);
            tx.message.instructions[0].data = vec![1, 2, 3];
            let packet = BytesPacket::from_data(tx).unwrap();
            let view =
                SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
            assert!(is_simple_vote_transaction_view(&view));
        }

        // single versioned vote tx is not
        {
            let tx = new_test_vote_tx_v0();
            let packet = BytesPacket::from_data(tx).unwrap();

            let view =
                SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
            assert!(!is_simple_vote_transaction_view(&view));
            assert!(!packet.meta().is_simple_vote_tx());
        }

        // multiple mixed tx is not
        {
            let key = Keypair::new();
            let key1 = Pubkey::new_unique();
            let key2 = Pubkey::new_unique();
            let tx = Transaction::new_with_compiled_instructions(
                &[&key],
                &[key1, key2],
                Hash::default(),
                vec![solana_vote_program::id(), Pubkey::new_unique()],
                vec![
                    CompiledInstruction::new(3, &(), vec![0, 1]),
                    CompiledInstruction::new(4, &(), vec![0, 2]),
                ],
            );
            let packet = BytesPacket::from_data(tx).unwrap();
            let view =
                SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
            assert!(!is_simple_vote_transaction_view(&view));
        }

        // single legacy vote tx with extra (invalid) signature is not
        {
            let mut tx = new_test_vote_tx(&mut rng);
            tx.signatures.push(Signature::default());
            tx.message.header.num_required_signatures = 3;
            tx.message.instructions[0].data = vec![1, 2, 3];
            let packet = BytesPacket::from_data(tx).unwrap();
            let view =
                SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
            assert!(!is_simple_vote_transaction_view(&view));
        }
    }

    #[test]
    fn test_verify_packet_tx_v1() {
        let tx = test_tx_v1();
        let mut packet = BytesPacket::from_bytes(None, wincode::serialize(&tx).unwrap());

        assert!(verify_packet(&mut packet, false, false));
    }

    #[test]
    fn test_verify_packet_tx_v1_no_signatures() {
        let mut tx = test_tx_v1();
        let VersionedMessage::V1(message) = &mut tx.message else {
            unreachable!()
        };

        message.header.num_required_signatures = 0;
        tx.signatures.clear();
        let data = wincode::serialize(&tx).unwrap();

        assert_matches!(
            SanitizedTransactionView::try_new_sanitized(data.as_slice()),
            Err(TransactionViewError::SanitizeError)
        );
        let mut packet = BytesPacket::from_bytes(None, Bytes::from(data));
        assert!(!verify_packet(&mut packet, false, false));
    }

    fn hex32(s: &str) -> [u8; 32] {
        let bytes: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect();
        bytes.try_into().unwrap()
    }

    /// The test vectors of SIMD-0376, section "Signatures with torsion
    /// components": vector 0 is an honest signature, vectors 1-3 carry a
    /// torsion component in `A` and/or `R`.
    #[test]
    fn test_simd0376_vectors() {
        const MESSAGE: &[u8] = b"SIMD-0376";
        const VECTORS: [(&str, &str, &str); 4] = [
            (
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                "378f3448cf68fc54d977c7367d4ef248fd05c1384bc8ab8c90ec3011e3d2cadb",
                "237f8b8042af663b4ad84d04d78aead91668aa243c2598027763ec74312bce0c",
            ),
            (
                "9158312a9a8d6e3b34c891d6d61444f8b8211c5117ebad15bdb0bd68b07e0245",
                "378f3448cf68fc54d977c7367d4ef248fd05c1384bc8ab8c90ec3011e3d2cadb",
                "ff5bd16bfb12ff7df68015870ff0d9f68fbabb71e811a6b700efa72f1e84cb08",
            ),
            (
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                "d6e69141a5921217a696a5ed42292ed014a1ab5e7a982268f0d0716da8d05a55",
                "d51b3303a858f99f17e0418ae47d4198787740e3d2b0bc56a6a7f6d77aeb170a",
            ),
            (
                "ad38a8f0b22ab7ca46ecee7bbef12b5f336c182652fac34392f859dbd9666a7d",
                "b670cbb7309703ab268838c982b10db702fa3ec7b43754736f13cfee1c2d3524",
                "3388c63463dd67693a6aa65c3c9153254f23fe91a9d8089ee619a9d7b1c90201",
            ),
        ];
        for (index, (pubkey, r, s)) in VECTORS.into_iter().enumerate() {
            let pubkey = hex32(pubkey);
            let mut signature = [0u8; 64];
            signature[..32].copy_from_slice(&hex32(r));
            signature[32..].copy_from_slice(&hex32(s));
            let signature = Signature::from(signature);
            assert_eq!(
                verify_signature(&signature, &pubkey, MESSAGE, false),
                index == 0,
                "strict rules, vector {index}"
            );
            assert!(
                verify_signature(&signature, &pubkey, MESSAGE, true),
                "SIMD-0376 rules, vector {index}"
            );
        }

        // The all-zero public key and signature must be rejected for every
        // message under both rules.
        for message in [&b""[..], MESSAGE] {
            for use_simd0376 in [false, true] {
                assert!(!verify_signature(
                    &Signature::default(),
                    &[0u8; 32],
                    message,
                    use_simd0376
                ));
            }
        }
    }

    #[test]
    fn test_verify_torsion_signature() {
        let threadpool = threadpool_for_tests();
        let tx = crate::test_tx::test_tx_with_torsion_signature();
        let packet = BytesPacket::from_data(tx).unwrap();

        let view = SanitizedTransactionView::try_new_sanitized(packet.data(..).unwrap()).unwrap();
        assert!(!verify_transaction_view_signatures(&view, false));
        assert!(verify_transaction_view_signatures(&view, true));

        for use_simd0376 in [false, true] {
            let mut batches = generate_packet_batches(&packet, 4, 2);
            let packet_count = sigverify::count_packets_in_batches(&batches);
            sigverify::ed25519_verify(&threadpool, &mut batches, false, packet_count, use_simd0376);
            assert!(
                batches
                    .iter()
                    .flat_map(|batch| batch.iter())
                    .all(|p| p.meta().discard() != use_simd0376)
            );

            let mut batch = generate_packet_batches(&packet, 1, 3).pop().unwrap();
            sigverify::ed25519_verify_serial(&mut batch, false, use_simd0376);
            assert!(batch.iter().all(|p| p.meta().discard() != use_simd0376));
        }
    }

    #[test]
    fn test_verify_honest_signature_simd0376() {
        let threadpool = threadpool_for_tests();
        for tx in [test_tx(), test_multisig_tx()] {
            let packet = BytesPacket::from_data(tx).unwrap();
            let mut batches = generate_packet_batches(&packet, 4, 2);
            let packet_count = sigverify::count_packets_in_batches(&batches);
            sigverify::ed25519_verify(&threadpool, &mut batches, false, packet_count, true);
            assert!(
                batches
                    .iter()
                    .flat_map(|batch| batch.iter())
                    .all(|p| !p.meta().discard())
            );
        }
    }

    #[test]
    fn test_is_canonical_y() {
        // p - 1, the largest canonical y.
        let mut bytes = [0xff; 32];
        bytes[0] = 0xec;
        bytes[31] = 0x7f;
        assert!(is_canonical_y(&bytes));
        // The sign bit does not affect canonicity of y.
        bytes[31] = 0xff;
        assert!(is_canonical_y(&bytes));
        // y in [p, 2^255 - 1], with and without the sign bit.
        for low in 0xed..=0xff {
            bytes[0] = low;
            for high in [0x7f, 0xff] {
                bytes[31] = high;
                assert!(!is_canonical_y(&bytes));
            }
        }
        assert!(is_canonical_y(&[0u8; 32]));
        assert!(is_canonical_y(&hex32(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        )));
    }
}
