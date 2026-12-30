//! SIMD-0772 signing runs off the event loop so disk sync and ML-DSA signing
//! cannot delay Alpenglow votes or root advancement.
mod progress;

use {
    self::progress::{PqNotifier, Reporter},
    crate::{
        commitment::CommitmentAggregationData, common::nonblocking_send, voting_service::BLSOp,
    },
    agave_bls_sigverify::sig_verified_messages::SigVerifiedBatch,
    agave_votor_messages::{
        consensus_message::Block,
        pq_finalization::{PQ_SIGNATURE_SIZE, PQ_VOTE_CONTEXT, pq_vote_payload},
    },
    crossbeam_channel::{Receiver, Sender, bounded, never, select},
    ml_dsa::{Keypair as _, MlDsa44, SigningKey},
    solana_gossip::cluster_info::ClusterInfo,
    solana_ledger::blockstore::Blockstore,
    solana_pubkey::Pubkey,
    solana_rpc::optimistically_confirmed_bank_tracker::{
        BankNotificationSenderConfig, SlotNotificationSender,
    },
    solana_runtime::{bank::Bank, bank_forks::BankForks},
    std::{
        fs::{self, File},
        io::{self, Write},
        path::{Path, PathBuf},
        sync::{Arc, RwLock},
        thread::{Builder, JoinHandle},
        time::Duration,
    },
};

pub(crate) type FinalizedBankSender = Sender<(Block, Arc<Bank>)>;

/// This record follows the vote account across identity and ML-DSA key changes.
/// Missing history after activation is different from never having voted.
#[derive(Debug, PartialEq)]
enum SigningHistory {
    Fresh,
    Last(Block),
    Missing,
}

impl SigningHistory {
    fn load(path: &Path, can_initialize: bool) -> Self {
        match fs::read(path) {
            Ok(bytes) => match wincode::deserialize_exact(&bytes) {
                Ok(block) => Self::Last(block),
                Err(err) => {
                    error!("Invalid PQ signing history at {}: {err}", path.display());
                    Self::Missing
                }
            },
            Err(err) if can_initialize && err.kind() == io::ErrorKind::NotFound => Self::Fresh,
            Err(err) => {
                warn!(
                    "Cannot restore PQ signing history at {}: {err}",
                    path.display()
                );
                Self::Missing
            }
        }
    }

    fn can_vote(&self, block: Block, parent: impl Fn(Block) -> Option<Block>) -> bool {
        match self {
            Self::Fresh => true,
            Self::Missing => false,
            Self::Last(last) => block.slot > last.slot && descends_from(block, *last, parent),
        }
    }
}

/// Use block IDs at *every* hop. A matching slot alone is not sufficient
/// when the ledger contains more than one block at a slot.
fn descends_from(
    mut block: Block,
    ancestor: Block,
    parent: impl Fn(Block) -> Option<Block>,
) -> bool {
    while block.slot > ancestor.slot {
        let Some(next) = parent(block) else {
            return false;
        };
        if next.slot >= block.slot {
            return false;
        }
        block = next;
    }
    block == ancestor
}

fn parent_block(blockstore: &Blockstore, block: Block) -> Option<Block> {
    let (meta, _) = blockstore
        .get_slot_meta_for_block_id(block.slot, block.block_id.to_hash())
        .ok()??;
    Some(Block {
        slot: meta.parent_slot?,
        block_id: meta.parent_block_id,
    })
}

/// Sync the replacement and the directory entry before releasing a signature.
fn persist_block(path: &Path, block: Block) -> io::Result<()> {
    let tmp = path.with_extension("new");
    let mut file = File::create(&tmp)?;
    file.write_all(&pq_vote_payload(block))?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(path.parent().unwrap())?.sync_all()
}

pub(crate) struct PqVoter {
    vote_account: Pubkey,
    keys: Vec<Arc<SigningKey<MlDsa44>>>,
    history_path: PathBuf,
    history: SigningHistory,
}

impl PqVoter {
    pub(crate) fn new(
        vote_account: Pubkey,
        keys: Vec<Arc<SigningKey<MlDsa44>>>,
        ledger: &Path,
        root: &Bank,
    ) -> Self {
        let history_path = ledger.join(format!("pq-vote-{vote_account}.bin"));
        let can_initialize = root.slot() == 0
            || root
                .pq_finalization_activation_slot()
                .is_none_or(|slot| root.slot() < slot);
        let history = SigningHistory::load(&history_path, can_initialize);
        Self {
            vote_account,
            keys,
            history_path,
            history,
        }
    }

    fn sign(
        &mut self,
        bank: &Bank,
        block: Block,
        identity: Pubkey,
        parent: impl Fn(Block) -> Option<Block>,
    ) -> Option<Box<[u8; PQ_SIGNATURE_SIZE]>> {
        if block.slot < bank.pq_finalization_activation_slot()?
            || bank.slot() != block.slot
            || !bank.is_frozen()
            || bank.block_id() != Some(block.block_id)
            || !self.history.can_vote(block, parent)
        {
            return None;
        }
        let ranks = bank.get_rank_map(block.slot)?;
        let rank = ranks.get_rank_for_vote_pubkey(&self.vote_account)?;
        let entry = ranks.get_pubkey_stake_entry(usize::from(*rank))?;
        if identity != entry.node_pubkey || entry.vote_account_pubkey != self.vote_account {
            return None;
        }
        let expected = entry.ml_dsa_44_pubkey.as_deref()?;
        let Some(key) = self
            .keys
            .iter()
            .find(|key| key.verifying_key().encode().as_slice() == expected)
        else {
            warn!(
                "No PQ finalization key matches vote account {} for epoch {}",
                self.vote_account,
                bank.epoch()
            );
            return None;
        };
        if let Err(err) = persist_block(&self.history_path, block) {
            error!("Failed to persist PQ signing history for {block:?}: {err}");
            return None;
        }
        self.history = SigningHistory::Last(block);
        let signature = key
            .expanded_key()
            .sign_deterministic(&pq_vote_payload(block), PQ_VOTE_CONTEXT)
            .ok()?;
        Some(Box::new(signature.encode().into()))
    }
}

pub(crate) struct PqFinalizationService {
    pub(crate) voter: Option<PqVoter>,
    pub(crate) bank_forks: Arc<RwLock<BankForks>>,
    pub(crate) blockstore: Arc<Blockstore>,
    pub(crate) cluster_info: Arc<ClusterInfo>,
    pub(crate) bls_sender: Sender<BLSOp>,
    pub(crate) consensus_sender: Sender<SigVerifiedBatch>,
    pub(crate) commitment_sender: Sender<CommitmentAggregationData>,
    pub(crate) bank_notification_sender: Option<BankNotificationSenderConfig>,
    pub(crate) pq_slot_sender: Option<SlotNotificationSender>,
}

impl PqFinalizationService {
    pub(crate) fn start(self) -> (Option<FinalizedBankSender>, Sender<Block>, JoinHandle<()>) {
        let (tx, requests) = if self.voter.is_some() {
            let (tx, rx) = bounded(32);
            (Some(tx), rx)
        } else {
            (None, never())
        };
        let (proof_tx, proofs) = bounded(128);
        let handle = Builder::new()
            .name("solPqFinalize".into())
            .spawn(move || self.run(requests, proofs))
            .unwrap();
        (tx, proof_tx, handle)
    }

    fn run(mut self, requests: Receiver<(Block, Arc<Bank>)>, proofs: Receiver<Block>) {
        let mut reporter = Reporter::new(
            self.bank_forks.clone(),
            self.blockstore.clone(),
            self.commitment_sender.clone(),
            self.bank_notification_sender
                .take()
                .filter(|config| config.should_send_parents)
                .map(PqNotifier::Bank)
                .or_else(|| self.pq_slot_sender.take().map(PqNotifier::Slot)),
        );
        loop {
            if let Some(block) = reporter.advance(&self.cluster_info.id())
                && let Some(voter) = &mut self.voter
                && voter.history == SigningHistory::Missing
            {
                voter.history = SigningHistory::Last(block);
            }
            select! {
                recv(proofs) -> proof => {
                    let Ok(block) = proof else { break };
                    reporter.add_proof(block);
                }
                recv(requests) -> request => {
                    let Ok((block, bank)) = request else { break };
                    self.vote(block, &bank);
                }
                // A proof can precede local rooting, including at standstill.
                default(Duration::from_millis(50)) => {}
            }
        }
    }

    fn vote(&mut self, block: Block, bank: &Bank) {
        let Some(voter) = &mut self.voter else { return };
        let identity = self.cluster_info.id();
        let Some(signature) =
            voter.sign(bank, block, identity, |b| parent_block(&self.blockstore, b))
        else {
            return;
        };
        // The transport does not loop our own broadcasts back to us.
        let own = SigVerifiedBatch::PqVotes(vec![(block, voter.vote_account)]);
        let _ = nonblocking_send(
            &identity,
            &self.consensus_sender,
            own,
            "consensus_message_sender",
        );
        let op = BLSOp::PushPqVote { block, signature };
        let _ = nonblocking_send(&identity, &self.bls_sender, op, "bls_sender");
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        ml_dsa::Signature,
        solana_runtime::{
            bank::SlotLeader,
            genesis_utils::{
                ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts,
                create_test_ml_dsa_44_signing_key,
            },
        },
        solana_signer::Signer,
    };

    #[test]
    fn test_pq_history_requires_unbroken_block_ids() {
        let path = tempfile::tempdir().unwrap();
        let path = path.path().join("vote.bin");
        assert_eq!(SigningHistory::load(&path, true), SigningHistory::Fresh);
        let missing = SigningHistory::load(&path, false);
        let last = Block::new_unique(7);
        assert!(!missing.can_vote(last, |_| None));
        fs::write(&path, [0; 39]).unwrap();
        assert_eq!(SigningHistory::load(&path, true), SigningHistory::Missing);
        persist_block(&path, last).unwrap();
        let history = SigningHistory::load(&path, false);
        assert_eq!(history, SigningHistory::Last(last));
        let child = Block::new_unique(10);
        let grandchild = Block::new_unique(11);
        assert!(!history.can_vote(last, |_| None));
        assert!(!history.can_vote(child, |_| None));
        assert!(!history.can_vote(child, |_| Some(child)));
        assert!(!history.can_vote(child, |_| Some(Block::new_unique(last.slot))));
        assert!(history.can_vote(grandchild, |b| Some(if b == grandchild {
            child
        } else {
            last
        })));
    }

    #[test]
    fn test_pq_sign_only_replayed_block_with_registered_epoch_key() {
        let validator = ValidatorVoteKeypairs::new_rand();
        let identity = validator.node_keypair.pubkey();
        let account = validator.vote_keypair.pubkey();
        let config = create_genesis_config_with_vote_accounts(1_000_000, &[validator], vec![100]);
        let root = Arc::new(Bank::new_for_tests(&config.genesis_config));
        let dir = tempfile::tempdir().unwrap();
        let mut voter = PqVoter::new(
            account,
            vec![Arc::new(SigningKey::from_seed(&[42; 32].into()))],
            dir.path(),
            &root,
        );
        let bank = Bank::new_from_parent(root, SlotLeader::new_unique(), 1);
        let block = Block::new_unique(1);
        bank.set_block_id(Some(block.block_id));
        let key = Arc::new(create_test_ml_dsa_44_signing_key(&account));
        assert!(voter.sign(&bank, block, identity, |_| None).is_none());
        bank.freeze();
        assert!(voter.sign(&bank, block, identity, |_| None).is_none());
        voter.keys.push(key.clone());
        assert!(
            voter
                .sign(&bank, block, Pubkey::new_unique(), |_| None)
                .is_none()
        );
        assert!(
            voter
                .sign(&bank, Block::new_unique(1), identity, |_| None)
                .is_none()
        );
        let signature = voter.sign(&bank, block, identity, |_| None).unwrap();
        assert_eq!(
            SigningHistory::load(&voter.history_path, false),
            SigningHistory::Last(block)
        );
        let signature = Signature::<MlDsa44>::decode(signature.as_ref().into()).unwrap();
        assert!(key.verifying_key().verify_with_context(
            &pq_vote_payload(block),
            b"ALPENGLOW_PQF",
            &signature
        ));
        assert!(voter.sign(&bank, block, identity, |_| None).is_none());
    }
}
