//! Shred parse conformance harness.
//!
//! Only whole blocks (every FEC set from 0 through `LAST_IN_SLOT`) with
//! whole ancestry to the root get a verdict: rejected if the slot is dead
//! or fails replay's stateless checks, accepted otherwise.

use {
    agave_feature_set::FeatureSet,
    agave_shred_wire_format::constants::{CODING_SHREDS_PER_FEC_BLOCK, DATA_SHREDS_PER_FEC_BLOCK},
    agave_transaction_view::transaction_view::SanitizedTransactionView,
    prost::Message,
    protosol::protos::{BlockParseResult, FecSetParseResult, ShredParseContext, ShredParseEffects},
    solana_account::{AccountSharedData, state_traits::StateMutWincode as _},
    solana_accounts_db::ancestors::Ancestors,
    solana_clock::{DEFAULT_HASHES_PER_TICK_400_MS, DEFAULT_TICKS_PER_SLOT, Slot},
    solana_entry::block_component::{ParsedBlockComponent, VersionedBlockFooter},
    solana_epoch_schedule::EpochSchedule,
    solana_hash::Hash,
    solana_ledger::{
        blockstore::{Blockstore, BlockstoreInsertionMetrics, PurgeType, parse_parent_marker},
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
        runtime_transaction::RuntimeTransaction,
        transaction_limits::{validate_account_count, validate_unique_account_keys},
    },
    solana_sdk_ids::sysvar,
    solana_signer_store::{Decoded, decode},
    solana_svm::conformance::fd_hash::fd_hash_or_zero,
    solana_transaction::sanitized::MessageHash,
    std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        ffi::c_int,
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

    let mut feature_set = FeatureSet::default();
    feature_set.activate(&agave_feature_set::alpenglow::id(), 0);
    feature_set.activate(&agave_feature_set::alpenglow_fast_leader_handover::id(), 0);
    // Shred features take effect one epoch after activation (slot 32).
    feature_set.activate(&agave_feature_set::stricter_shred_validation::id(), 0);
    feature_set.activate(&agave_feature_set::enforce_correct_proof_size::id(), 0);
    let bank = build_root_bank(root_slot, feature_set);
    set_alpenglow_ticks(&bank);

    let mut filter = ShredFilterContext::new(bank.clone(), shred_version);
    let mut parsed: Vec<Shred> = Vec::with_capacity(ctx.shreds.len());
    for entry in &ctx.shreds {
        let parsed_shred = Shred::new_from_serialized_shred(entry.clone()).ok();
        let parses_as_chained = parsed_shred
            .as_ref()
            .is_some_and(|shred| shred.chained_merkle_root().is_ok());
        effects.shred_results.push(parses_as_chained);
        if !filter.should_discard_shred(entry)
            && let Some(shred) = parsed_shred
        {
            parsed.push(shred);
        }
    }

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
            // Close the old database before reopening the same path.
            drop(stale);
            open_ledger()
        }
    };
    let retransmit_sender = new_dummy_retransmit_sender();
    let mut recovery = ShredRecoveryContext::new(bank.clone(), shred_version);
    let mut metrics = BlockstoreInsertionMetrics::default();
    // Purging leaves the in-memory root and shred-parent cache intact.
    blockstore.max_root.store(root_slot, Ordering::Relaxed);
    blockstore
        .update_parent_shred_parent_cache
        .lock()
        .unwrap()
        .clear();
    let saw_max_slot = parsed.iter().any(|shred| shred.slot() == u64::MAX);
    {
        let mut pinnable_slice = blockstore.new_pinnable_slice();
        let mut write_batch = blockstore.get_write_batch();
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

    // Whole slots, with the parent their shreds name.
    let mut whole: Vec<(Slot, Slot, SlotMeta)> = Vec::new();
    // Infer the root block id from the first reported marker naming it.
    let mut root_id: Option<Hash> = None;

    for (slot, meta) in blockstore
        .slot_meta_iterator(0)
        .expect("blockstore slot meta iterator")
    {
        let consumed = usize::try_from(meta.consumed).unwrap_or(usize::MAX);
        if consumed < DATA_SHREDS_PER_FEC_BLOCK {
            continue;
        }
        let data_shreds = blockstore
            .get_data_shreds_for_slot(slot, 0)
            .expect("blockstore data shreds");
        let prefix = &data_shreds[..consumed.min(data_shreds.len())];

        let mut ends_batch = false;
        for group in prefix.as_chunks::<DATA_SHREDS_PER_FEC_BLOCK>().0 {
            let first = &group[0];
            let fec_set_index = first.fec_set_index();
            let parent = first.parent().unwrap_or(slot);
            let (Ok(merkle_root), Ok(chained_merkle_root)) =
                (first.merkle_root(), first.chained_merkle_root())
            else {
                break;
            };
            // Concatenate raw shred data; sets need not end on DATA_COMPLETE.
            let mut payload = Vec::new();
            for shred in group {
                if let Ok(data) = wire::get_data(shred.payload()) {
                    payload.extend_from_slice(data);
                }
            }

            effects.fec_set_results.push(FecSetParseResult {
                completed: true,
                merkle_root: merkle_root.to_bytes().to_vec(),
                chained_merkle_root: chained_merkle_root.to_bytes().to_vec(),
                payload_hash: fd_hash_or_zero(&payload),
                slot,
                fec_set_index,
                parent_offset: slot.saturating_sub(parent) as u32,
                shred_version: ctx.shred_version,
                num_data_shreds: group.len() as u32,
                num_coding_shreds: CODING_SHREDS_PER_FEC_BLOCK as u32,
            });

            // An UpdateParent counts only when the set before it ends a batch.
            if fec_set_index == 0 || ends_batch {
                root_id = root_id.or_else(|| root_block_id(first, parent, root_slot));
            }
            ends_batch = group.last().is_some_and(Shred::data_complete);
            if group.last().is_some_and(Shred::last_in_slot) {
                whole.push((slot, parent, meta));
                break;
            }
        }
    }

    let mut chained: Vec<Slot> = vec![root_slot];
    let mut replayed: Vec<Slot> = Vec::new();
    for (slot, shred_parent, meta) in whole {
        let Some(parent) = meta.parent_slot else {
            continue;
        };
        // The shred parent or the UpdateParent parent may link it.
        if !chained.contains(&shred_parent) && !chained.contains(&parent) {
            continue;
        }
        chained.push(slot);
        if blockstore.is_dead(slot) {
            effects.block_parse_result = BlockParseResult::RejectedInvalidHeader as i32;
            continue;
        }
        // A block that names no parent block is never started.
        let expected_parent_id = meta.parent_block_id.to_hash();
        if expected_parent_id == Hash::default() && !meta.has_update_parent() {
            continue;
        }
        let parent_id = if parent == root_slot {
            root_id
        } else if replayed.contains(&parent) {
            blockstore
                .get_block_id(parent)
                .expect("blockstore block id")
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

    // purge_slots excludes u64::MAX, so do not cache that database.
    if saw_max_slot {
        drop(blockstore);
        drop(ledger);
    } else {
        SHRED_BLOCKSTORE.with(|cache| *cache.borrow_mut() = Some((blockstore, ledger)));
    }

    effects
}

fn root_block_id(shred: &Shred, shred_parent: Slot, root_slot: Slot) -> Option<Hash> {
    let is_header = shred.index() == 0;
    let parent_block = parse_parent_marker(shred.data().ok()?, is_header)?;
    let matches_root = if is_header {
        shred_parent == root_slot
    } else {
        parent_block.slot == root_slot
    };
    matches_root.then(|| parent_block.block_id.to_hash())
}

// Clock, stake, and signature checks are not run; check Base2 bitmaps.
fn signer_bitmaps_decode(footer: &VersionedBlockFooter) -> bool {
    let VersionedBlockFooter::V1(footer) = footer;
    let final_cert = footer.block_final_cert.as_ref();
    [
        final_cert.map(|cert| cert.final_aggregate.bitmap()),
        final_cert.and_then(|cert| cert.notar_aggregate.as_ref().map(|votes| votes.bitmap())),
        footer
            .skip_reward_cert
            .as_ref()
            .map(|cert| cert.to_bitmap()),
        footer.notar_reward_cert.as_ref().map(|cert| cert.bitmap()),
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

// Replay checks that need no bank state.
fn replay_slot(
    blockstore: &Blockstore,
    bank: &Bank,
    slot: Slot,
    parent_slot: Slot,
    meta: &SlotMeta,
) -> Result<(), Box<dyn std::error::Error>> {
    let start = u64::from(meta.replay_fec_set_index);
    let (components, _, slot_full) =
        blockstore.get_slot_component_views_with_shred_info(slot, start, false)?;
    let fast_leader_handover = bank.feature_set.snapshot().alpenglow_fast_leader_handover;
    let replay_starts_at_update_parent =
        fast_leader_handover && leader_slot_index(slot) == 0 && meta.has_update_parent();
    let lock_limits = bank.get_transaction_account_lock_limits();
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
                for tx in entries.iter().flat_map(|entry| &entry.transactions) {
                    let limit = lock_limits.for_version(tx.version().into())?;
                    let account_keys = AccountKeys::new(tx.static_account_keys(), None);
                    validate_account_count(account_keys.clone(), limit)?;
                    validate_unique_account_keys(account_keys)?;
                    let view = (*tx)
                        .clone()
                        .sanitize()
                        .map_err(|_| "invalid transaction")?;
                    RuntimeTransaction::<SanitizedTransactionView<_>>::try_new(
                        view,
                        MessageHash::Compute,
                    )?;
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
            ParsedBlockComponent::BlockMarker(marker) => {
                if let Some(footer) = processor.on_marker_stage(
                    slot,
                    parent_slot,
                    marker,
                    fast_leader_handover,
                    replay_starts_at_update_parent,
                )? && !signer_bitmaps_decode(&footer)
                {
                    return Err("invalid signer bitmap".into());
                }
            }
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

    let bank_rc = BankRc::new(crate::new_accounts_for_conformance());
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
