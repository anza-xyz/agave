use {
    rand::{CryptoRng, Rng, RngCore},
    solana_clock::Slot,
    solana_ed25519::{
        edwards::{CompressedEdwardsY, EdwardsPoint},
        scalar::Scalar,
    },
    solana_hash::Hash,
    solana_keypair::Keypair,
    solana_message::{
        Instruction, Message, VersionedMessage, compiled_instruction::CompiledInstruction,
        v0::Message as MessageV0,
    },
    solana_sdk_ids::{stake, system_program},
    solana_signature::Signature,
    solana_signer::Signer,
    solana_system_interface::instruction::SystemInstruction,
    solana_transaction::{Transaction, versioned::VersionedTransaction},
    solana_vote::vote_transaction,
    solana_vote_program::vote_state::TowerSync,
};

/// The canonical encoding of an order-8 point of Edwards25519.
const ORDER_8_POINT: [u8; 32] = [
    0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67, 0x0f,
    0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac, 0x03, 0x7a,
];

/// Signs `message` with `keypair` as RFC-8032 does, except that the
/// signature's `R` carries an order-8 torsion component: `R' = r*B + T`.
///
/// The strict (cofactorless) rules always reject such a signature, since
/// `S*B - h*A = R' - T != R'`, while the SIMD-0376 (cofactored) rules accept it.
// Curve and scalar arithmetic is modular, it cannot overflow.
#[allow(clippy::arithmetic_side_effects)]
pub fn sign_with_torsion_r(keypair: &Keypair, message: &[u8]) -> Signature {
    let expanded = solana_sha512_hasher::hash(keypair.secret_bytes());
    let expanded = expanded.as_ref();
    let mut scalar_bytes: [u8; 32] = expanded[..32].try_into().unwrap();
    scalar_bytes[0] &= 248;
    scalar_bytes[31] &= 127;
    scalar_bytes[31] |= 64;
    let a = Scalar::from_bytes_mod_order(scalar_bytes);
    let prefix = &expanded[32..];

    let pubkey = keypair.pubkey();
    let torsion = CompressedEdwardsY(ORDER_8_POINT).decompress().unwrap();
    let wide = |hash: &[u8]| Scalar::from_bytes_mod_order_wide(hash.try_into().unwrap());
    let r = wide(solana_sha512_hasher::hashv(&[prefix, message]).as_ref());
    let big_r = (EdwardsPoint::mul_base(&r) + torsion).compress();
    let h =
        wide(solana_sha512_hasher::hashv(&[big_r.as_bytes(), pubkey.as_ref(), message]).as_ref());
    let s = r + h * a;

    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(big_r.as_bytes());
    signature[32..].copy_from_slice(s.as_bytes());
    Signature::from(signature)
}

/// Returns a transfer transaction whose only signature carries a torsion
/// component, see [`sign_with_torsion_r`].
pub fn test_tx_with_torsion_signature() -> Transaction {
    let keypair = Keypair::new();
    let to = Keypair::new().pubkey();
    let mut tx = solana_system_transaction::transfer(&keypair, &to, 42, Hash::default());
    tx.signatures[0] = sign_with_torsion_r(&keypair, &tx.message_data());
    tx
}

pub fn test_tx() -> Transaction {
    let keypair1 = Keypair::new();
    let pubkey1 = keypair1.pubkey();
    let zero = Hash::default();
    solana_system_transaction::transfer(&keypair1, &pubkey1, 42, zero)
}

pub fn test_multisig_tx() -> Transaction {
    let keypair0 = Keypair::new();
    let keypair1 = Keypair::new();
    let keypairs = vec![&keypair0, &keypair1];
    let lamports = 5;
    let blockhash = Hash::default();

    let transfer_instruction = SystemInstruction::Transfer { lamports };

    let program_ids = vec![system_program::id(), stake::id()];

    let instructions = vec![CompiledInstruction::new(
        3,
        &wincode::serialize(&transfer_instruction).unwrap(),
        vec![0, 1],
    )];

    Transaction::new_with_compiled_instructions(
        &keypairs,
        &[],
        blockhash,
        program_ids,
        instructions,
    )
}

pub fn new_test_vote_tx<R>(rng: &mut R) -> Transaction
where
    R: CryptoRng + RngCore,
{
    let mut slots: Vec<Slot> = std::iter::repeat_with(|| rng.random()).take(5).collect();
    slots.sort_unstable();
    slots.dedup();
    let switch_proof_hash = rng.random_bool(0.5).then(Hash::new_unique);
    let tower_sync = TowerSync::new_from_slots(slots, Hash::default(), None);
    vote_transaction::new_tower_sync_transaction(
        tower_sync,
        Hash::new_unique(), // blockhash
        &Keypair::new(),    // node_keypair
        &Keypair::new(),    // vote_keypair
        &Keypair::new(),    // authorized_voter_keypair
        switch_proof_hash,
    )
}

/// Trait that unifies building legacy vs v0 transactions
pub trait FromTestTx: Sized {
    fn from_test_tx(payer: &Keypair, blockhash: Hash, ixs: Vec<Instruction>) -> Self;
}

impl FromTestTx for Transaction {
    fn from_test_tx(payer: &Keypair, blockhash: Hash, ixs: Vec<Instruction>) -> Self {
        let msg = Message::new(&ixs, Some(&payer.pubkey()));
        Transaction::new(&[payer], msg, blockhash)
    }
}

impl FromTestTx for VersionedTransaction {
    fn from_test_tx(payer: &Keypair, _blockhash: Hash, ixs: Vec<Instruction>) -> Self {
        let msg_v0 =
            MessageV0::try_compile(&payer.pubkey(), &ixs, &[], Hash::new_unique()).unwrap();
        let versioned = VersionedMessage::V0(msg_v0);
        VersionedTransaction::try_new(versioned, &[payer]).unwrap()
    }
}
