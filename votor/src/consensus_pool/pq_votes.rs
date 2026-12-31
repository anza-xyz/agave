//! Verified SIMD-0772 votes never contribute to Alpenglow certificates.
use {
    agave_votor_messages::{
        consensus_message::Block,
        fraction::Fraction,
        stake::{NonZeroStake, Stake},
    },
    bitvec::vec::BitVec,
    lru::LruCache,
    solana_clock::Epoch,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::{Bank, MAX_ALPENGLOW_VOTE_ACCOUNTS},
        epoch_stakes::VersionedEpochStakes,
    },
    std::{collections::VecDeque, num::NonZeroUsize},
};

const THRESHOLD: Fraction = Fraction::from_percentage(60);

#[derive(Default)]
struct Tally {
    // Ranks are only used for deduplication within E. Vote account addresses,
    // not ranks, identities or signing keys, link the two sets.
    signers: BitVec,
    stake: [Stake; 2],
    complete: bool,
}

impl Tally {
    fn add(
        &mut self,
        account: &Pubkey,
        current: &VersionedEpochStakes,
        next: &VersionedEpochStakes,
    ) -> bool {
        if self.complete {
            return false;
        }
        let ranks = current.bls_pubkey_to_rank_map();
        let Some(&rank) = ranks.get_rank_for_vote_pubkey(account) else {
            return false;
        };
        if self.signers.is_empty() {
            self.signers.resize(ranks.len(), false);
        }
        if self.signers.replace(usize::from(rank), true) {
            return false;
        }
        let next_stake = next.vote_account_stake(account);
        if next_stake == 0 {
            return false;
        }
        self.stake[0].increment(Stake(current.vote_account_stake(account)));
        self.stake[1].increment(Stake(next_stake));
        self.complete = [current, next]
            .into_iter()
            .zip(self.stake)
            .all(|(set, signed)| {
                // Include *all* admitted stake in each denominator, even accounts
                // which appear in only one set. Fraction compares in u128.
                NonZeroStake::new(set.total_stake())
                    .is_some_and(|total| total.fraction(signed) >= THRESHOLD)
            });
        self.complete
    }
}

pub(super) struct PqVotes {
    tallies: LruCache<Block, Tally>,
    // At the epoch boundary a peer can finalize before our root has E+1.
    waiting: VecDeque<(Block, Pubkey)>,
    epoch: Epoch,
    proofs: Vec<Block>,
}

impl PqVotes {
    pub(super) fn new(epoch: Epoch) -> Self {
        Self {
            // Bound partial proofs even if a signer votes for many block IDs.
            tallies: LruCache::new(NonZeroUsize::new(1024).unwrap()),
            waiting: VecDeque::new(),
            epoch,
            proofs: Vec::new(),
        }
    }

    pub(super) fn add(&mut self, root: &Bank, block: Block, account: Pubkey) {
        if root
            .pq_finalization_activation_slot()
            .is_none_or(|slot| block.slot < slot)
        {
            return;
        }
        let epoch = root.epoch_schedule().get_epoch(block.slot);
        let Some(current) = root.epoch_stakes(epoch) else {
            return;
        };
        let Some(next) = root.epoch_stakes(epoch.saturating_add(1)) else {
            if epoch > root.epoch() {
                if self.waiting.len() >= 8 * MAX_ALPENGLOW_VOTE_ACCOUNTS {
                    self.waiting.pop_front();
                }
                self.waiting.push_back((block, account));
            }
            return;
        };
        if self
            .tallies
            .get_or_insert_mut(block, Tally::default)
            .add(&account, current, next)
        {
            self.proofs.push(block);
        }
    }

    pub(super) fn take_proofs(&mut self, root: &Bank) -> Vec<Block> {
        if root.epoch() != self.epoch {
            self.epoch = root.epoch();
            for (block, account) in std::mem::take(&mut self.waiting) {
                self.add(root, block, account);
            }
        }
        std::mem::take(&mut self.proofs)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_runtime::{
            bank::SlotLeader,
            genesis_utils::{ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts},
        },
        solana_signer::Signer,
        std::sync::Arc,
    };

    fn bank(validators: &[ValidatorVoteKeypairs], stakes: Vec<u64>) -> Bank {
        let genesis = create_genesis_config_with_vote_accounts(1_000_000, validators, stakes);
        Bank::new_for_tests(&genesis.genesis_config)
    }

    #[test]
    fn test_pq_dual_quorum_uses_same_accounts_and_all_stake() {
        let validators = std::array::from_fn::<_, 4, _>(|_| ValidatorVoteKeypairs::new_rand());
        let [a, b, c, d] = validators.each_ref().map(|v| v.vote_keypair.pubkey());
        let current = bank(&validators[..3], vec![40, 59, 1]);
        let next = bank(&validators[1..], vec![60, 1, 39]);
        let first = current.epoch_stakes(0).unwrap();
        let second = next.epoch_stakes(0).unwrap();
        for (first, second) in [(first, second), (second, first)] {
            let mut tally = Tally::default();
            for signer in [a, d, b, b] {
                assert!(!tally.add(&signer, first, second));
            }
            // b has 59% in one epoch and 60% in the other. Neither a nor d
            // can carry it over the threshold as each is absent in one set.
            assert!(tally.add(&c, first, second));
            assert!(!tally.add(&c, first, second));
        }
    }

    #[test]
    fn test_pq_waits_for_both_epoch_records() {
        let validator = ValidatorVoteKeypairs::new_rand();
        let account = validator.vote_keypair.pubkey();
        let root = Arc::new(bank(&[validator], vec![100]));
        let mut pool = PqVotes::new(root.epoch());
        let slot = root.epoch_schedule().get_first_slot_in_epoch(1);
        let block = Block::new_unique(slot);
        pool.add(&root, block, account);
        assert!(pool.take_proofs(&root).is_empty());
        let next = Bank::new_from_parent(root, SlotLeader::new_unique(), slot);
        assert_eq!(pool.take_proofs(&next), [block]);
    }

    #[test]
    fn test_pq_proof_is_per_block_and_emitted_once() {
        let validators = [
            ValidatorVoteKeypairs::new_rand(),
            ValidatorVoteKeypairs::new_rand(),
        ];
        let [a, b] = validators.each_ref().map(|v| v.vote_keypair.pubkey());
        let root = bank(&validators, vec![50, 50]);
        let mut pool = PqVotes::new(root.epoch());
        let block = Block::new_unique(12);
        pool.add(&root, block, a);
        pool.add(&root, Block::new_unique(12), b);
        assert!(pool.take_proofs(&root).is_empty());
        pool.add(&root, block, b);
        assert_eq!(pool.take_proofs(&root), [block]);
        pool.add(&root, block, a);
        assert!(pool.take_proofs(&root).is_empty());
    }
}
