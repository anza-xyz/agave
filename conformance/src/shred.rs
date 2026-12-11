//! Shred parse conformance harness.
//!
//! Drives Agave's Blockstore pipeline (pre-filter -> parse -> FEC/recovery ->
//! deshred -> tick verify) and emits `ShredParseEffects` to diff against
//! Firedancer. Signature and PoH checks are not run; the fuzzer re-proofs each
//! FEC set, so Merkle roots derive normally from the shred bytes.
//!
//! A block gets a verdict only when it is whole and every block between it and
//! the root is whole too. Such a block is rejected when the blockstore marked
//! its slot dead, or when replay would start it and one of replay's checks
//! fails. Everything else is accepted.

use {
    agave_feature_set::FeatureSet,
    agave_shred_wire_format::constants::{CODING_SHREDS_PER_FEC_BLOCK, DATA_SHREDS_PER_FEC_BLOCK},
    agave_transaction_view::transaction_view::SanitizedTransactionView,
    prost::Message,
    protosol::protos::{BlockParseResult, FecSetParseResult, ShredParseContext, ShredParseEffects},
    solana_account::{AccountSharedData, state_traits::StateMutWincode as _},
    solana_accounts_db::{
        accounts::Accounts,
        accounts_db::{ACCOUNTS_DB_CONFIG_FOR_TESTING, AccountsDb, AccountsDbConfig},
        ancestors::Ancestors,
    },
    solana_clock::{DEFAULT_HASHES_PER_TICK_400_MS, DEFAULT_TICKS_PER_SLOT, Slot},
    solana_entry::block_component::{
        BlockComponent, BlockFinalizationCert, BlockFooterV1, BlockMarkerV1, ParsedBlockComponent,
        VersionedBlockFooter, VersionedBlockHeader, VersionedBlockMarker,
    },
    solana_epoch_schedule::EpochSchedule,
    solana_hash::Hash,
    solana_ledger::{
        blockstore::{Blockstore, BlockstoreInsertionMetrics, PurgeType},
        blockstore_meta::{BlockLocation, SlotMeta},
        blockstore_processor::{set_alpenglow_ticks, verify_ticks},
        shred::{
            Shred,
            filter::{ShredFilterContext, ShredRecoveryContext, new_dummy_retransmit_sender},
            wire,
        },
    },
    solana_message::AccountKeys,
    solana_rent::Rent,
    solana_runtime::{
        bank::{Bank, BankFieldsToDeserialize, BankRc, MAX_ALPENGLOW_VOTE_ACCOUNTS},
        block_component_processor::BlockComponentProcessor,
        epoch_stakes::VersionedEpochStakes,
        leader_schedule_utils::leader_slot_index,
    },
    solana_runtime_transaction::{
        runtime_transaction::RuntimeTransaction, transaction_limits::validate_account_locks,
    },
    solana_sdk_ids::sysvar,
    solana_signer_store::{Decoded, decode},
    solana_svm::conformance::fd_hash::fd_hash_or_zero,
    solana_transaction::sanitized::MessageHash,
    std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, HashMap},
        ffi::c_int,
        num::NonZeroUsize,
        path::{Path, PathBuf},
        sync::{Arc, atomic::Ordering},
    },
};

thread_local! {
    // Reused across inputs; opening RocksDB per input was ~20% of harness runtime.
    static SHRED_BLOCKSTORE: RefCell<Option<(Blockstore, LedgerGuard)>> = const { RefCell::new(None) };
    // Counts inputs handled on this thread, used to decide when to reopen the blockstore.
    static SHRED_BLOCKSTORE_INPUT_COUNT: Cell<u64> = const { Cell::new(0) };
}

// purge_slots() deletes covered SST files, including state flushed since prior
// calls, so reuse should reach a steady state rather than degrade indefinitely.
// Even so, benchmarks favored recreating the DB every 128 inputs: every input
// was 8x slower, and never reopening was 2.6x slower.
const BLOCKSTORE_REOPEN_EVERY: u64 = 128;

// Removes the ledger dir on clean exit; dirs leaked by an aborted process are swept by open_ledger.
struct LedgerGuard(PathBuf);

impl Drop for LedgerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// Open a reused blockstore in a PID-named dir, first sweeping dirs left by dead (aborted) processes.
fn open_ledger() -> (Blockstore, LedgerGuard) {
    let root = std::env::temp_dir().join("agave_conformance_shred");
    let proc_root = Path::new("/proc");
    if proc_root.is_dir()
        && let Ok(entries) = std::fs::read_dir(&root)
    {
        for entry in entries.flatten() {
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.split('-').next()?.parse::<u32>().ok())
                && !proc_root.join(pid.to_string()).exists()
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let dir = root.join(format!(
        "{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if let Err(err) = std::fs::remove_dir_all(&dir)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        panic!("remove stale ledger dir {}: {err}", dir.display());
    }
    std::fs::create_dir_all(&dir).expect("create ledger dir");
    let blockstore = Blockstore::open(&dir).expect("blockstore open");
    (blockstore, LedgerGuard(dir))
}

pub fn execute_shred_parse(ctx: &ShredParseContext) -> ShredParseEffects {
    let shred_version = ctx.shred_version as u16;
    let root_slot: Slot = ctx.root_slot;

    let mut effects = ShredParseEffects {
        block_parse_result: BlockParseResult::Accepted as i32,
        shred_results: Vec::with_capacity(ctx.shreds.len()),
        fec_set_results: Vec::new(),
    };

    // Bank at the root slot: drives the filter/recovery slot bounds, verify_ticks
    // tick params, and the dup feature gate.
    // FD: resolver + sched config (shred_version, advance_slot_old(root_slot)).
    let mut feature_set = FeatureSet::default();
    feature_set.activate(&agave_feature_set::alpenglow::id(), 0);
    // A block may switch parent with an UpdateParent.
    feature_set.activate(&agave_feature_set::alpenglow_fast_leader_handover::id(), 0);
    // Firedancer always enforces SIMD-0504. Shred features start one epoch
    // after they are activated, which is slot 32 here.
    feature_set.activate(&agave_feature_set::stricter_shred_validation::id(), 0);
    feature_set.activate(&agave_feature_set::enforce_correct_proof_size::id(), 0);
    let bank = build_root_bank(root_slot, feature_set);
    set_alpenglow_ticks(&bank);

    // Step 1: parse each shred; record whether it's a chained Merkle shred.
    // FD: fd_shred_parse + fd_shred_is_chained. should_discard_shred only gates accumulation.
    let mut filter = ShredFilterContext::new(bank.clone(), shred_version);
    let mut parsed: Vec<Shred> = Vec::with_capacity(ctx.shreds.len());
    for entry in &ctx.shreds {
        let payload = entry.as_slice();
        let parsed_shred = Shred::new_from_serialized_shred(entry.clone()).ok();
        let parses_as_chained = parsed_shred
            .as_ref()
            .is_some_and(|shred| shred.chained_merkle_root().is_ok());
        effects.shred_results.push(parses_as_chained);
        if !filter.should_discard_shred(payload)
            && let Some(shred) = parsed_shred
        {
            parsed.push(shred);
        }
    }

    // FEC accumulate / recover / dedup in an ephemeral blockstore.
    // FD: fd_fec_resolver_add_shred.
    // Reuse the thread-local blockstore (emptied between inputs), reopening it fresh every BLOCKSTORE_REOPEN_EVERY inputs.
    let inputs_seen = SHRED_BLOCKSTORE_INPUT_COUNT.with(|count| {
        let current = count.get();
        count.set(current.wrapping_add(1));
        current
    });
    let cached = SHRED_BLOCKSTORE.with(|cache| cache.borrow_mut().take());
    let (blockstore, ledger) = match cached {
        Some((blockstore, ledger)) if !inputs_seen.is_multiple_of(BLOCKSTORE_REOPEN_EVERY) => {
            blockstore
                .purge_slots(0, u64::MAX, PurgeType::Exact)
                .expect("blockstore reset");
            (blockstore, ledger)
        }
        stale => {
            // Dropping closes the old DB and deletes its directory, which must finish before reopening the same path.
            drop(stale);
            open_ledger()
        }
    };
    let retransmit_sender = new_dummy_retransmit_sender();
    let mut recovery = ShredRecoveryContext::new(bank.clone(), shred_version);
    let mut metrics = BlockstoreInsertionMetrics::default();
    // Purging does not reset what the blockstore keeps in memory: its root, which it
    // checks named parents against, and its cache of shred parents.
    blockstore.max_root.store(root_slot, Ordering::Relaxed);
    blockstore
        .update_parent_shred_parent_cache
        .lock()
        .unwrap()
        .clear();
    let mut slots: Vec<Slot> = parsed.iter().map(Shred::slot).collect();
    slots.sort_unstable();
    slots.dedup();
    {
        let mut pinnable_slice = blockstore.new_pinnable_slice();
        let mut write_batch = blockstore.get_write_batch();
        // Complete recovery for each shred before inserting the next one.
        for shred in parsed {
            let Ok((_, tasks)) = blockstore.insert_shreds_with_recovered(
                [(
                    shred,
                    /*is_repaired:*/ false,
                    BlockLocation::Original,
                    None,
                )],
                &mut [],
                &retransmit_sender,
                recovery.stricter_shred_validation_from(),
                &mut pinnable_slice,
                &mut write_batch,
                &mut metrics,
            ) else {
                continue;
            };
            let mut recovered_batches: Vec<_> = tasks
                .into_iter()
                .filter_map(|task| blockstore.recover_shreds_from_task(task, &mut recovery))
                .collect();
            if !recovered_batches.is_empty() {
                let _ = blockstore.insert_shreds_with_recovered(
                    std::iter::empty(),
                    &mut recovered_batches,
                    &retransmit_sender,
                    recovery.stricter_shred_validation_from(),
                    &mut pinnable_slice,
                    &mut write_batch,
                    &mut metrics,
                );
            }
        }
    }

    // Slots whose reported sets reach the end of the slot, with the parent their shreds name.
    let mut whole: Vec<(Slot, Slot)> = Vec::new();
    // The root's block id is not given: use the one named by the first block built on the root.
    let mut root_id: Option<Hash> = None;

    // Emit one result per completed FEC set.
    // FD: capture_completed_fec + reasm pop -> fec_set_results.
    for &slot in &slots {
        let data_shreds = blockstore
            .get_data_shreds_for_slot(slot, 0)
            .unwrap_or_default();
        let mut by_fec: BTreeMap<u32, Vec<Shred>> = BTreeMap::new();
        for shred in data_shreds {
            by_fec.entry(shred.fec_set_index()).or_default().push(shred);
        }

        // Mirror FD reasm: deliver the contiguous chain-validated prefix from index 0, up to the set that ends the slot.
        // Without a complete index-0 set nothing links to the parent: the sets stay orphaned and yield no result.
        let has_complete_set0 = by_fec
            .get(&0)
            .is_some_and(|group| group.len() == DATA_SHREDS_PER_FEC_BLOCK);
        if !has_complete_set0 {
            continue;
        }

        let mut expected_index = 0u32;
        let mut prev_merkle_root: Option<Vec<u8>> = None;
        let mut ends_batch = false;
        for (fec_set_index, mut group) in by_fec {
            if group.len() != DATA_SHREDS_PER_FEC_BLOCK || fec_set_index != expected_index {
                break;
            }
            group.sort_unstable_by_key(Shred::index);
            let first = &group[0];
            let parent = first.parent().unwrap_or(slot);
            // FD: fd_shred_merkle_root(base_data), derived from the proof bytes.
            let (Ok(merkle_root), Ok(chained_merkle_root)) =
                (first.merkle_root(), first.chained_merkle_root())
            else {
                break;
            };
            let merkle_root = merkle_root.to_bytes().to_vec();
            let chained_merkle_root = chained_merkle_root.to_bytes().to_vec();
            if let Some(previous) = &prev_merkle_root
                && chained_merkle_root != *previous
            {
                break;
            }
            // Concatenate each data shred's data region (matches FD; not deshred,
            // which requires the set to end on a DATA_COMPLETE boundary).
            let mut payload = Vec::new();
            for shred in &group {
                if let Ok(data) = wire::get_data(shred.payload()) {
                    payload.extend_from_slice(data);
                }
            }

            prev_merkle_root = Some(merkle_root.clone());
            expected_index = expected_index.saturating_add(DATA_SHREDS_PER_FEC_BLOCK as u32);

            effects.fec_set_results.push(FecSetParseResult {
                completed: true,
                merkle_root,
                chained_merkle_root,
                payload_hash: fd_hash_or_zero(&payload),
                slot,
                fec_set_index,
                parent_offset: slot.saturating_sub(parent) as u32,
                shred_version: ctx.shred_version,
                num_data_shreds: group.len() as u32,
                // FD reconstructs + reports 32 coding; mirror that fixed count.
                num_coding_shreds: CODING_SHREDS_PER_FEC_BLOCK as u32,
            });

            // An UpdateParent counts only when the set before it ends a batch.
            if fec_set_index == 0 || ends_batch {
                root_id = root_id.or_else(|| root_block_id(first, parent, root_slot));
            }
            ends_batch = group.last().is_some_and(Shred::data_complete);
            if group.last().is_some_and(Shred::last_in_slot) {
                whole.push((slot, parent));
                break;
            }
        }
    }

    // Only a whole block that builds on the root through whole blocks gets a verdict.
    let mut chained: Vec<Slot> = vec![root_slot];
    let mut replayed: Vec<Slot> = Vec::new();
    for (slot, shred_parent) in whole {
        let Some(meta) = blockstore.meta(slot).ok().flatten() else {
            continue;
        };
        let Some(parent) = meta.parent_slot else {
            continue;
        };
        // The block builds on the parent its shreds name, or on the one its UpdateParent names.
        if !chained.contains(&shred_parent) && !chained.contains(&parent) {
            continue;
        }
        chained.push(slot);
        if blockstore.is_dead(slot) {
            effects.block_parse_result = BlockParseResult::RejectedInvalidHeader as i32;
            continue;
        }
        // Replay starts a block once its parent is replayed and has the block id the block names;
        // a child of slot 0 is started whatever it names. Mirrors the startup replay of whole
        // blocks, `process_next_slots` in ledger/src/blockstore_processor.rs.
        // A block with no header and no UpdateParent names no parent block and is never started.
        let expected_parent_id = meta.parent_block_id.to_hash();
        if expected_parent_id == Hash::default() && !meta.has_update_parent() {
            continue;
        }
        let parent_id = if parent == root_slot {
            root_id
        } else if replayed.contains(&parent) {
            blockstore.get_block_id(parent).ok().flatten()
        } else {
            None
        };
        if parent != 0 && parent_id != Some(expected_parent_id) {
            continue;
        }
        if replay_slot(&blockstore, &bank, slot, parent, &meta).is_ok() {
            replayed.push(slot);
        } else {
            effects.block_parse_result = BlockParseResult::RejectedInvalidHeader as i32;
        }
    }

    // `purge_slots` uses an exclusive RocksDB range end and cannot clear slot
    // `u64::MAX`, so do not cache a blockstore that has seen that slot.
    if slots.last().copied() == Some(u64::MAX) {
        drop(blockstore);
        drop(ledger);
    } else {
        // Return the blockstore to the thread-local for reuse on the next input.
        SHRED_BLOCKSTORE.with(|cache| *cache.borrow_mut() = Some((blockstore, ledger)));
    }

    effects
}

/// The root's block id, if the FEC set that starts with `shred` names it: in the header of a
/// block whose shreds name the root as parent, or in an UpdateParent to the root.
/// Same parse as the blockstore's `ParentInfo::maybe_parse_block_header`.
fn root_block_id(shred: &Shred, shred_parent: Slot, root_slot: Slot) -> Option<Hash> {
    let data = shred.data().ok()?;
    if !BlockComponent::infer_is_block_marker(data)? {
        return None;
    }
    let component: BlockComponent = wincode::deserialize(data).ok()?;
    let marker = component.as_marker()?;
    if shred.index() != 0 {
        let update_parent = marker.as_update_parent()?;
        return (update_parent.new_parent_slot == root_slot)
            .then(|| update_parent.new_parent_block_id.to_hash());
    }
    let VersionedBlockMarker::V1(marker) = marker;
    let VersionedBlockHeader::V1(header) = marker.as_block_header()?;
    (shred_parent == root_slot).then(|| header.parent_block_id.to_hash())
}

/// Replay also checks a footer's signatures and stake, which no fuzz input passes.
/// Only its signer bitmaps are decoded, the way replay decodes them.
fn signer_bitmaps_decode(footer: &VersionedBlockFooter) -> bool {
    let VersionedBlockFooter::V1(BlockFooterV1 {
        bank_hash: _,
        block_producer_time_nanos: _,
        block_user_agent: _,
        block_final_cert,
        skip_reward_cert,
        notar_reward_cert,
    }) = footer;
    let (final_aggregate, notar_aggregate) = match block_final_cert {
        Some(BlockFinalizationCert {
            slot: _,
            block_id: _,
            final_aggregate,
            notar_aggregate,
        }) => (Some(final_aggregate), notar_aggregate.as_ref()),
        None => (None, None),
    };
    [
        final_aggregate.map(|votes| votes.bitmap()),
        notar_aggregate.map(|votes| votes.bitmap()),
        skip_reward_cert.as_ref().map(|cert| cert.to_bitmap()),
        notar_reward_cert.as_ref().map(|cert| cert.bitmap()),
    ]
    .into_iter()
    .flatten()
    .all(|bitmap| {
        matches!(
            decode(bitmap, MAX_ALPENGLOW_VOTE_ACCOUNTS),
            Ok(Decoded::Base2(_))
        )
    })
}

/// The checks of `confirm_slot` that need no bank state, from where replay starts in the slot.
/// PoH, signatures and execution are not run.
fn replay_slot(
    blockstore: &Blockstore,
    bank: &Bank,
    slot: Slot,
    parent_slot: Slot,
    meta: &SlotMeta,
) -> Result<(), Box<dyn std::error::Error>> {
    // Replay skips what comes before an UpdateParent.
    let start = u64::from(meta.replay_fec_set_index);
    let (components, _, slot_full) =
        blockstore.get_slot_component_views_with_shred_info(slot, start, false)?;
    let replay_starts_at_update_parent = bank.feature_set.snapshot().alpenglow_fast_leader_handover
        && leader_slot_index(slot) == 0
        && meta.has_update_parent();
    let mut processor = BlockComponentProcessor::default();
    let last_entry_batch_index = components
        .iter()
        .rposition(|component| matches!(component, ParsedBlockComponent::EntryBatch(_)));
    let last_index = components.len().checked_sub(1);
    let mut tick_hash_count = 0u64;

    for (ix, component) in components.into_iter().enumerate() {
        let is_final = slot_full && Some(ix) == last_index;
        match component {
            ParsedBlockComponent::EntryBatch(entries) => {
                processor.on_entry_batch(&entries, is_final)?;
                // Mirror FD's fd_sched_parse_txn: reject non-sanitizable, duplicate-account, or over-MTU txns.
                // The MTU depends on the transaction version, as in `Bank::verify_transaction`.
                for tx in entries.iter().flat_map(|entry| &entry.transactions) {
                    let bad_locks = bank
                        .get_transaction_account_lock_limits()
                        .for_version(tx.version().into())
                        .and_then(|limit| {
                            validate_account_locks(
                                AccountKeys::new(tx.static_account_keys(), None),
                                limit,
                            )
                        })
                        .is_err();
                    let invalid_tx = match (*tx).clone().sanitize() {
                        Ok(view) => RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(
                            view,
                            MessageHash::Compute,
                        )
                        .is_err(),
                        Err(_) => true,
                    };
                    if invalid_tx || bad_locks {
                        return Err("invalid transaction".into());
                    }
                }
                let slot_full = slot_full && Some(ix) == last_entry_batch_index;
                verify_ticks(
                    bank,
                    bank.tick_height(),
                    &entries,
                    slot_full,
                    &mut tick_hash_count,
                )?;
            }
            ParsedBlockComponent::BlockMarker(VersionedBlockMarker::V1(marker)) => match marker {
                BlockMarkerV1::BlockHeader(header) => {
                    processor.on_header(header.inner(), parent_slot)?
                }
                BlockMarkerV1::UpdateParent(update_parent) => processor.on_update_parent(
                    slot,
                    update_parent.inner(),
                    replay_starts_at_update_parent,
                )?,
                BlockMarkerV1::BlockFooter(footer) => {
                    processor.on_footer_stage()?;
                    if !signer_bitmaps_decode(footer.inner()) {
                        return Err("invalid signer bitmap".into());
                    }
                }
            },
        }
        if is_final {
            processor.on_final()?;
        }
    }
    Ok(())
}

/// Minimal bank at `root_slot` with the caller-provided `feature_set`: supplies
/// the filter/recovery slot bounds, verify_ticks tick params (one slot of ticks,
/// PoH off), and the dup feature gate. Only the rent sysvar is stored, which
/// new_for_txn_tests requires.
fn build_root_bank(root_slot: Slot, feature_set: FeatureSet) -> Arc<Bank> {
    let epoch_schedule = EpochSchedule::default();
    let epoch = epoch_schedule.get_epoch(root_slot);
    let parent_slot = root_slot.saturating_sub(1);

    let bank_rc = BankRc::new(create_accounts_db());
    let bank_id = bank_rc.next_bank_id();
    let rent_account = AccountSharedData::new_data(1, &Rent::default(), &sysvar::id()).unwrap();
    bank_rc.accounts.store_accounts(
        (parent_slot, &[(sysvar::rent::id(), rent_account)][..]),
        bank_id,
        None,
        &Ancestors::default(),
    );
    bank_rc.accounts.accounts_db.add_root(bank_id);

    let epoch_stakes = [epoch, epoch.saturating_add(1)]
        .into_iter()
        .map(|key| {
            (
                key,
                VersionedEpochStakes::new_for_tests(HashMap::default(), key),
            )
        })
        .collect();

    let fields = BankFieldsToDeserialize {
        parent_slot,
        tick_height: DEFAULT_TICKS_PER_SLOT.saturating_mul(root_slot),
        max_tick_height: DEFAULT_TICKS_PER_SLOT.saturating_mul(root_slot.saturating_add(1)),
        // Fixtures are generated with 400ms slots.
        hashes_per_tick: Some(DEFAULT_HASHES_PER_TICK_400_MS),
        ticks_per_slot: DEFAULT_TICKS_PER_SLOT,
        slot: root_slot,
        block_height: root_slot,
        epoch_schedule,
        ..BankFieldsToDeserialize::default()
    };

    Arc::new(Bank::new_for_txn_tests(
        bank_rc,
        fields,
        feature_set,
        epoch_stakes,
    ))
}

fn create_accounts_db() -> Accounts {
    let single_thread = NonZeroUsize::new(1).unwrap();
    let accounts_db_config = AccountsDbConfig {
        num_background_threads: Some(single_thread),
        read_cache_num_shards: Some(2),
        skip_initial_hash_calc: true,
        ..ACCOUNTS_DB_CONFIG_FOR_TESTING
    };
    Accounts::new(Arc::new(AccountsDb::new_for_tests_with_config(
        vec![],
        accounts_db_config,
    )))
}

/// Conformance harness entry point for shred parsing.
///
/// Decodes a protobuf-encoded `ShredParseContext` from the input buffer, runs
/// the shred pipeline, and writes the protobuf-encoded `ShredParseEffects` into
/// the output buffer. A zero-length input decodes to the default context.
///
/// Returns `1` on success and `0` on failure (null `out_ptr`/`out_psz`, null
/// `in_ptr` with non-zero `in_sz`, undecodable input, or an output buffer that
/// is too small).
///
/// # Safety
///
/// `out_ptr` must point to writable memory of at least `*out_psz` bytes, which
/// need not be initialized, and `out_psz` must be a valid, aligned pointer to a
/// `u64`. `in_ptr` must point to `in_sz` readable bytes, or may be null when
/// `in_sz` is 0. On success, `*out_psz` is updated to the number of bytes
/// written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sol_compat_shred_parse_v1(
    out_ptr: *mut u8,
    out_psz: *mut u64,
    in_ptr: *const u8,
    in_sz: u64,
) -> c_int {
    if out_ptr.is_null() || out_psz.is_null() {
        return 0;
    }
    let in_slice = if in_sz == 0 {
        &[]
    } else if in_ptr.is_null() {
        return 0;
    } else {
        let Ok(in_len) = usize::try_from(in_sz) else {
            return 0;
        };
        unsafe { std::slice::from_raw_parts(in_ptr, in_len) }
    };
    let Ok(context) = ShredParseContext::decode(in_slice) else {
        return 0;
    };

    let effects = execute_shred_parse(&context);
    let out_vec = effects.encode_to_vec();
    if out_vec.len() as u64 > unsafe { *out_psz } {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(out_vec.as_ptr(), out_ptr, out_vec.len());
        *out_psz = out_vec.len() as u64;
    }
    1
}
