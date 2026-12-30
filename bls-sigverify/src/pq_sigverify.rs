//! Reassemble and verify SIMD-0772 votes independently of BLS aggregation.
use {
    crate::{
        errors::SigVerifyVoteError, sig_verified_messages::SigVerifiedBatch,
        stats::SigVerifierStats,
    },
    agave_votor_messages::{
        consensus_message::Block,
        pq_finalization::{
            PQ_SIGNATURE_SIZE, PQ_VOTE_CHUNK_SIZE, PQ_VOTE_CHUNKS, PQ_VOTE_CONTEXT, PqVoteChunk,
            pq_vote_payload,
        },
    },
    crossbeam_channel::Sender,
    lru::LruCache,
    ml_dsa::{MlDsa44, Signature, VerifyingKey},
    rayon::{ThreadPool, prelude::*},
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::{Bank, MAX_ALPENGLOW_VOTE_ACCOUNTS},
        epoch_stakes::MlDsa44Pubkey,
    },
    std::{num::NonZeroUsize, sync::Arc},
};

struct PartialSignature {
    bytes: Box<[u8; PQ_SIGNATURE_SIZE]>,
    received: u8,
}

pub(super) struct PqVote {
    block: Block,
    vote_account: Pubkey,
    key: Arc<MlDsa44Pubkey>,
    signature: Box<[u8; PQ_SIGNATURE_SIZE]>,
}

impl PqVote {
    fn verify(&self) -> bool {
        let Some(signature) = Signature::<MlDsa44>::decode(self.signature.as_ref().into()) else {
            return false;
        };
        let key = VerifyingKey::<MlDsa44>::decode(self.key.as_ref().into());
        key.verify_with_context(&pq_vote_payload(self.block), PQ_VOTE_CONTEXT, &signature)
    }
}

pub(super) struct PqVoteAssembler {
    // None marks a complete signature. Keeping the key suppresses duplicate work
    // without keeping the 2,420 signature bytes after verification.
    votes: LruCache<(Block, Pubkey), Option<PartialSignature>>,
}

impl Default for PqVoteAssembler {
    fn default() -> Self {
        // Eight full slots of traffic, at most ~37 MiB of signature data even
        // if peers continually send incomplete votes for different block IDs.
        const CAPACITY: usize = 8 * MAX_ALPENGLOW_VOTE_ACCOUNTS;
        Self {
            votes: LruCache::new(NonZeroUsize::new(CAPACITY).unwrap()),
        }
    }
}

impl PqVoteAssembler {
    pub(super) fn insert(
        &mut self,
        root_bank: &Bank,
        peer: &Pubkey,
        chunk: PqVoteChunk<'_>,
    ) -> Option<PqVote> {
        let block = chunk.block;
        // The block can already be rooted, even in a previous epoch. Resolve
        // the authenticated QUIC identity for every chunk in the vote's epoch.
        let (_, entry) = root_bank
            .get_rank_map(block.slot)?
            .get_ranked_entry_for_node(peer)?;
        let key = entry.ml_dsa_44_pubkey.as_ref()?;
        let vote_account = entry.vote_account_pubkey;
        let vote = self.votes.get_or_insert_mut((block, vote_account), || {
            Some(PartialSignature {
                bytes: Box::new([0; PQ_SIGNATURE_SIZE]),
                received: 0,
            })
        });
        let partial = vote.as_mut()?;
        let bit = 1 << chunk.chunk_index;
        if partial.received & bit != 0 {
            return None;
        }
        // The wire decoder has already checked the exact size for this index.
        partial
            .bytes
            .chunks_mut(PQ_VOTE_CHUNK_SIZE)
            .nth(usize::from(chunk.chunk_index))?
            .copy_from_slice(chunk.signature_chunk);
        partial.received |= bit;
        if partial.received.count_ones() as usize != PQ_VOTE_CHUNKS {
            return None;
        }
        Some(PqVote {
            block,
            vote_account,
            key: key.clone(),
            signature: vote.take()?.bytes,
        })
    }

    pub(super) fn verify_and_send(
        &mut self,
        votes: Vec<PqVote>,
        thread_pool: &ThreadPool,
        channel: &Sender<SigVerifiedBatch>,
        stats: &mut SigVerifierStats,
    ) -> Result<(), SigVerifyVoteError> {
        if votes.is_empty() {
            return Ok(());
        }
        let results = thread_pool.install(|| {
            votes
                .into_par_iter()
                .map(|vote| ((vote.block, vote.vote_account), vote.verify()))
                .collect::<Vec<_>>()
        });
        let mut verified = Vec::new();
        for (id, valid) in results {
            if valid {
                verified.push(id);
            } else {
                stats.num_invalid_pq_votes += 1;
                // An invalid signature must not suppress a later valid vote.
                self.votes.pop(&id);
            }
        }
        if !verified.is_empty() {
            stats.num_verified_pq_votes += verified.len() as u64;
            channel
                .send(SigVerifiedBatch::PqVotes(verified))
                .map_err(|_| SigVerifyVoteError::ChannelDisconnected("channel_to_pool"))?;
        }
        Ok(())
    }
}
