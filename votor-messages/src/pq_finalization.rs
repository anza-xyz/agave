//! SIMD-0772 finalization votes. Version 2 datagrams carry raw signature
//! fragments, not a version 1 vote or certificate with a new discriminant.
use {
    crate::consensus_message::Block, solana_hash::Hash,
    solana_vote_interface::state::ML_DSA_44_SIGNATURE_SIZE,
};

/// Consensus envelope version for a PQ vote chunk.
pub const PQ_VOTE_VERSION: u8 = 2;
/// Domain separator passed to pure ML-DSA-44.
pub const PQ_VOTE_CONTEXT: &[u8] = b"ALPENGLOW_PQF";
/// Number of bytes in a complete signature.
pub const PQ_SIGNATURE_SIZE: usize = ML_DSA_44_SIGNATURE_SIZE;
/// Size of each fragment except for the shorter last one.
pub const PQ_VOTE_CHUNK_SIZE: usize = 1080;
/// Number of datagrams per vote.
pub const PQ_VOTE_CHUNKS: usize = PQ_SIGNATURE_SIZE.div_ceil(PQ_VOTE_CHUNK_SIZE);
const HEADER_SIZE: usize = 44;

/// The signed message excludes the shred version and the chunk index.
pub fn pq_vote_payload(block: Block) -> [u8; 40] {
    let mut payload = [0; 40];
    payload[..8].copy_from_slice(&block.slot.to_le_bytes());
    payload[8..].copy_from_slice(block.block_id.as_bytes());
    payload
}

/// Encode the three QUIC datagrams without length prefixes or padding.
pub fn pq_vote_datagrams(
    block: Block,
    shred_version: u16,
    signature: &[u8; PQ_SIGNATURE_SIZE],
) -> [Vec<u8>; PQ_VOTE_CHUNKS] {
    let payload = pq_vote_payload(block);
    let mut chunks = signature.chunks(PQ_VOTE_CHUNK_SIZE);
    std::array::from_fn(|index| {
        let chunk = chunks.next().unwrap();
        let mut packet = Vec::with_capacity(HEADER_SIZE.saturating_add(chunk.len()));
        packet.extend_from_slice(&[PQ_VOTE_VERSION, index as u8]);
        packet.extend_from_slice(&shred_version.to_le_bytes());
        packet.extend_from_slice(&payload);
        packet.extend_from_slice(chunk);
        packet
    })
}

/// One structurally valid, unauthenticated fragment from a QUIC peer.
#[derive(Debug)]
pub struct PqVoteChunk<'a> {
    /// The block the peer claims to have finalized.
    pub block: Block,
    /// Zero-based position within the signature.
    pub chunk_index: u8,
    /// The exact range of signature bytes for this index.
    pub signature_chunk: &'a [u8],
}

impl<'a> PqVoteChunk<'a> {
    /// Check the complete envelope, including exact size, before reassembly.
    pub fn deserialize(packet: &'a [u8], expected_shred_version: u16) -> Option<Self> {
        let (header, signature_chunk) = packet.split_at_checked(HEADER_SIZE)?;
        let chunk_index = header[1];
        if header[0] != PQ_VOTE_VERSION
            || header[2..4] != expected_shred_version.to_le_bytes()
            || usize::from(chunk_index) >= PQ_VOTE_CHUNKS
        {
            return None;
        }
        let offset = usize::from(chunk_index) * PQ_VOTE_CHUNK_SIZE;
        if signature_chunk.len() != PQ_VOTE_CHUNK_SIZE.min(PQ_SIGNATURE_SIZE.checked_sub(offset)?) {
            return None;
        }
        Some(Self {
            block: Block {
                slot: u64::from_le_bytes(header[4..12].try_into().ok()?),
                block_id: Hash::new_from_array(header[12..].try_into().ok()?).into(),
            },
            chunk_index,
            signature_chunk,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pq_vote_wire_format() {
        let block = Block {
            slot: 0x0807060504030201,
            block_id: Hash::new_from_array([42; 32]).into(),
        };
        let signature = std::array::from_fn(|i| i as u8);
        let packets = pq_vote_datagrams(block, 0x1234, &signature);
        assert_eq!(packets.each_ref().map(Vec::len), [1124, 1124, 304]);
        let mut reassembled = Vec::new();
        for (index, mut packet) in packets.into_iter().enumerate() {
            assert_eq!(&packet[..4], &[2, index as u8, 0x34, 0x12]);
            assert_eq!(&packet[4..12], &[1, 2, 3, 4, 5, 6, 7, 8]);
            assert_eq!(&packet[12..44], &[42; 32]);
            let chunk = PqVoteChunk::deserialize(&packet, 0x1234).unwrap();
            assert_eq!(chunk.block, block);
            assert_eq!(usize::from(chunk.chunk_index), index);
            reassembled.extend_from_slice(chunk.signature_chunk);
            assert!(PqVoteChunk::deserialize(&packet, 1).is_none());
            for len in 0..packet.len() {
                assert!(PqVoteChunk::deserialize(&packet[..len], 0x1234).is_none());
            }
            packet.push(0);
            assert!(PqVoteChunk::deserialize(&packet, 0x1234).is_none());
            packet.pop();
            packet[0] = 1;
            assert!(PqVoteChunk::deserialize(&packet, 0x1234).is_none());
            packet[0] = 2;
            packet[1] = 3;
            assert!(PqVoteChunk::deserialize(&packet, 0x1234).is_none());
        }
        assert_eq!(signature.as_slice(), reassembled);
    }
}
