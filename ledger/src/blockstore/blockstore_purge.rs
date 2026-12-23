use {
    super::*,
    crate::blockstore::error::BlockstoreManualPurgeError,
    crossbeam_channel::Sender,
    solana_message::{AccountKeys, v0::LoadedAddresses},
    solana_storage_proto::loaded_addresses::{LoadedAddressesDecodeError, decode_loaded_addresses},
};

#[derive(Default)]
pub struct PurgeStats {
    delete_range: u64,
    write_batch: u64,
    delete_file_in_range: u64,
}

/// Work performed while removing transaction history before an UpdateParent boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransactionHistoryPurgeStats {
    pub transactions_processed: u64,
    pub deletion_keys_staged: u64,
    /// Time spent obtaining transactions and reconstructing deletion keys.
    pub prepare_deletions_us: u64,
    /// Time spent committing the deletions to Blockstore.
    pub write_batch_us: u64,
}

impl TransactionHistoryPurgeStats {
    pub fn report(&self, slot: Slot, source: &str, queue_wait_us: u128, request_elapsed_us: u128) {
        datapoint_info!(
            "transaction-status-service-purge-transaction-history",
            "source" => source,
            ("slot", slot, i64),
            ("queue_wait_us", queue_wait_us, i64),
            ("transactions_processed", self.transactions_processed, i64),
            ("deletion_keys_staged", self.deletion_keys_staged, i64),
            ("prepare_deletions_us", self.prepare_deletions_us, i64),
            ("write_batch_us", self.write_batch_us, i64),
            ("request_elapsed_us", request_elapsed_us, i64),
        );
    }
}

impl PurgeStats {
    fn report(&self, from_slot: Slot, to_slot: Slot) {
        datapoint_info!(
            "blockstore-purge",
            ("from_slot", from_slot as i64, i64),
            ("to_slot", to_slot as i64, i64),
            ("delete_range_us", self.delete_range as i64, i64),
            ("write_batch_us", self.write_batch as i64, i64),
            (
                "delete_file_in_range_us",
                self.delete_file_in_range as i64,
                i64
            )
        );
    }
}

#[derive(Clone, Copy, Debug)]
/// Controls how `blockstore::purge_slots` purges the data.
pub enum PurgeType {
    /// A slower but more accurate way to purge slots by also ensuring higher
    /// level of consistency between data during the clean up process.
    Exact,
    /// The fastest purge mode that relies on the slot-id based TTL
    /// compaction filter to do the cleanup.
    CompactionFilter,
}

impl Blockstore {
    /// Performs cleanup based on the specified deletion range.  After this
    /// function call, entries within \[`from_slot`, `to_slot`\] will become
    /// unavailable to the reader immediately, while its disk space occupied
    /// by the deletion entries are reclaimed later via RocksDB's background
    /// compaction.
    ///
    /// Note that this function modifies multiple column families at the same
    /// time and might break the consistency between different column families
    /// as it does not update the associated slot-meta entries that refer to
    /// the deleted entries.
    ///
    /// For slot-id based column families, the purge is done by range deletion.
    /// The non-slot-id based column families, `cf::TransactionStatus`,
    /// `cf::TransactionMemos`, and `cf::AddressSignatures`, are cleaned-up
    /// based on the `purge_type` setting.
    pub fn purge_slots(&self, from_slot: Slot, to_slot: Slot, purge_type: PurgeType) -> Result<()> {
        let mut purge_stats = PurgeStats::default();
        let purge_result = self
            .run_purge_with_stats(
                from_slot,
                to_slot,
                purge_type,
                /*cleanup_chaining:*/ false,
                &mut purge_stats,
            )
            .map_err(|e| BlockstoreError::PurgeFailed {
                from_slot,
                to_slot,
                purge_type,
                inner: Box::new(e),
            });
        purge_stats.report(from_slot, to_slot);

        purge_result
    }

    /// Similar to `Blockstore::purge_slots()` with the addition of cleaning up
    /// chaining for slots outside of the purge range that chain to purged slots
    pub fn purge_slots_cleanup_chaining(
        &self,
        from_slot: Slot,
        to_slot: Slot,
        purge_type: PurgeType,
    ) -> Result<()> {
        let mut purge_stats = PurgeStats::default();
        let purge_result = self
            .run_purge_with_stats(
                from_slot,
                to_slot,
                purge_type,
                /*cleanup_chaining:*/ true,
                &mut purge_stats,
            )
            .map_err(|e| BlockstoreError::PurgeFailed {
                from_slot,
                to_slot,
                purge_type,
                inner: Box::new(e),
            });
        purge_stats.report(from_slot, to_slot);

        purge_result
    }

    /// Usually this is paired with .purge_slots() but we can't internally call this in
    /// that function unconditionally. That's because set_max_expired_slot()
    /// expects to purge older slots by the successive chronological order, while .purge_slots()
    /// can also be used to purge *future* slots for --hard-fork thing, preserving older
    /// slots. It'd be quite dangerous to purge older slots in that case.
    /// So, current legal user of this function is LedgerCleanupService.
    pub fn set_max_expired_slot(&self, to_slot: Slot) {
        // convert here from inclusive purged range end to inclusive alive range start to align
        // with Slot::default() for initial compaction filter behavior consistency
        let to_slot = to_slot.checked_add(1).unwrap();
        self.db.set_oldest_slot(to_slot);
    }

    /// Purges all columns relating to `slot`.
    ///
    /// Additionally, we cleanup the parent of `slot` by clearing `slot` from
    /// the parent's `next_slots`. We reinsert an orphaned `slot_meta` for `slot`
    /// that preserves `slot`'s `next_slots`. This ensures that `slot`'s fork is
    /// replayable upon repair of `slot`.
    pub(crate) fn purge_slot_cleanup_chaining(
        &self,
        slot: Slot,
        lock: &mut MutexGuard<'_, ShredInsertionState>,
    ) -> Result<()> {
        self.do_purge_slot_cleanup_chaining(slot, /* purge_alt_columns */ true, lock)
    }

    /// Like `purge_slot_cleanup_chaining` but preserves alternate block columns and the duplicate
    /// proof. Used when switching from an alternate block to allow repair data and the historical
    /// equivocation evidence to be retained.
    pub(crate) fn purge_slot_cleanup_chaining_keep_alt(
        &self,
        slot: Slot,
        lock: &mut MutexGuard<'_, ShredInsertionState>,
    ) -> Result<()> {
        self.do_purge_slot_cleanup_chaining(slot, /* purge_alt_columns */ false, lock)
    }

    fn do_purge_slot_cleanup_chaining(
        &self,
        slot: Slot,
        purge_alt_columns: bool,
        lock: &mut MutexGuard<'_, ShredInsertionState>,
    ) -> Result<()> {
        let Some(mut slot_meta) = self.meta(slot)? else {
            return Err(BlockstoreError::SlotUnavailable);
        };
        let mut write_batch = self.get_write_batch();

        self.purge_range(
            &mut write_batch,
            slot,
            slot,
            PurgeType::Exact,
            purge_alt_columns,
        )?;

        if let Some(parent_slot) = slot_meta.parent_slot {
            let parent_slot_meta = self.meta(parent_slot)?;
            if let Some(mut parent_slot_meta) = parent_slot_meta {
                // .retain() is a linear scan; however, next_slots should
                // only contain several elements so this isn't so bad
                parent_slot_meta
                    .next_slots
                    .retain(|next_slot| *next_slot != slot);
                self.meta_cf
                    .put_in_batch(&mut write_batch, parent_slot, &parent_slot_meta)?;
            } else {
                error!(
                    "Parent slot meta {parent_slot} for child {slot} is missing or cleaned up. \
                     Falling back to orphan repair to remedy the situation",
                );
            }
        }

        // Retain a SlotMeta for `slot` with the `next_slots` field retained
        slot_meta.clear_unconfirmed_slot();
        self.meta_cf
            .put_in_batch(&mut write_batch, slot, &slot_meta)?;

        self.write_batch(write_batch).inspect_err(|e| {
            error!("Error: {e:?} while submitting write batch for slot {slot:?}")
        })?;

        lock.discard_slots(slot, slot);
        self.advance_slot_meta_topology_generation();

        Ok(())
    }

    /// A helper function to `purge_slots` that executes the ledger clean up.
    /// The cleanup applies to \[`from_slot`, `to_slot`\].
    ///
    /// When `from_slot` is 0, any sst-file with a key-range completely older
    /// than `to_slot` will also be deleted.
    ///
    /// Note: slots > `to_slot` that chained to a purged slot are not properly
    /// cleaned up. This function is not intended to be used if such slots need
    /// to be replayed.
    fn run_purge_with_stats(
        &self,
        from_slot: Slot,
        to_slot: Slot,
        purge_type: PurgeType,
        cleanup_chaining: bool,
        purge_stats: &mut PurgeStats,
    ) -> Result<()> {
        let mut write_batch = self.get_write_batch();

        let mut delete_range_timer = Measure::start("delete_range");
        self.purge_range(
            &mut write_batch,
            from_slot,
            to_slot,
            purge_type,
            /* purge_alt_columns */ true,
        )?;
        if cleanup_chaining {
            self.cleanup_chaining_for_nonpurged_slots(&mut write_batch, from_slot, to_slot)?;
        }
        delete_range_timer.stop();

        // Hold the insertion lock while writing the purge batch and removing held shreds.
        // Build the purge batch and delete files outside this lock.
        let mut lock = self.insert_shreds_lock.lock().unwrap();
        let mut write_timer = Measure::start("write_batch");
        self.write_batch(write_batch).inspect_err(|e| {
            error!(
                "Error: {e:?} while submitting write batch for purge from_slot {from_slot} \
                 to_slot {to_slot}"
            )
        })?;
        lock.discard_slots(from_slot, to_slot);
        drop(lock);
        self.advance_slot_meta_topology_generation();
        write_timer.stop();

        let mut purge_files_in_range_timer = Measure::start("delete_file_in_range");
        // purge_files_in_range delete any files whose slot range is within
        // [from_slot, to_slot].  When from_slot is 0, it is safe to run
        // purge_files_in_range because if purge_files_in_range deletes any
        // sst file that contains any range-deletion tombstone, the deletion
        // range of that tombstone will be completely covered by the new
        // range-delete tombstone (0, to_slot) issued above.
        //
        // On the other hand, purge_files_in_range is more effective and
        // efficient than the compaction filter (which runs key-by-key)
        // because all the sst files that have key range below to_slot
        // can be deleted immediately.
        if from_slot == 0 {
            self.purge_files_in_range(from_slot, to_slot)?;
        }
        purge_files_in_range_timer.stop();

        purge_stats.delete_range += delete_range_timer.as_us();
        purge_stats.write_batch += write_timer.as_us();
        purge_stats.delete_file_in_range += purge_files_in_range_timer.as_us();

        Ok(())
    }

    fn purge_range(
        &self,
        write_batch: &mut WriteBatch,
        from_slot: Slot,
        to_slot: Slot,
        purge_type: PurgeType,
        purge_alt_columns: bool,
    ) -> Result<()> {
        self.meta_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.bank_hash_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.roots_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.data_shred_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.code_shred_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.dead_slots_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.erasure_meta_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.orphans_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.index_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.rewards_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.blocktime_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.perf_samples_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.block_height_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.optimistic_slots_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);
        self.merkle_root_meta_cf
            .delete_range_in_batch(write_batch, from_slot, to_slot);

        if purge_alt_columns {
            // Purge all alternate columns
            self.alt_meta_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
            self.alt_index_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
            self.alt_data_shred_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
            self.alt_merkle_root_meta_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
            // This column stores information for both the original and alternate
            // columns. When `purge_alt_columns` is specified we delete the
            // entire column.
            self.double_merkle_meta_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
            // This column stores the proof that the leader was malicious and
            // equivocated. We do not want to purge this unless we are in cleanup,
            // as this information can be used to slash leaders in the future.
            self.duplicate_slots_cf
                .delete_range_in_batch(write_batch, from_slot, to_slot);
        } else {
            // This column stores information for both the original and alternate
            // locations. When `purge_alt_columns` is not specified we only delete the
            // data associated with the original column.
            for slot in from_slot..=to_slot {
                self.double_merkle_meta_cf
                    .delete_in_batch(write_batch, (slot, BlockLocation::Original));
            }
        }

        match purge_type {
            PurgeType::Exact => self
                .purge_special_columns_exact(
                    write_batch,
                    from_slot,
                    to_slot,
                    /*fail_on_slot_error:*/ false,
                )
                .map(|_| ()),
            PurgeType::CompactionFilter => {
                // Relying on the compaction filter means there is no action
                // required here. Instead, the compaction filter cleans the
                // key/value pairs in the special columns once they reach a
                // certain age. This is done to amortize the cleaning cost.
                Ok(())
            }
        }
    }

    fn purge_files_in_range(&self, from_slot: Slot, to_slot: Slot) -> Result<()> {
        self.meta_cf.delete_file_in_range(from_slot, to_slot)?;
        self.bank_hash_cf.delete_file_in_range(from_slot, to_slot)?;
        self.roots_cf.delete_file_in_range(from_slot, to_slot)?;
        self.data_shred_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.code_shred_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.dead_slots_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.duplicate_slots_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.erasure_meta_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.orphans_cf.delete_file_in_range(from_slot, to_slot)?;
        self.index_cf.delete_file_in_range(from_slot, to_slot)?;
        self.rewards_cf.delete_file_in_range(from_slot, to_slot)?;
        self.blocktime_cf.delete_file_in_range(from_slot, to_slot)?;
        self.perf_samples_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.block_height_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.optimistic_slots_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.merkle_root_meta_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.alt_meta_cf.delete_file_in_range(from_slot, to_slot)?;
        self.alt_index_cf.delete_file_in_range(from_slot, to_slot)?;
        self.alt_data_shred_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.alt_merkle_root_meta_cf
            .delete_file_in_range(from_slot, to_slot)?;
        self.double_merkle_meta_cf
            .delete_file_in_range(from_slot, to_slot)
    }

    /// Given a range \[`from_slot`, `to_slot`\] to be purged from the
    /// Blockstore, update the `SlotMeta` for any slots outside of the purge
    /// range that chain to slots within the purge range. The expectation is
    /// that the purge will take place in the same `WriteBatch`. Thus, there is
    /// no need to update chaining between slots within the purge range.
    ///
    /// Chaining between two slots is established when the child is inserted.
    /// The child slot knows its parent, and the parent `SlotMeta` `next_slots`
    /// field is updated when the child is first inserted. Children slots past
    /// the purge range may have parents within the purge range. If the parent
    /// within the purge range is later reinserted, chaining between the parent
    /// and child would not be automatically reestablished. For this reason,
    /// - A `SlotMeta` with only the `next_slots` field will be kept for any
    ///   slots within the purge range with a child after the purge range.
    /// - To avoid overwriting a retained `SlotMeta`, this method must be
    ///   called after the range purge. `WriteBatch` respects the ordering.
    fn cleanup_chaining_for_nonpurged_slots(
        &self,
        batch: &mut WriteBatch,
        from_slot: Slot,
        to_slot: Slot,
    ) -> Result<()> {
        for (slot, mut meta) in self
            .slot_meta_iterator(from_slot)?
            .take_while(|(slot, _meta)| *slot <= to_slot)
        {
            if let Some(parent_slot) = meta.parent_slot
                && parent_slot < from_slot
            {
                match self.meta(parent_slot)? {
                    Some(mut parent_meta) => {
                        // Retain only slots from outside of the purge range
                        //
                        // If multiple slots to be purged share a parent, this
                        // step could be called several times for the same
                        // parent slot. Because all slots in the purge range are
                        // removed, the update is the same for each child. A
                        // write batch can handle multiple updates to the same
                        // key so there are no issues with this approach. This
                        // approach avoids an extra HashMap to track dirty
                        // SlotMeta's
                        parent_meta
                            .next_slots
                            .retain(|slot| *slot < from_slot || *slot > to_slot);
                        self.meta_cf
                            .put_in_batch(batch, parent_slot, &parent_meta)
                            .expect("SlotMeta should serialize into WriteBatch");
                    }
                    None => {
                        error!("Missing parent SlotMeta for slot {slot}, parent {parent_slot}");
                    }
                }
            }

            meta.next_slots.retain(|next_slot| *next_slot > to_slot);
            if !meta.next_slots.is_empty() {
                let mut new_meta = SlotMeta::new_orphan(slot);
                new_meta.next_slots = meta.next_slots;
                self.meta_cf
                    .put_in_batch(batch, slot, &new_meta)
                    .expect("SlotMeta should serialize into WriteBatch");
            }
        }

        Ok(())
    }

    /// Returns true if the special columns, TransactionStatus and
    /// AddressSignatures, are both empty.
    ///
    /// It should not be the case that one is empty and the other is not, but
    /// just return false in this case.
    fn special_columns_empty(&self) -> Result<bool> {
        let transaction_status_empty = self
            .transaction_status_cf
            .iter(IteratorMode::Start)?
            .next()
            .is_none();
        let address_signatures_empty = self
            .address_signatures_cf
            .iter(IteratorMode::Start)?
            .next()
            .is_none();

        Ok(transaction_status_empty && address_signatures_empty)
    }

    fn recover_slot_components_for_exact_purge(
        &self,
        slot: Slot,
    ) -> Result<Vec<ParsedBlockComponent>> {
        let (completed_ranges, slot_meta) = self.get_completed_ranges(slot, 0)?;
        let slot_meta = slot_meta.ok_or(BlockstoreError::SlotUnavailable)?;
        let replay_fec_set_index = slot_meta
            .has_update_parent()
            .then_some(slot_meta.replay_fec_set_index);
        let mut resume_at = 0;
        let mut recovered_components = vec![];

        for completed_range in completed_ranges {
            if completed_range.start < resume_at {
                continue;
            }
            let completed_range_end = completed_range.end;
            match self.get_slot_component_views_in_block(
                slot,
                std::slice::from_ref(&completed_range),
                Some(&slot_meta),
            ) {
                Ok(slot_components) => recovered_components.extend(slot_components),
                Err(
                    error @ (BlockstoreError::InvalidShredData(_)
                    | BlockstoreError::BlockAborted(_)),
                ) => {
                    warn!(
                        "Skipping malformed transaction-history purge component for slot {slot} \
                         at shred range {completed_range:?}: {error}",
                    );
                    if let Some(replay_fec_set_index) = replay_fec_set_index
                        && completed_range_end <= replay_fec_set_index
                    {
                        resume_at = replay_fec_set_index;
                    } else {
                        break;
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Ok(recovered_components)
    }

    /// Reads loaded addresses without decoding unrelated transaction metadata.
    ///
    /// Returns `None` for missing records or invalid address lengths, matching
    /// the full metadata reader's handling of address conversion failures.
    /// A present record without address fields returns `Some` with empty lists.
    ///
    /// Invalid outer framing or address-field wire types produce an error.
    /// Unrelated fields' schema and nested contents are not validated.
    fn read_transaction_loaded_addresses(
        &self,
        index: (Signature, Slot),
    ) -> Result<Option<LoadedAddresses>> {
        let Some(bytes) = self.transaction_status_cf.get_slice(index)? else {
            return Ok(None);
        };

        match decode_loaded_addresses(bytes.as_ref()) {
            Ok(addresses) => Ok(Some(addresses)),
            Err(LoadedAddressesDecodeError::Protobuf(error)) => Err(error.into()),
            Err(LoadedAddressesDecodeError::InvalidAddressLength { .. }) => Ok(None),
        }
    }

    fn stage_transaction_history_deletes(
        &self,
        write_batch: &mut WriteBatch,
        slot: Slot,
        transaction_index: usize,
        signature: Signature,
        static_account_keys: &[Pubkey],
        loaded_addresses: Option<&LoadedAddresses>,
        stats: &mut TransactionHistoryPurgeStats,
    ) -> Result<()> {
        let transaction_index = u32::try_from(transaction_index)
            .map_err(|_| BlockstoreError::TransactionIndexOverflow)?;

        self.transaction_status_cf
            .delete_in_batch(write_batch, (signature, slot));
        stats.deletion_keys_staged = stats.deletion_keys_staged.saturating_add(1);

        self.transaction_memos_cf
            .delete_in_batch(write_batch, (signature, slot));
        stats.deletion_keys_staged = stats.deletion_keys_staged.saturating_add(1);

        let account_keys = AccountKeys::new(static_account_keys, loaded_addresses);
        for pubkey in account_keys.iter() {
            self.address_signatures_cf
                .delete_in_batch(write_batch, (*pubkey, slot, transaction_index, signature));
            stats.deletion_keys_staged = stats.deletion_keys_staged.saturating_add(1);
        }

        Ok(())
    }

    /// Removes transaction history written before the UpdateParent boundary
    /// recorded in SlotMeta. All deletes are staged before the write batch is
    /// committed. A malformed or aborted component ends the prefix replay could
    /// have executed, so deletions staged from earlier components are retained.
    pub fn purge_transaction_history_for_replay_slot_exact(
        &self,
        slot: Slot,
    ) -> Result<TransactionHistoryPurgeStats> {
        let mut write_batch = self.get_write_batch();
        let mut stats = TransactionHistoryPurgeStats::default();
        let mut prepare_deletions_timer = Measure::start("prepare_transaction_history_deletions");

        let (mut completed_ranges, slot_meta) = self.get_completed_ranges(slot, 0)?;
        let slot_meta =
            slot_meta.ok_or(BlockstoreError::TransactionHistoryPurgeUpdateParentNotFound(slot))?;
        if !slot_meta.has_update_parent() {
            return Err(BlockstoreError::TransactionHistoryPurgeUpdateParentNotFound(slot));
        }
        completed_ranges.retain(|range| range.end <= slot_meta.replay_fec_set_index);
        let mut transaction_index = 0usize;
        // Decode each completed component separately so malformed data does not
        // discard transactions reconstructed from earlier valid components.
        for completed_range in completed_ranges {
            let slot_components = match self.get_slot_component_views_in_block(
                slot,
                std::slice::from_ref(&completed_range),
                Some(&slot_meta),
            ) {
                Ok(slot_components) => slot_components,
                Err(
                    error @ (BlockstoreError::InvalidShredData(_)
                    | BlockstoreError::BlockAborted(_)),
                ) => {
                    info!(
                        "Stopping transaction-history purge reconstruction for slot {slot} at \
                         shred range {completed_range:?}; transaction history from earlier \
                         components will still be purged: {error}"
                    );
                    break;
                }
                Err(error) => return Err(error),
            };

            for transaction in slot_components
                .into_iter()
                .filter_map(|component| match component {
                    ParsedBlockComponent::EntryBatch(entries) => Some(entries),
                    ParsedBlockComponent::BlockMarker(_) => None,
                })
                .flatten()
                .flat_map(|entry| entry.transactions)
            {
                if let Some(&signature) = transaction.signatures().first()
                    && let Some(loaded_addresses) =
                        self.read_transaction_loaded_addresses((signature, slot))?
                {
                    self.stage_transaction_history_deletes(
                        &mut write_batch,
                        slot,
                        transaction_index,
                        signature,
                        transaction.static_account_keys(),
                        Some(&loaded_addresses),
                        &mut stats,
                    )?;
                }
                transaction_index = transaction_index
                    .checked_add(1)
                    .ok_or(BlockstoreError::TransactionIndexOverflow)?;
                stats.transactions_processed = stats.transactions_processed.saturating_add(1);
            }
        }
        prepare_deletions_timer.stop();
        stats.prepare_deletions_us = prepare_deletions_timer.as_us();

        let mut write_batch_timer = Measure::start("write_transaction_history_purge_batch");
        let write_result = self.write_batch(write_batch);
        write_batch_timer.stop();
        stats.write_batch_us = write_batch_timer.as_us();
        write_result?;

        Ok(stats)
    }

    /// Removes transaction history for the provided ordered transactions in a slot.
    pub fn purge_transaction_history_for_slot_transactions_exact(
        &self,
        slot: Slot,
        transactions: &[VersionedTransaction],
    ) -> Result<TransactionHistoryPurgeStats> {
        if transactions.is_empty() {
            return Ok(TransactionHistoryPurgeStats::default());
        }

        let mut write_batch = self.get_write_batch();
        let mut stats = TransactionHistoryPurgeStats::default();
        let mut prepare_deletions_timer = Measure::start("prepare_transaction_history_deletions");

        for (transaction_index, transaction) in transactions.iter().enumerate() {
            if let Some(&signature) = transaction.signatures.first() {
                let loaded_addresses = self
                    .read_transaction_loaded_addresses((signature, slot))?
                    .ok_or(BlockstoreError::MissingTransactionMetadata)?;
                self.stage_transaction_history_deletes(
                    &mut write_batch,
                    slot,
                    transaction_index,
                    signature,
                    transaction.message.static_account_keys(),
                    Some(&loaded_addresses),
                    &mut stats,
                )?;
            }
            stats.transactions_processed = stats.transactions_processed.saturating_add(1);
        }
        prepare_deletions_timer.stop();
        stats.prepare_deletions_us = prepare_deletions_timer.as_us();

        let mut write_batch_timer = Measure::start("write_transaction_history_purge_batch");
        let write_result = self.write_batch(write_batch);
        write_batch_timer.stop();
        stats.write_batch_us = write_batch_timer.as_us();
        write_result?;

        Ok(stats)
    }

    /// Removes transaction history for the entire persisted slot.
    pub fn purge_transaction_history_for_slot_exact(
        &self,
        slot: Slot,
    ) -> Result<TransactionHistoryPurgeStats> {
        let mut write_batch = self.get_write_batch();
        let mut prepare_deletions_timer = Measure::start("prepare_transaction_history_deletions");
        // An empty but readable slot succeeds with no deletion keys. Propagate reconstruction
        // failures rather than report a partial purge as successful.
        let mut stats = self.purge_special_columns_exact(
            &mut write_batch,
            slot,
            slot,
            /*fail_on_slot_error:*/ true,
        )?;
        prepare_deletions_timer.stop();
        stats.prepare_deletions_us = prepare_deletions_timer.as_us();

        let mut write_batch_timer = Measure::start("write_transaction_history_purge_batch");
        let write_result = self.write_batch(write_batch);
        write_batch_timer.stop();
        stats.write_batch_us = write_batch_timer.as_us();
        write_result?;

        Ok(stats)
    }

    /// Purges special columns (using a non-Slot primary-index) exactly, by
    /// deserializing each slot being purged and iterating through all
    /// transactions to determine the keys of individual records.
    ///
    /// The purge range applies to \[`from_slot`, `to_slot`\].
    ///
    /// `fail_on_slot_error` makes an unreadable slot fatal.
    ///
    /// **This method is very slow.**
    fn purge_special_columns_exact(
        &self,
        batch: &mut WriteBatch,
        from_slot: Slot,
        to_slot: Slot,
        fail_on_slot_error: bool,
    ) -> Result<TransactionHistoryPurgeStats> {
        let mut stats = TransactionHistoryPurgeStats::default();
        if self.special_columns_empty()? {
            return Ok(stats);
        }

        for slot in from_slot..=to_slot {
            let mut slot_components = self
                .get_slot_component_views_with_shred_info(slot, 0, /*allow_dead_slots:*/ true)
                .map(|(components, _, _)| components);
            if matches!(
                &slot_components,
                Err(BlockstoreError::InvalidShredData(_) | BlockstoreError::BlockAborted(_))
            ) {
                slot_components = self.recover_slot_components_for_exact_purge(slot);
            }
            let slot_components = match slot_components {
                Ok(slot_components) => slot_components,
                Err(error) if fail_on_slot_error => return Err(error),
                Err(_) => continue,
            };
            let mut transaction_index = 0usize;
            for component in slot_components {
                match component {
                    ParsedBlockComponent::EntryBatch(entries) => {
                        for transaction in entries.into_iter().flat_map(|entry| entry.transactions)
                        {
                            if let Some(&signature) = transaction.signatures().first() {
                                let loaded_addresses =
                                    self.read_transaction_loaded_addresses((signature, slot))?;
                                self.stage_transaction_history_deletes(
                                    batch,
                                    slot,
                                    transaction_index,
                                    signature,
                                    transaction.static_account_keys(),
                                    loaded_addresses.as_ref(),
                                    &mut stats,
                                )?;
                            }
                            transaction_index += 1;
                            stats.transactions_processed =
                                stats.transactions_processed.saturating_add(1);
                        }
                    }
                    ParsedBlockComponent::BlockMarker(marker) if marker.is_update_parent() => {
                        transaction_index = 0;
                    }
                    ParsedBlockComponent::BlockMarker(_) => {}
                }
            }
        }

        Ok(stats)
    }

    pub(crate) fn register_manual_purge_request_sender(&self, sender: Sender<Slot>) {
        *self.manual_purge_request_sender.lock().unwrap() = Some(sender);
    }

    /// Send a purge request to the BlockstoreCleanupService request channel
    pub fn send_manual_purge_request(&self, max_slot_to_delete: Slot) -> Result<()> {
        // Deleting data newer than the latest root is likely to interfere
        // with replay so save any callers from themself
        let max_root = self.max_root();
        if max_slot_to_delete >= max_root {
            return Err(BlockstoreError::ManualPurge(
                BlockstoreManualPurgeError::SlotGreaterThanOrEqualToRoot {
                    request_slot: max_slot_to_delete,
                    max_root,
                },
            ));
        }

        let sender_guard = self.manual_purge_request_sender.lock().unwrap();
        let Some(ref sender) = *sender_guard else {
            return Err(BlockstoreError::ManualPurge(
                BlockstoreManualPurgeError::SenderUnavailable,
            ));
        };
        sender
            .try_send(max_slot_to_delete)
            .map_err(BlockstoreManualPurgeError::from)
            .map_err(BlockstoreError::ManualPurge)?;

        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use {
        super::*,
        crate::{
            blockstore::tests::{
                insert_complete_update_parent_slot, make_slot_entries_with_transactions,
                write_transaction_statuses_for_entries,
            },
            get_tmp_ledger_path_auto_delete,
        },
        solana_entry::entry::next_entry_mut,
        solana_hash::Hash,
        solana_message::Message,
        solana_sha256_hasher::hash,
        solana_transaction::Transaction,
        test_case::test_case,
        wincode::serialize,
    };

    fn all_columns_empty_or_greater_than_slot(blockstore: &Blockstore, min_slot: Slot) {
        assert!(
            blockstore
                .data_shred_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .code_shred_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .index_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .erasure_meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .merkle_root_meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .double_merkle_meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .orphans_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .duplicate_slots_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );

        assert!(
            blockstore
                .alt_data_shred_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .alt_meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .alt_index_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .alt_merkle_root_meta_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|((slot, _, _), _)| slot >= min_slot)
                .unwrap_or(true)
        );

        assert!(
            blockstore
                .bank_hash_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .optimistic_slots_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .roots_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .dead_slots_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );

        assert!(
            blockstore
                .block_height_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .blocktime_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        assert!(
            blockstore
                .rewards_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
        // The slot is not stored in the leading bytes for keys in the
        // `TransactionStatus`, `TransactionMemos`, and `AddressSignatures`
        // columns so the entire column must be checked
        assert!(
            blockstore
                .transaction_status_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .all(|((_, slot), _)| slot >= min_slot)
        );
        assert!(
            blockstore
                .transaction_memos_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .all(|((_, slot), _)| slot >= min_slot)
        );
        assert!(
            blockstore
                .address_signatures_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .all(|((_, slot, _, _), _)| slot >= min_slot)
        );
        assert!(
            blockstore
                .perf_samples_cf
                .iter(IteratorMode::Start)
                .unwrap()
                .next()
                .map(|(slot, _)| slot >= min_slot)
                .unwrap_or(true)
        );
    }

    #[test]
    fn test_purge_slots() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let (shreds, _) = make_many_slot_entries(0, 50, 5);
        blockstore.insert_shreds(shreds, false).unwrap();
        let mut slot_meta_topology_generation = blockstore.slot_meta_topology_generation();

        blockstore.purge_slots(0, 5, PurgeType::Exact).unwrap();
        assert_ne!(
            slot_meta_topology_generation,
            blockstore.slot_meta_topology_generation()
        );
        slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
        all_columns_empty_or_greater_than_slot(&blockstore, 6);

        let slot = 6;
        let meta = blockstore.meta(slot).unwrap().unwrap();
        blockstore.put_meta(slot, &meta).unwrap();
        assert_ne!(
            slot_meta_topology_generation,
            blockstore.slot_meta_topology_generation()
        );

        blockstore.purge_slots(0, 50, PurgeType::Exact).unwrap();
        // min slot shouldn't matter, blockstore should be empty
        all_columns_empty_or_greater_than_slot(&blockstore, 100);
        all_columns_empty_or_greater_than_slot(&blockstore, 0);

        assert_eq!(blockstore.slot_meta_iterator(0).unwrap().next(), None);
    }

    #[test]
    fn test_purge_slots_cleanup_chaining() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let (shreds, _) = make_many_slot_entries(0, 15, 10);
        blockstore.insert_shreds(shreds, false).unwrap();

        let purge_range_from = 5;
        let purge_range_to = 10;
        blockstore
            .purge_slots_cleanup_chaining(purge_range_from, purge_range_to, PurgeType::Exact)
            .unwrap();

        // Ensure nonpurged parent with purged child removes chaining
        assert!(
            blockstore
                .meta(purge_range_from - 1)
                .unwrap()
                .unwrap()
                .next_slots
                .is_empty(),
        );

        // Ensure slots in [purged_range_from, purge_range_to) are empty;
        // purge_range_to remains for sake of chaining (the check below)
        for purged_slot in purge_range_from..purge_range_to {
            assert!(blockstore.meta(purged_slot).unwrap().is_none());
        }

        // Ensure purged parent with nonpurged child retains chaining
        let purge_range_to_meta = blockstore.meta(purge_range_to).unwrap().unwrap();
        assert_eq!(purge_range_to_meta.next_slots[0], purge_range_to + 1);
        assert!(!purge_range_to_meta.is_full());
        assert_eq!(
            blockstore
                .meta(purge_range_to + 1)
                .unwrap()
                .unwrap()
                .parent_slot
                .unwrap(),
            purge_range_to
        );

        // Purge to the end of the Blockstore and ensure all slots fully gone
        let purge_range_to = 15;
        blockstore
            .purge_slots_cleanup_chaining(purge_range_from, purge_range_to, PurgeType::Exact)
            .unwrap();
        for purged_slot in purge_range_from..=purge_range_to {
            assert!(blockstore.meta(purged_slot).unwrap().is_none());
        }
    }

    #[test]
    fn test_purge_front_of_ledger() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let max_slot = 10;
        for x in 0..max_slot {
            let random_bytes: [u8; 64] = std::array::from_fn(|_| rand::random::<u8>());
            blockstore
                .write_transaction_status(
                    x,
                    Signature::from(random_bytes),
                    vec![
                        (&Pubkey::try_from(&random_bytes[..32]).unwrap(), true),
                        (&Pubkey::try_from(&random_bytes[32..]).unwrap(), false),
                    ]
                    .into_iter(),
                    TransactionStatusMeta::default(),
                    0,
                )
                .unwrap();
        }

        // Purging range outside of TransactionStatus max slots should not affect TransactionStatus data
        blockstore.purge_slots(10, 20, PurgeType::Exact).unwrap();

        let status_entries: Vec<_> = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap()
            .collect();
        assert_eq!(status_entries.len(), 10);
    }

    fn clear_and_repopulate_transaction_statuses_for_test(blockstore: &Blockstore, max_slot: u64) {
        blockstore
            .purge_slots(0, max_slot, PurgeType::Exact)
            .unwrap();
        let mut iter = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        assert_eq!(iter.next(), None);

        populate_transaction_statuses_for_test(blockstore, 0, max_slot);
    }

    fn populate_transaction_statuses_for_test(
        blockstore: &Blockstore,
        min_slot: u64,
        max_slot: u64,
    ) {
        for x in min_slot..=max_slot {
            let entries = make_slot_entries_with_transactions(1);
            let shreds = entries_to_test_shreds(
                &entries,
                x,                   // slot
                x.saturating_sub(1), // parent_slot
                true,                // is_full_slot
                0,                   // version
            );
            blockstore.insert_shreds(shreds, false).unwrap();
            let signature = entries
                .iter()
                .filter(|entry| !entry.is_tick())
                .cloned()
                .flat_map(|entry| entry.transactions)
                .map(|transaction| transaction.signatures[0])
                .collect::<Vec<Signature>>()[0];
            let random_bytes: Vec<u8> = (0..64).map(|_| rand::random::<u8>()).collect();
            blockstore
                .write_transaction_status(
                    x,
                    signature,
                    vec![
                        (&Pubkey::try_from(&random_bytes[..32]).unwrap(), true),
                        (&Pubkey::try_from(&random_bytes[32..]).unwrap(), false),
                    ]
                    .into_iter(),
                    TransactionStatusMeta::default(),
                    0,
                )
                .unwrap();
        }
    }

    #[test]
    fn test_special_columns_empty() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Nothing has been inserted yet
        assert!(blockstore.special_columns_empty().unwrap());

        let num_entries = 1;
        let max_slot = 9;
        for slot in 0..=max_slot {
            let entries = make_slot_entries_with_transactions(num_entries);
            let shreds = entries_to_test_shreds(
                &entries,
                slot,
                slot.saturating_sub(1),
                true, // is_full_slot
                0,    // version
            );
            blockstore.insert_shreds(shreds, false).unwrap();

            for transaction in entries.into_iter().flat_map(|entry| entry.transactions) {
                assert_eq!(transaction.signatures.len(), 1);
                blockstore
                    .write_transaction_status(
                        slot,
                        transaction.signatures[0],
                        transaction
                            .message
                            .static_account_keys()
                            .iter()
                            .map(|key| (key, true)),
                        TransactionStatusMeta::default(),
                        0,
                    )
                    .unwrap();
            }
        }
        assert!(!blockstore.special_columns_empty().unwrap());

        // Partially purge and ensure special columns are non-empty
        blockstore
            .purge_slots(0, max_slot - 5, PurgeType::Exact)
            .unwrap();
        assert!(!blockstore.special_columns_empty().unwrap());

        // Purge the rest and ensure the special columns are empty once again
        blockstore
            .purge_slots(0, max_slot, PurgeType::Exact)
            .unwrap();
        assert!(blockstore.special_columns_empty().unwrap());
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_purge_transaction_status_exact() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let max_slot = 9;

        // Test purge outside bounds
        clear_and_repopulate_transaction_statuses_for_test(&blockstore, max_slot);
        blockstore.purge_slots(10, 12, PurgeType::Exact).unwrap();

        let mut status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        for _ in 0..max_slot + 1 {
            let entry = status_entry_iterator.next().unwrap().0;
            assert!(entry.1 <= max_slot || entry.1 > 0);
        }
        assert_eq!(status_entry_iterator.next(), None);
        drop(status_entry_iterator);

        // Test purge inside written range
        clear_and_repopulate_transaction_statuses_for_test(&blockstore, max_slot);
        blockstore.purge_slots(2, 4, PurgeType::Exact).unwrap();

        let mut status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        for _ in 0..7 {
            // 7 entries remaining
            let entry = status_entry_iterator.next().unwrap().0;
            assert!(entry.1 < 2 || entry.1 > 4);
        }
        assert_eq!(status_entry_iterator.next(), None);
        drop(status_entry_iterator);

        // Purge up to but not including max_slot
        clear_and_repopulate_transaction_statuses_for_test(&blockstore, max_slot);
        blockstore
            .purge_slots(0, max_slot - 1, PurgeType::Exact)
            .unwrap();

        let mut status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        let entry = status_entry_iterator.next().unwrap().0;
        assert_eq!(entry.1, 9);
        assert_eq!(status_entry_iterator.next(), None);
        drop(status_entry_iterator);

        // Test purge all
        clear_and_repopulate_transaction_statuses_for_test(&blockstore, max_slot);
        blockstore.purge_slots(0, 22, PurgeType::Exact).unwrap();

        let mut status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        assert_eq!(status_entry_iterator.next(), None);
    }

    #[test]
    fn test_purge_transaction_history_exact_leader_uses_transactions() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot = 42;
        let entries = make_slot_entries_with_transactions(1);
        let accumulated_txs = entries
            .iter()
            .flat_map(|entry| entry.transactions.iter().cloned())
            .collect::<Vec<_>>();
        let expected_address_deletion_keys = accumulated_txs
            .iter()
            .map(|transaction| transaction.message.static_account_keys().len() as u64)
            .sum::<u64>();
        let address = entries[0].transactions[0].message.static_account_keys()[0];
        let shreds = entries_to_test_shreds(&entries, slot, slot - 1, true, 0);
        blockstore.insert_shreds(shreds, true).unwrap();
        let signatures = write_transaction_statuses_for_entries(&blockstore, slot, &entries);
        for signature in &signatures {
            blockstore
                .write_transaction_memos(signature, slot, "memo".to_string())
                .unwrap();
        }

        let error = blockstore
            .purge_transaction_history_for_replay_slot_exact(slot)
            .unwrap_err();
        assert!(matches!(
            error,
            BlockstoreError::TransactionHistoryPurgeUpdateParentNotFound(error_slot)
                if error_slot == slot
        ));

        let signature = signatures[0];
        assert!(
            blockstore
                .read_transaction_status((signature, slot))
                .unwrap()
                .is_some()
        );
        assert!(
            blockstore
                .read_transaction_memos(signature, slot)
                .unwrap()
                .is_some()
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get((address, slot, 0, signature))
                .unwrap()
                .is_some()
        );

        let stats = blockstore
            .purge_transaction_history_for_slot_transactions_exact(slot, &accumulated_txs)
            .unwrap();
        assert_eq!(stats.transactions_processed, signatures.len() as u64);
        assert_eq!(
            stats.deletion_keys_staged,
            signatures.len() as u64 * 2 + expected_address_deletion_keys
        );
        assert!(
            blockstore
                .read_transaction_status((signature, slot))
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .read_transaction_memos(signature, slot)
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get((address, slot, 0, signature))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_purge_transaction_history_exact_uses_update_parent_marker() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot = 104;
        let fixture = insert_complete_update_parent_slot(&blockstore, slot, 103, 100);
        for signature in fixture
            .pre_update_signatures
            .iter()
            .chain(&fixture.post_update_signatures)
        {
            blockstore
                .write_transaction_memos(signature, slot, "memo".to_string())
                .unwrap();
        }

        let stats = blockstore
            .purge_transaction_history_for_replay_slot_exact(slot)
            .unwrap();
        assert_eq!(
            stats.transactions_processed,
            fixture.pre_update_signatures.len() as u64
        );

        let pre_update_signature = fixture.pre_update_signatures[0];
        assert!(
            blockstore
                .read_transaction_status((pre_update_signature, slot))
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .read_transaction_memos(pre_update_signature, slot)
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get((fixture.pre_update_address, slot, 0, pre_update_signature))
                .unwrap()
                .is_none()
        );

        let post_update_signature = fixture.post_update_signatures[0];
        assert!(
            blockstore
                .read_transaction_status((post_update_signature, slot))
                .unwrap()
                .is_some()
        );
        assert!(
            blockstore
                .read_transaction_memos(post_update_signature, slot)
                .unwrap()
                .is_some()
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get((fixture.post_update_address, slot, 0, post_update_signature,))
                .unwrap()
                .is_some()
        );
    }

    #[test_case(false; "valid prefix")]
    #[test_case(true; "invalid prefix")]
    fn test_purge_update_parent_transaction_indexes(invalid_prefix: bool) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let slot = 104;
        let fixture = insert_complete_update_parent_slot(&blockstore, slot, 103, 100);
        if invalid_prefix {
            blockstore
                .data_shred_cf
                .put_bytes((slot, 0), &[1, 1, 1])
                .unwrap();
            assert!(
                blockstore
                    .get_slot_components_with_shred_info(slot, 0, true)
                    .is_err()
            );
        }
        let address_signature = (
            fixture.post_update_address,
            slot,
            0,
            fixture.post_update_signatures[0],
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get(address_signature)
                .unwrap()
                .is_some()
        );

        blockstore
            .purge_slots(slot, slot, PurgeType::Exact)
            .unwrap();
        assert!(
            blockstore
                .address_signatures_cf
                .get(address_signature)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_purge_switch_bank_without_original_block() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let history_slot = 103;
        let switch_slot = 104;
        let entries = make_slot_entries_with_transactions(1);
        let signature =
            write_transaction_statuses_for_entries(&blockstore, history_slot, &entries)[0];

        assert!(blockstore.meta(switch_slot).unwrap().is_none());
        let stats = blockstore
            .purge_transaction_history_for_slot_exact(switch_slot)
            .unwrap();
        assert_eq!(stats.transactions_processed, 0);
        assert_eq!(stats.deletion_keys_staged, 0);
        assert!(
            blockstore
                .read_transaction_status((signature, history_slot))
                .unwrap()
                .is_some()
        );
    }

    fn purge_exact(blockstore: &Blockstore, oldest_slot: Slot) {
        blockstore
            .purge_slots(0, oldest_slot - 1, PurgeType::Exact)
            .unwrap();
    }

    fn purge_compaction_filter(blockstore: &Blockstore, oldest_slot: Slot) {
        blockstore.db.set_oldest_slot(oldest_slot);
        blockstore.transaction_status_cf.compact();
    }

    #[test_case(purge_exact; "exact")]
    #[test_case(purge_compaction_filter; "compaction_filter")]
    fn test_purge_special_columns(purge: impl Fn(&Blockstore, Slot)) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let max_slot = 19;

        populate_transaction_statuses_for_test(&blockstore, 0, max_slot);

        let oldest_slot = 3;
        purge(&blockstore, oldest_slot);

        let status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        let mut count = 0;
        for ((_signature, slot), _value) in status_entry_iterator {
            assert!(slot >= oldest_slot);
            count += 1;
        }
        assert_eq!(count, max_slot - (oldest_slot - 1));

        clear_and_repopulate_transaction_statuses_for_test(&blockstore, max_slot);

        let oldest_slot = 12;
        purge(&blockstore, oldest_slot);

        let status_entry_iterator = blockstore
            .transaction_status_cf
            .iter(IteratorMode::Start)
            .unwrap();
        let mut count = 0;
        for ((_signature, slot), _value) in status_entry_iterator {
            assert!(slot >= oldest_slot);
            count += 1;
        }
        assert_eq!(count, max_slot - (oldest_slot - 1));
    }

    #[test]
    fn test_purge_special_columns_exact_no_sigs() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let slot = 1;
        let mut entries: Vec<Entry> = vec![];
        for x in 0..5 {
            let mut tx = Transaction::new_unsigned(Message::default());
            tx.signatures = vec![];
            entries.push(next_entry_mut(&mut Hash::default(), 0, vec![tx]));
            let mut tick = create_ticks(1, 0, hash(&serialize(&x).unwrap()));
            entries.append(&mut tick);
        }
        let shreds = entries_to_test_shreds(
            &entries,
            slot,
            slot - 1, // parent_slot
            true,     // is_full_slot
            0,        // version
        );
        blockstore.insert_shreds(shreds, false).unwrap();

        let mut write_batch = blockstore.get_write_batch();
        blockstore
            .purge_special_columns_exact(
                &mut write_batch,
                slot,
                slot + 1,
                /*fail_on_slot_error:*/ false,
            )
            .unwrap();
    }

    #[test]
    fn test_purge_transaction_memos_compaction_filter() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let oldest_slot = 5;

        fn random_signature() -> Signature {
            use rand::Rng;

            let mut key = [0u8; 64];
            rand::rng().fill(&mut key[..]);
            Signature::from(key)
        }

        blockstore
            .transaction_memos_cf
            .put(
                (random_signature(), oldest_slot - 1),
                &"this is a new memo in slot 4".to_string(),
            )
            .unwrap();
        blockstore
            .transaction_memos_cf
            .put(
                (random_signature(), oldest_slot),
                &"this is a memo in slot 5 ".to_string(),
            )
            .unwrap();

        // Purge at slot 0 should not affect any memos
        blockstore.db.set_oldest_slot(0);
        blockstore.transaction_memos_cf.compact();
        let num_memos = blockstore
            .transaction_memos_cf
            .iter(IteratorMode::Start)
            .unwrap()
            .count();
        assert_eq!(num_memos, 2);

        // Purge at oldest_slot without clean_slot_0 only purges the current memo at slot 4
        blockstore.db.set_oldest_slot(oldest_slot);
        blockstore.transaction_memos_cf.compact();
        let memos_iterator = blockstore
            .transaction_memos_cf
            .iter(IteratorMode::Start)
            .unwrap();
        let mut count = 0;
        for ((_signature, slot), _value) in memos_iterator {
            assert!(slot == 0 || slot >= oldest_slot);
            count += 1;
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn test_purge_slot_cleanup_chaining_missing_slot_meta() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let (shreds, _) = make_many_slot_entries(0, 10, 5);
        blockstore.insert_shreds(shreds, false).unwrap();

        assert!(matches!(
            blockstore
                .purge_slot_cleanup_chaining(11, &mut blockstore.insert_shreds_lock.lock().unwrap())
                .unwrap_err(),
            BlockstoreError::SlotUnavailable
        ));
    }

    #[test]
    fn test_purge_slot_cleanup_chaining() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let (shreds, _) = make_many_slot_entries(0, 10, 5);
        blockstore.insert_shreds(shreds, false).unwrap();
        let (slot_11, _) = make_slot_entries(11, 4, 5);
        blockstore.insert_shreds(slot_11, false).unwrap();
        let (slot_12, _) = make_slot_entries(12, 5, 5);
        blockstore.insert_shreds(slot_12, false).unwrap();
        blockstore
            .store_duplicate_slot(5, vec![1], vec![2])
            .unwrap();
        assert!(blockstore.has_duplicate_shreds_in_slot(5));

        let slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
        blockstore
            .purge_slot_cleanup_chaining(5, &mut blockstore.insert_shreds_lock.lock().unwrap())
            .unwrap();
        assert_ne!(
            slot_meta_topology_generation,
            blockstore.slot_meta_topology_generation()
        );

        assert!(!blockstore.has_duplicate_shreds_in_slot(5));
        let slot_meta = blockstore.meta(5).unwrap().unwrap();
        let expected_slot_meta = SlotMeta {
            slot: 5,
            // Only the next_slots should be preserved
            next_slots: smallvec::smallvec![6, 12],
            ..SlotMeta::default()
        };
        assert_eq!(slot_meta, expected_slot_meta);

        let parent_slot_meta = blockstore.meta(4).unwrap().unwrap();
        assert_eq!(parent_slot_meta.next_slots.as_slice(), &[11]);

        let child_slot_meta = blockstore.meta(6).unwrap().unwrap();
        assert_eq!(child_slot_meta.parent_slot.unwrap(), 5);

        let child_slot_meta = blockstore.meta(12).unwrap().unwrap();
        assert_eq!(child_slot_meta.parent_slot.unwrap(), 5);
    }

    #[test]
    fn test_send_manual_purge_request() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let (sender, receiver) = bounded(1);

        blockstore.set_roots(std::iter::once(&10)).unwrap();

        // Request before sender has been registered fails
        assert!(blockstore.send_manual_purge_request(5).is_err());

        blockstore.register_manual_purge_request_sender(sender.clone());

        // Request slot > max root fails
        assert!(blockstore.send_manual_purge_request(15).is_err());
        // Request slot < max root succeeds
        blockstore.send_manual_purge_request(5).unwrap();
        // Request to full channel fails
        assert!(blockstore.send_manual_purge_request(5).is_err());

        // Drain + drop the channel so next send fails but does not panic
        let _ = receiver.try_recv().unwrap();
        drop(receiver);
        assert!(blockstore.send_manual_purge_request(7).is_err());
    }

    #[test_case(
    |blockstore, slot, transaction| {
        blockstore.purge_transaction_history_for_slot_transactions_exact(
            slot,
            std::slice::from_ref(transaction),
        )
    };
    "provided transactions"
)]
    #[test_case(
    |blockstore, slot, _transaction| {
        blockstore.purge_transaction_history_for_replay_slot_exact(slot)
    };
    "replay prefix"
)]
    #[test_case(
    |blockstore, slot, _transaction| {
        blockstore.purge_transaction_history_for_slot_exact(slot)
    };
    "whole slot"
)]
    fn test_purge_loaded_addresses_with_invalid_log(
        purge: impl Fn(&Blockstore, Slot, &VersionedTransaction) -> Result<TransactionHistoryPurgeStats>,
    ) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot = 104;
        let fixture = insert_complete_update_parent_slot(&blockstore, slot, 103, 100);
        let signature = fixture.pre_update_signatures[0];

        // Select a transaction before UpdateParent so all three purge paths
        // include it.
        let (components, _, _) = blockstore
            .get_slot_components_with_shred_info(slot, 0, false)
            .unwrap();
        let transaction = components
            .into_iter()
            .filter_map(|component| match component {
                BlockComponent::EntryBatch(entries) => Some(entries),
                BlockComponent::BlockMarker(_) => None,
            })
            .flatten()
            .flat_map(|entry| entry.transactions)
            .find(|transaction| transaction.signatures.first() == Some(&signature))
            .unwrap();

        let loaded_addresses = LoadedAddresses {
            writable: vec![Pubkey::new_unique()],
            readonly: vec![Pubkey::new_unique()],
        };
        let static_keys = transaction.message.static_account_keys();

        blockstore
            .write_transaction_status(
                slot,
                signature,
                static_keys
                    .iter()
                    .map(|key| (key, true))
                    .chain(loaded_addresses.writable.iter().map(|key| (key, true)))
                    .chain(loaded_addresses.readonly.iter().map(|key| (key, false))),
                TransactionStatusMeta {
                    loaded_addresses: loaded_addresses.clone(),
                    log_messages: Some(vec!["example log".to_owned()]),
                    ..TransactionStatusMeta::default()
                },
                0,
            )
            .unwrap();
        blockstore
            .write_transaction_memos(&signature, slot, "memo".to_owned())
            .unwrap();

        // Append a log containing invalid UTF-8. Its outer framing is valid.
        let mut encoded = blockstore
            .transaction_status_cf
            .get_bytes((signature, slot))
            .unwrap()
            .unwrap();
        encoded.extend_from_slice(&[0x32, 0x01, 0xff]);
        blockstore
            .transaction_status_cf
            .put_bytes((signature, slot), &encoded)
            .unwrap();

        assert!(matches!(
            blockstore.read_transaction_status((signature, slot)),
            Err(BlockstoreError::ProtobufDecodeError(_)),
        ));
        assert_eq!(
            blockstore
                .read_transaction_loaded_addresses((signature, slot))
                .unwrap(),
            Some(loaded_addresses.clone()),
        );

        let indexed_addresses: Vec<_> = static_keys
            .iter()
            .chain(&loaded_addresses.writable)
            .chain(&loaded_addresses.readonly)
            .copied()
            .collect();

        // Establish that every index entry actually exists before purging.
        for address in &indexed_addresses {
            assert!(
                blockstore
                    .address_signatures_cf
                    .get((*address, slot, 0, signature))
                    .unwrap()
                    .is_some()
            );
        }

        purge(&blockstore, slot, &transaction).unwrap();

        assert!(
            blockstore
                .transaction_status_cf
                .get_bytes((signature, slot))
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .read_transaction_memos(signature, slot)
                .unwrap()
                .is_none()
        );
        for address in indexed_addresses {
            assert!(
                blockstore
                    .address_signatures_cf
                    .get((address, slot, 0, signature))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test_case(None, false; "missing metadata")]
    #[test_case(Some(vec![0x62, 0x01, 0x00]), false; "invalid writable address")]
    #[test_case(Some(vec![0x6a, 0x01, 0x00]), false; "invalid readonly address")]
    #[test_case(Some(vec![0x62, 0x20, 0x00]), true; "truncated address field")]
    fn test_purge_transaction_history_keeps_batch_uncommitted_on_error(
        invalid_metadata: Option<Vec<u8>>,
        expect_protobuf_error: bool,
    ) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let slot = 42;
        let entries = make_slot_entries_with_transactions(2);
        let transactions: Vec<_> = entries
            .into_iter()
            .flat_map(|entry| entry.transactions)
            .collect();
        assert_eq!(transactions.len(), 2);

        // Give both transactions static and loaded address-index entries,
        // along with a status record and memo.
        for (index, transaction) in transactions.iter().enumerate() {
            let signature = transaction.signatures[0];
            let loaded_addresses = LoadedAddresses {
                writable: vec![Pubkey::new_unique()],
                readonly: vec![Pubkey::new_unique()],
            };

            blockstore
                .write_transaction_status(
                    slot,
                    signature,
                    transaction
                        .message
                        .static_account_keys()
                        .iter()
                        .map(|key| (key, true))
                        .chain(loaded_addresses.writable.iter().map(|key| (key, true)))
                        .chain(loaded_addresses.readonly.iter().map(|key| (key, false))),
                    TransactionStatusMeta {
                        loaded_addresses: loaded_addresses.clone(),
                        ..TransactionStatusMeta::default()
                    },
                    index,
                )
                .unwrap();
            blockstore
                .write_transaction_memos(&signature, slot, "memo".to_owned())
                .unwrap();

            assert_eq!(
                blockstore
                    .read_transaction_loaded_addresses((signature, slot))
                    .unwrap(),
                Some(loaded_addresses),
            );
        }

        // Only the second transaction is invalid. Deletions for the first
        // transaction will already have been staged when this is encountered.
        let second_index = (transactions[1].signatures[0], slot);
        match invalid_metadata {
            Some(bytes) => blockstore
                .transaction_status_cf
                .put_bytes(second_index, &bytes)
                .unwrap(),
            None => blockstore
                .transaction_status_cf
                .delete(second_index)
                .unwrap(),
        }

        // Snapshot the three columns this purge modifies, after introducing
        // the failure condition.
        let snapshot = || {
            (
                blockstore
                    .transaction_status_cf
                    .iter(IteratorMode::Start)
                    .unwrap()
                    .collect::<Vec<_>>(),
                blockstore
                    .transaction_memos_cf
                    .iter(IteratorMode::Start)
                    .unwrap()
                    .collect::<Vec<_>>(),
                blockstore
                    .address_signatures_cf
                    .iter(IteratorMode::Start)
                    .unwrap()
                    .collect::<Vec<_>>(),
            )
        };
        let before = snapshot();

        let error = blockstore
            .purge_transaction_history_for_slot_transactions_exact(slot, &transactions)
            .unwrap_err();

        if expect_protobuf_error {
            assert!(matches!(error, BlockstoreError::ProtobufDecodeError(_)));
        } else {
            assert!(matches!(error, BlockstoreError::MissingTransactionMetadata));
        }

        assert_eq!(snapshot(), before);
    }
}
