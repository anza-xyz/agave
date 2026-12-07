//! Caches the finalized chain between the root and the latest finalized block, to decide which
//! blocks finality excludes.

use {
    agave_votor_messages::consensus_message::{Block, BlockId},
    log::{error, warn},
    smallvec::SmallVec,
    solana_clock::Slot,
    solana_ledger::blockstore::Blockstore,
    solana_runtime::{bank::Bank, bank_forks::BankForks},
    std::{
        collections::{BTreeMap, BTreeSet, btree_map::Entry},
        sync::RwLock,
        time::Instant,
    },
};

/// The chain of blocks from the latest finalized block down to the root.
///
/// All finalized blocks are on one chain, which ends at the latest one. The chain is discovered by
/// following parent links down from every finalized block: from the frozen bank of a chain block
/// if there is one, and from blockstore otherwise. Each link is read once. Ancestry that
/// blockstore doesn't have yet proves nothing: discovery stops there and resumes on a later
/// update, once turbine or repair has supplied it. Older finalized blocks are chain blocks too, so
/// links below them can be discovered while the ancestry of newer ones is still missing.
#[derive(Default)]
pub(crate) struct FinalizedChain {
    root: Slot,
    latest_finalized_block: Option<LatestFinalizedBlock>,
    /// Blocks known to be on the chain, above the root.
    links: BTreeMap<Slot, ChainBlock>,
    /// The slots of the chain blocks whose parent is still unknown, where discovery resumes.
    unresolved_links: BTreeSet<Slot>,
}

struct LatestFinalizedBlock {
    block: Block,
    /// When replay was told that the block is finalized.
    finalized_at: Instant,
}

struct ChainBlock {
    block_id: BlockId,
    /// The slot of the block's parent, once known.
    parent_slot: Option<Slot>,
}

impl FinalizedChain {
    /// Prunes the chain at `root`, adds the `finalized` blocks to it, switches to the newest of
    /// them if it is newer than the latest finalized block, and discovers as many links as
    /// available.
    ///
    /// Returns whether the set of excluded blocks may have grown.
    pub(crate) fn update(
        &mut self,
        finalized: impl IntoIterator<Item = (Block, Instant)>,
        blockstore: &Blockstore,
        bank_forks: &RwLock<BankForks>,
        root: Slot,
    ) -> bool {
        if root > self.root {
            self.root = root;
            self.links = self.links.split_off(&(root + 1));
            self.unresolved_links = self.unresolved_links.split_off(&(root + 1));
            if self
                .latest_finalized_block
                .as_ref()
                .is_some_and(|latest| latest.block.slot <= root)
            {
                self.latest_finalized_block = None;
            }
        }

        let mut changed = false;
        for (block, finalized_at) in finalized {
            if block.slot <= root {
                continue;
            }
            if self
                .latest_finalized_block
                .as_ref()
                .is_none_or(|latest| block.slot > latest.block.slot)
            {
                self.latest_finalized_block = Some(LatestFinalizedBlock {
                    block,
                    finalized_at,
                });
                changed = true;
            }
            if self
                .links
                .get(&block.slot)
                .is_some_and(|known| known.block_id != block.block_id)
            {
                error!("Finalized {block:?} conflicts with the known finalized chain");
                self.links.clear();
                self.unresolved_links.clear();
            }
            if let Entry::Vacant(entry) = self.links.entry(block.slot) {
                entry.insert(ChainBlock {
                    block_id: block.block_id,
                    parent_slot: None,
                });
                self.unresolved_links.insert(block.slot);
            }
        }

        let unresolved_links: SmallVec<[Slot; 4]> = self.unresolved_links.iter().copied().collect();
        for slot in unresolved_links {
            changed |= self.discover_links(slot, blockstore, bank_forks);
        }
        changed
    }

    /// Highest finalized slot above the root, even if its ancestry is still unknown.
    pub(crate) fn highest_finalized_slot(&self) -> Option<Slot> {
        self.latest_finalized_block
            .as_ref()
            .map(|latest| latest.block.slot)
    }

    /// When replay was told that the latest finalized block is finalized.
    pub(crate) fn finalized_at(&self) -> Option<Instant> {
        self.latest_finalized_block
            .as_ref()
            .map(|latest| latest.finalized_at)
    }

    /// Returns whether finality proves that a block in `slot` whose parent is `parent` is not on
    /// the finalized chain, nor a descendant of the latest finalized block.
    ///
    /// Returns false when it can't be decided yet, because links are missing.
    pub(crate) fn excludes(&self, slot: Slot, parent: &Bank) -> bool {
        let Some(latest_finalized) = &self.latest_finalized_block else {
            return false;
        };
        if slot <= self.root {
            return false;
        }

        // Case: the block is newer than the latest finalized block. It is excluded if it doesn't
        // descend from it.
        if slot > latest_finalized.block.slot {
            return descends_from(parent, latest_finalized.block) == Some(false);
        }

        // Case: a chain block is in the same slot. The block is that chain block only if it has
        // the same parent.
        if let Some(chain_block) = self.links.get(&slot) {
            let Some(chain_parent_slot) = chain_block.parent_slot else {
                return false;
            };
            if parent.slot() != chain_parent_slot {
                return true;
            }
            return self
                .links
                .get(&chain_parent_slot)
                .is_some_and(|chain_parent| {
                    parent
                        .block_id()
                        .is_some_and(|block_id| block_id != chain_parent.block_id)
                });
        }

        // Case: the slot is between chain blocks. It is excluded if the parent link of the next
        // chain block crosses it.
        self.links
            .range(slot + 1..)
            .next()
            .and_then(|(_, chain_block)| chain_block.parent_slot)
            .is_some_and(|parent_slot| parent_slot < slot)
    }

    /// Follows parent links down from the chain block in `slot`, until a link is missing, or the
    /// root or a known chain block is reached. Returns whether a link was discovered.
    fn discover_links(
        &mut self,
        mut slot: Slot,
        blockstore: &Blockstore,
        bank_forks: &RwLock<BankForks>,
    ) -> bool {
        let mut discovered = false;
        loop {
            let block = Block {
                slot,
                block_id: self.links[&slot].block_id,
            };
            let Some((parent_slot, parent_block_id)) = parent_of(block, blockstore, bank_forks)
            else {
                return discovered;
            };
            if parent_slot >= slot {
                return discovered;
            }
            if parent_slot > self.root && parent_block_id.is_none() {
                return discovered;
            }
            self.links.get_mut(&slot).unwrap().parent_slot = Some(parent_slot);
            self.unresolved_links.remove(&slot);
            discovered = true;
            if parent_slot <= self.root {
                return discovered;
            }
            let parent_block_id = parent_block_id.unwrap();
            match self.links.entry(parent_slot) {
                Entry::Occupied(entry) => {
                    if entry.get().block_id != parent_block_id {
                        error!(
                            "Parent of finalized {block:?} conflicts with the known finalized \
                             chain"
                        );
                    }
                    return discovered;
                }
                Entry::Vacant(entry) => {
                    entry.insert(ChainBlock {
                        block_id: parent_block_id,
                        parent_slot: None,
                    });
                    self.unresolved_links.insert(parent_slot);
                }
            }
            slot = parent_slot;
        }
    }
}

/// Returns the slot and block ID of `block`'s parent, if known.
///
/// The parent's block ID may be unknown when it is taken from a frozen bank whose parent is the
/// genesis bank.
fn parent_of(
    block: Block,
    blockstore: &Blockstore,
    bank_forks: &RwLock<BankForks>,
) -> Option<(Slot, Option<BlockId>)> {
    let bank = bank_forks.read().unwrap().get(block.slot);
    if let Some(bank) = bank
        && bank.is_frozen()
        && bank.block_id() == Some(block.block_id)
    {
        return Some((bank.parent_slot(), bank.parent_block_id()));
    }
    // Follow block IDs so alternate blocks in the same slots cannot supply links.
    match blockstore.get_slot_meta_for_block_id(block.slot, block.block_id.to_hash()) {
        Ok(Some((meta, _))) => meta
            .parent_slot
            .map(|parent_slot| (parent_slot, Some(meta.parent_block_id))),
        Ok(None) => None,
        Err(err) => {
            warn!("Unable to read ancestry of finalized {block:?}: {err}");
            None
        }
    }
}

/// Returns whether `bank` is `block` or descends from it, or `None` if unknown.
fn descends_from(bank: &Bank, block: Block) -> Option<bool> {
    let is_block = |bank: &Bank| {
        if bank.slot() < block.slot {
            Some(false)
        } else {
            bank.block_id().map(|block_id| block_id == block.block_id)
        }
    };
    if bank.slot() <= block.slot {
        return is_block(bank);
    }
    let mut ancestor = bank.parent()?;
    while ancestor.slot() > block.slot {
        ancestor = ancestor.parent()?;
    }
    is_block(&ancestor)
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        solana_leader_schedule::SlotLeader,
        solana_ledger::{
            blockstore::SlotMeta, blockstore_meta::BlockLocation, get_tmp_ledger_path_auto_delete,
        },
        solana_runtime::genesis_utils::create_genesis_config,
        std::sync::Arc,
    };

    pub(crate) fn store_parent(blockstore: &Blockstore, block: Block, parent: Block) {
        blockstore
            .put_meta(
                block.slot,
                &SlotMeta {
                    slot: block.slot,
                    parent_slot: Some(parent.slot),
                    parent_block_id: parent.block_id,
                    ..SlotMeta::default()
                },
            )
            .unwrap();
        blockstore
            .set_double_merkle_root(
                block.slot,
                BlockLocation::Original,
                block.block_id.to_hash(),
            )
            .unwrap();
    }

    fn child(parent: &Arc<Bank>, block: Block) -> Arc<Bank> {
        let bank = Bank::new_from_parent(parent.clone(), SlotLeader::default(), block.slot);
        bank.set_block_id(Some(block.block_id));
        Arc::new(bank)
    }

    struct TestContext {
        blockstore: Blockstore,
        bank_forks: Arc<RwLock<BankForks>>,
        bank0: Arc<Bank>,
        chain: FinalizedChain,
        _ledger_path: tempfile::TempDir,
    }

    impl TestContext {
        fn new() -> Self {
            let ledger_path = get_tmp_ledger_path_auto_delete!();
            let blockstore = Blockstore::open(ledger_path.path()).unwrap();
            let genesis = create_genesis_config(10_000);
            let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
            let bank0 = bank_forks.read().unwrap().root_bank();
            Self {
                blockstore,
                bank_forks,
                bank0,
                chain: FinalizedChain::default(),
                _ledger_path: ledger_path,
            }
        }

        fn update(&mut self, finalized: impl IntoIterator<Item = Block>, root: Slot) -> bool {
            let changed = self.chain.update(
                finalized.into_iter().map(|block| (block, Instant::now())),
                &self.blockstore,
                &self.bank_forks,
                root,
            );
            let unresolved_links: BTreeSet<Slot> = self
                .chain
                .links
                .iter()
                .filter(|(_, block)| block.parent_slot.is_none())
                .map(|(slot, _)| *slot)
                .collect();
            assert_eq!(self.chain.unresolved_links, unresolved_links);
            changed
        }
    }

    #[test]
    fn test_finalized_chain_excludes_blocks_off_the_chain_below_latest() {
        let mut ctx = TestContext::new();
        let block0 = Block {
            slot: 0,
            block_id: BlockId::default(),
        };
        let block2 = Block::new_unique(2);
        let block6 = Block::new_unique(6);
        let bank0 = ctx.bank0.clone();
        let bank1 = child(&bank0, Block::new_unique(1));
        let bank2 = child(&bank0, block2);
        let bank2_alternate = child(&bank0, Block::new_unique(2));

        // Without ancestry, nothing is excluded.
        assert!(ctx.update(Some(block6), 0));
        assert!(!ctx.chain.excludes(3, &bank0));

        // The link from 6 to 2 excludes slots 3 to 5. Slot metadata for another block in slot 2
        // must not be used as a link.
        store_parent(&ctx.blockstore, block6, block2);
        store_parent(&ctx.blockstore, Block::new_unique(2), block0);
        assert!(ctx.update(None, 0));
        assert!(ctx.chain.excludes(3, &bank0));
        assert!(ctx.chain.excludes(5, &bank2));
        assert!(!ctx.chain.excludes(1, &bank0));
        assert!(!ctx.chain.excludes(2, &bank0));
        assert!(!ctx.update(None, 0));

        // The link from 2 to the root excludes slot 1, and blocks in slot 2 with another parent.
        store_parent(&ctx.blockstore, block2, block0);
        assert!(ctx.update(None, 0));
        assert!(ctx.chain.excludes(1, &bank0));
        assert!(!ctx.chain.excludes(2, &bank0));
        assert!(ctx.chain.excludes(2, &bank1));
        // Only the chain's block in slot 2 can be the parent of the chain's block in slot 6.
        assert!(!ctx.chain.excludes(6, &bank2));
        assert!(ctx.chain.excludes(6, &bank2_alternate));
        assert!(ctx.chain.excludes(6, &bank1));
    }

    #[test]
    fn test_finalized_chain_excludes_blocks_not_descending_from_latest() {
        let mut ctx = TestContext::new();
        let block2 = Block::new_unique(2);
        let bank0 = ctx.bank0.clone();
        let bank1 = child(&bank0, Block::new_unique(1));
        let bank2 = child(&bank0, block2);
        let bank3 = child(&bank2, Block::new_unique(3));
        let bank2_alternate = child(&bank0, Block::new_unique(2));
        let bank2_unknown = Arc::new(Bank::new_from_parent(
            bank0.clone(),
            SlotLeader::default(),
            2,
        ));

        // No ancestry is needed above the latest finalized block.
        assert!(ctx.update(Some(block2), 0));
        assert!(!ctx.chain.excludes(3, &bank2));
        assert!(!ctx.chain.excludes(4, &bank3));
        assert!(ctx.chain.excludes(3, &bank2_alternate));
        assert!(ctx.chain.excludes(3, &bank1));
        assert!(ctx.chain.excludes(4, &bank0));
        // A parent without a block ID can't be decided.
        assert!(!ctx.chain.excludes(3, &bank2_unknown));

        // An older finalized block doesn't replace the latest one.
        assert!(!ctx.update(Some(Block::new_unique(1)), 0));
        assert!(!ctx.chain.excludes(3, &bank2));
        assert!(ctx.chain.excludes(3, &bank1));

        // Once the latest finalized block is rooted, nothing is excluded.
        assert!(!ctx.update(None, 2));
        assert!(!ctx.chain.excludes(3, &bank1));
    }

    #[test]
    fn test_finalized_chain_keeps_links_and_reads_frozen_banks() {
        let mut ctx = TestContext::new();
        let block2 = Block::new_unique(2);
        let block4 = Block::new_unique(4);
        let block8 = Block::new_unique(8);

        // The link from 2 to the root comes from its frozen bank, not blockstore.
        let bank2 = Bank::new_from_parent(ctx.bank0.clone(), SlotLeader::default(), 2);
        bank2.set_block_id(Some(block2.block_id));
        bank2.freeze();
        ctx.bank_forks.write().unwrap().insert(bank2);
        store_parent(&ctx.blockstore, block4, block2);
        assert!(ctx.update(Some(block4), 0));
        assert!(ctx.chain.excludes(1, &ctx.bank0));
        assert!(ctx.chain.excludes(3, &ctx.bank0));

        // A newer finalized block keeps the known links. Its own link is missing for now.
        assert!(ctx.update(Some(block8), 0));
        assert!(ctx.chain.excludes(1, &ctx.bank0));
        assert!(!ctx.chain.excludes(5, &ctx.bank0));
        store_parent(&ctx.blockstore, block8, block4);
        assert!(ctx.update(None, 0));
        assert!(ctx.chain.excludes(5, &ctx.bank0));
    }

    #[test]
    fn test_finalized_chain_discovers_links_below_older_finalized_blocks() {
        let mut ctx = TestContext::new();
        let block0 = Block {
            slot: 0,
            block_id: BlockId::default(),
        };
        let [block2, block4, block6, block8, block10] = [2, 4, 6, 8, 10].map(Block::new_unique);
        let bank0 = ctx.bank0.clone();
        store_parent(&ctx.blockstore, block8, block6);
        store_parent(&ctx.blockstore, block6, block4);

        // Blocks 6, 8 and 10 are finalized together, but block 10's ancestry is missing. The links
        // below block 8 still exclude slots 5 and 7, while slot 9 can't be decided yet.
        assert!(ctx.update([block6, block8, block10], 0));
        assert!(ctx.chain.excludes(5, &bank0));
        assert!(ctx.chain.excludes(7, &bank0));
        assert!(!ctx.chain.excludes(9, &bank0));
        assert!(!ctx.chain.excludes(3, &bank0));

        // An older finalized block reported later also supplies links.
        store_parent(&ctx.blockstore, block2, block0);
        assert!(ctx.update(Some(block2), 0));
        assert!(ctx.chain.excludes(1, &bank0));
        assert!(!ctx.chain.excludes(3, &bank0));

        // The remaining links connect the segments.
        store_parent(&ctx.blockstore, block4, block2);
        store_parent(&ctx.blockstore, block10, block8);
        assert!(ctx.update(None, 0));
        assert!(ctx.chain.excludes(3, &bank0));
        assert!(ctx.chain.excludes(9, &bank0));
    }
}
