//! The batch-local program cache.
//!
//! Entries are inserted into this cache while a transaction batch is loaded
//! and executed. They are either extracted from the global [ProgramCache] or
//! minted on the fly by the execution pipeline.
//!
//! This cache does no eviction, and eviction from the global cache doesn't
//! affect it. Entries extracted from the global cache share their usage
//! statistics with it through an `Arc`.
//!
//! Entries minted by the execution pipeline, such as deployments or closed
//! programs, are stored only in this cache and are dropped with it. This cache
//! is dropped once the transaction batch finishes executing.
//!
//! [ProgramCache]: crate::program_cache::global::ProgramCache

pub use entry::{TxBatchCacheEntry, TxBatchCacheEntryType};
use {solana_clock::Slot, solana_pubkey::Pubkey, std::collections::HashMap};

mod entry;

/// The batch-local program cache.
#[derive(Clone, Debug, Default)]
pub struct ProgramCacheForTxBatch {
    /// K: The program ID
    /// V: A cached program entry valid only for the batch
    entries: HashMap<Pubkey, TxBatchCacheEntry>,
    /// Program entries modified during the transaction batch.
    ///
    /// These are buffered separately in case a transaction fails, but one of
    /// its earlier instructions has modified a program.
    ///
    /// It is folded into the primary index after the transaction is confirmed
    /// to succeed.
    modified_entries: HashMap<Pubkey, TxBatchCacheEntry>,
    /// The slot of this cache's corresponding transaction batch.
    slot: Slot,
    /// Whether any programs were merged into the primary index.
    merged_modified: bool,
}

impl ProgramCacheForTxBatch {
    pub fn new(slot: Slot) -> Self {
        Self {
            entries: HashMap::new(),
            modified_entries: HashMap::new(),
            slot,
            merged_modified: false,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn slot(&self) -> Slot {
        self.slot
    }

    pub fn merged_modified(&self) -> bool {
        self.merged_modified
    }

    /// Refill the cache with a single entry. It's typically called during transaction loading, and
    /// transaction processing (for program management instructions).
    /// It replaces the existing entry (if any) with the provided entry.
    pub fn replenish(&mut self, key: Pubkey, entry: TxBatchCacheEntry) {
        self.entries.insert(key, entry);
    }

    /// Store an entry in `modified_entries` for a program modified during the
    /// transaction batch.
    pub fn store_modified_entry(&mut self, key: Pubkey, entry: TxBatchCacheEntry) {
        self.modified_entries.insert(key, entry);
    }

    /// Drain the program cache's modified entries, returning the owned
    /// collection.
    pub fn drain_modified_entries(&mut self) -> HashMap<Pubkey, TxBatchCacheEntry> {
        std::mem::take(&mut self.modified_entries)
    }

    pub fn find(&self, key: &Pubkey) -> Option<TxBatchCacheEntry> {
        // First lookup the cache of the programs modified by the current
        // transaction. If not found, lookup the cache of the programs that
        // are loaded for the transaction batch.
        self.modified_entries
            .get(key)
            .or_else(|| self.entries.get(key))
            .cloned()
            .map(|mut entry| {
                if entry.is_implicit_delay_visibility_tombstone(self.slot) {
                    // Found a program entry on the current fork, but it's not effective
                    // yet. It indicates that the program has delayed visibility. Return
                    // the tombstone to reflect that.
                    entry.program = TxBatchCacheEntryType::DelayVisibility;
                }
                entry
            })
    }

    /// Merge the provided entries into the primary index.
    pub fn merge(&mut self, entries: &HashMap<Pubkey, TxBatchCacheEntry>) {
        entries.iter().for_each(|(key, entry)| {
            self.merged_modified = true;
            self.replenish(*key, entry.clone());
        })
    }

    /// Remove an entry from the `entries` list.
    /// Note: DOES NOT remove modified entries!
    pub fn remove_entry(&mut self, key: &Pubkey) {
        self.entries.remove(key);
    }
}

#[cfg(any(test, feature = "dev-context-only-utils"))]
impl ProgramCacheForTxBatch {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up `entries` directly, without the delay visibility rewrite
    /// `find` performs, so a test can see the entry as it was stored.
    pub fn get_entry_for_tests(&self, key: &Pubkey) -> Option<&TxBatchCacheEntry> {
        self.entries.get(key)
    }

    pub fn set_slot_for_tests(&mut self, slot: Slot) {
        self.slot = slot;
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*, crate::program_cache::owner::ProgramCacheEntryOwner,
        solana_svm_type_overrides::sync::Arc,
    };

    const BATCH_SLOT: Slot = 10;

    fn new_unloaded(deployment_slot: Slot) -> TxBatchCacheEntry {
        TxBatchCacheEntry::new_unloaded(deployment_slot, ProgramCacheEntryOwner::LoaderV3)
    }

    fn new_closed(closed_slot: Slot) -> TxBatchCacheEntry {
        TxBatchCacheEntry::new_closed_tombstone(closed_slot, ProgramCacheEntryOwner::LoaderV3)
    }

    #[test]
    fn test_find() {
        let mut cache = ProgramCacheForTxBatch::new(BATCH_SLOT);

        // Not in either index.
        assert!(cache.find(&Pubkey::new_unique()).is_none());

        // In the primary index only.
        {
            let key = Pubkey::new_unique();
            cache.replenish(key, new_closed(5));

            let found = cache.find(&key).unwrap();
            assert!(matches!(found.program, TxBatchCacheEntryType::Closed));
            assert_eq!(found.deployment_slot, 5);
        }

        // In the modified index only.
        {
            let key = Pubkey::new_unique();
            cache.store_modified_entry(key, new_closed(6));

            let found = cache.find(&key).unwrap();
            assert!(matches!(found.program, TxBatchCacheEntryType::Closed));
            assert_eq!(found.deployment_slot, 6);
        }

        // In both indices, the modified entry shadows the primary entry.
        {
            let key = Pubkey::new_unique();
            cache.replenish(key, new_closed(5));
            cache.store_modified_entry(key, new_closed(6));

            assert_eq!(cache.find(&key).unwrap().deployment_slot, 6);
        }
    }

    #[test]
    fn test_find_delay_visibility() {
        let mut cache = ProgramCacheForTxBatch::new(BATCH_SLOT);

        // Deployed in the batch slot, so not yet effective. The entry is
        // served as a delay visibility tombstone, but stored as is.
        let deployed = Pubkey::new_unique();
        let entry = new_unloaded(BATCH_SLOT);
        let stats = Arc::clone(&entry.stats);
        cache.replenish(deployed, entry);

        let found = cache.find(&deployed).unwrap();
        assert!(matches!(
            found.program,
            TxBatchCacheEntryType::DelayVisibility
        ));
        assert_eq!(found.deployment_slot, BATCH_SLOT);
        assert_eq!(found.account_owner, ProgramCacheEntryOwner::LoaderV3);
        assert!(Arc::ptr_eq(&found.stats, &stats));
        assert!(matches!(
            cache.get_entry_for_tests(&deployed).unwrap().program,
            TxBatchCacheEntryType::Unloaded
        ));

        // Deployed in the batch slot, in the modified index.
        let modified = Pubkey::new_unique();
        cache.store_modified_entry(modified, new_unloaded(BATCH_SLOT));
        assert!(matches!(
            cache.find(&modified).unwrap().program,
            TxBatchCacheEntryType::DelayVisibility
        ));

        // Deployed before the batch slot, so effective.
        let effective = Pubkey::new_unique();
        cache.replenish(effective, new_unloaded(BATCH_SLOT - 1));
        assert!(matches!(
            cache.find(&effective).unwrap().program,
            TxBatchCacheEntryType::Unloaded
        ));

        // Closed in the batch slot, which takes effect immediately.
        let closed = Pubkey::new_unique();
        cache.replenish(closed, new_closed(BATCH_SLOT));
        assert!(matches!(
            cache.find(&closed).unwrap().program,
            TxBatchCacheEntryType::Closed
        ));

        // Once the batch slot reaches the effective slot, the deployed entry
        // is served as is.
        cache.set_slot_for_tests(BATCH_SLOT + 1);
        assert!(matches!(
            cache.find(&deployed).unwrap().program,
            TxBatchCacheEntryType::Unloaded
        ));
    }

    #[test]
    fn test_merge() {
        let mut cache = ProgramCacheForTxBatch::new(BATCH_SLOT);

        let untouched = Pubkey::new_unique();
        let overwritten = Pubkey::new_unique();
        let inserted = Pubkey::new_unique();
        cache.replenish(untouched, new_closed(1));
        cache.replenish(overwritten, new_closed(2));

        // Merging nothing doesn't flag the cache as modified.
        cache.merge(&HashMap::new());
        assert!(!cache.merged_modified());
        assert_eq!(cache.len(), 2);

        // Merge the modified entries of a successful transaction.
        cache.store_modified_entry(overwritten, new_closed(3));
        cache.store_modified_entry(inserted, new_closed(4));
        let modified_entries = cache.drain_modified_entries();
        cache.merge(&modified_entries);

        assert!(cache.merged_modified());
        assert_eq!(cache.len(), 3);
        assert_eq!(
            cache
                .get_entry_for_tests(&untouched)
                .unwrap()
                .deployment_slot,
            1,
        );
        assert_eq!(
            cache
                .get_entry_for_tests(&overwritten)
                .unwrap()
                .deployment_slot,
            3,
        );
        assert_eq!(
            cache
                .get_entry_for_tests(&inserted)
                .unwrap()
                .deployment_slot,
            4,
        );
    }
}
