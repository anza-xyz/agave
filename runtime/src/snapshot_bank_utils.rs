#[cfg(feature = "dev-context-only-utils")]
use {
    crate::{
        bank::BankFieldsToDeserialize,
        serde_snapshot::fields_from_streams,
        snapshot_utils::{
            SnapshotRootPaths, UnpackedSnapshotsDirAndVersion, deserialize_snapshot_data_files,
            verify_unpacked_snapshots_dir_and_version,
        },
    },
    agave_snapshots::SnapshotVersion,
    tempfile::TempDir,
};
use {
    crate::{
        bank::{Bank, BankSlotDelta},
        epoch_stakes::VersionedEpochStakes,
        runtime_config::RuntimeConfig,
        serde_snapshot::{self, SnapshotBankFields, reconstruct_bank_from_fields},
        snapshot_package::SnapshotPackage,
        snapshot_utils::{
            self, BankSnapshotInfo, UnarchivedSnapshots, snapshot_storage_rebuilder::StorageToOpen,
            spawn_read_snapshot_dir, verify_and_unarchive_snapshots,
        },
    },
    agave_fs::io_setup::IoSetupState,
    agave_memory::{HugePageAlign, HugePages},
    agave_snapshots::{
        SnapshotArchiveKind, SnapshotKind,
        error::{
            SnapshotError, VerifyEpochStakesError, VerifySlotDeltasError, VerifySlotHistoryError,
        },
        paths::{
            self as snapshot_paths, get_highest_full_snapshot_archive_info,
            get_highest_incremental_snapshot_archive_info,
        },
        snapshot_archive_info::{
            FullSnapshotArchiveInfo, IncrementalSnapshotArchiveInfo, SnapshotArchiveInfoGetter,
        },
        snapshot_config::SnapshotConfig,
        snapshot_hash::SnapshotHash,
    },
    log::*,
    rand::{rng, seq::SliceRandom},
    solana_accounts_db::{
        SnapshotCachedRoots,
        accounts_db::{AccountsDb, AccountsDbConfig, IndexGenerationInfo},
        accounts_update_notifier_interface::AccountsUpdateNotifier,
    },
    solana_clock::{Epoch, Slot},
    solana_genesis_config::GenesisConfig,
    solana_leader_schedule::SlotLeader,
    solana_measure::{measure::Measure, measure_time},
    solana_pubkey::Pubkey,
    solana_slot_history::{Check, SlotHistory},
    std::{
        collections::{HashMap, HashSet},
        ops::RangeInclusive,
        path::PathBuf,
        sync::{Arc, Mutex, atomic::AtomicBool},
        thread,
    },
};

/// Parses out bank specific information from a snapshot archive including the leader schedule.
/// epoch schedule, etc.
#[cfg(feature = "dev-context-only-utils")]
pub fn bank_fields_from_snapshot_archives(
    snapshot_config: &SnapshotConfig,
) -> agave_snapshots::Result<BankFieldsToDeserialize> {
    let full_snapshot_archive_info =
        get_highest_full_snapshot_archive_info(&snapshot_config.full_snapshot_archives_dir)
            .ok_or_else(|| {
                SnapshotError::NoSnapshotArchives(
                    snapshot_config.full_snapshot_archives_dir.clone(),
                )
            })?;

    let incremental_snapshot_archive_info = get_highest_incremental_snapshot_archive_info(
        &snapshot_config.incremental_snapshot_archives_dir,
        full_snapshot_archive_info.slot(),
    );

    let temp_unpack_dir = TempDir::new()?;
    let temp_accounts_dir = TempDir::new()?;

    let account_paths = vec![temp_accounts_dir.path().to_path_buf()];

    let io_setup = IoSetupState::default()
        .with_shared_sqpoll()?
        .with_direct_io(snapshot_config.use_direct_io)
        .with_buffers_registered(snapshot_config.use_registered_io_uring_buffers);
    let (
        UnarchivedSnapshots {
            full_unpacked_snapshots_dir_and_version,
            incremental_unpacked_snapshots_dir_and_version,
            ..
        },
        _guard,
    ) = verify_and_unarchive_snapshots(
        &temp_unpack_dir,
        &full_snapshot_archive_info,
        incremental_snapshot_archive_info.as_ref(),
        &account_paths,
        &io_setup,
    )?;

    bank_fields_from_snapshots(
        &full_unpacked_snapshots_dir_and_version,
        incremental_unpacked_snapshots_dir_and_version.as_ref(),
    )
}

#[cfg(feature = "dev-context-only-utils")]
fn bank_fields_from_snapshots(
    full_snapshot_unpacked_snapshots_dir_and_version: &UnpackedSnapshotsDirAndVersion,
    incremental_snapshot_unpacked_snapshots_dir_and_version: Option<
        &UnpackedSnapshotsDirAndVersion,
    >,
) -> agave_snapshots::Result<BankFieldsToDeserialize> {
    let (snapshot_version, snapshot_root_paths) = snapshot_version_and_root_paths(
        full_snapshot_unpacked_snapshots_dir_and_version,
        incremental_snapshot_unpacked_snapshots_dir_and_version,
    )?;

    info!(
        "Loading bank from full snapshot {} and incremental snapshot {:?}",
        snapshot_root_paths.full_snapshot_root_file_path.display(),
        snapshot_root_paths.incremental_snapshot_root_file_path,
    );

    deserialize_snapshot_data_files(&snapshot_root_paths, |snapshot_streams| {
        Ok(match snapshot_version {
            SnapshotVersion::V1_2_0 => {
                fields_from_streams(snapshot_streams).map(|bank_fields| bank_fields.collapse_into())
            }
        }?)
    })
}

/// Rebuild bank from snapshot archives.  Handles either just a full snapshot, or both a full
/// snapshot and an incremental snapshot.
#[expect(clippy::too_many_arguments)]
pub fn bank_from_snapshot_archives(
    account_paths: &[PathBuf],
    full_snapshot_archive_info: &FullSnapshotArchiveInfo,
    incremental_snapshot_archive_info: Option<&IncrementalSnapshotArchiveInfo>,
    snapshot_config: &SnapshotConfig,
    genesis_config: &GenesisConfig,
    runtime_config: &RuntimeConfig,
    debug_keys: Option<Arc<HashSet<Pubkey>>>,
    leader_for_tests: Option<SlotLeader>,
    limit_load_slot_count_from_snapshot: Option<usize>,
    verify_index: bool,
    accounts_db_config: AccountsDbConfig,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> agave_snapshots::Result<Bank> {
    info!(
        "Loading bank from full snapshot archive: {}, and incremental snapshot archive: {:?}",
        full_snapshot_archive_info.path().display(),
        incremental_snapshot_archive_info
            .as_ref()
            .map(
                |incremental_snapshot_archive_info| incremental_snapshot_archive_info
                    .path()
                    .display()
            )
    );

    let io_setup = IoSetupState::default()
        .with_shared_sqpoll()?
        .with_direct_io(snapshot_config.use_direct_io)
        .with_buffers_registered(snapshot_config.use_registered_io_uring_buffers)
        .with_huge_pages(HugePages::Transparent(HugePageAlign::Start));
    let (
        UnarchivedSnapshots {
            full_storage: mut storage,
            incremental_storage,
            bank_fields,
            full_unpacked_snapshots_dir_and_version,
            incremental_unpacked_snapshots_dir_and_version,
            full_measure_untar,
            incremental_measure_untar,
            next_append_vec_id,
            ..
        },
        _guard,
    ) = verify_and_unarchive_snapshots(
        &snapshot_config.bank_snapshots_dir,
        full_snapshot_archive_info,
        incremental_snapshot_archive_info,
        account_paths,
        &io_setup,
    )?;

    if let Some(incremental_storage) = incremental_storage {
        storage.extend(incremental_storage);
    }

    let mut measure_rebuild = Measure::start("rebuild bank from snapshots");
    let mut accounts_db = AccountsDb::new_with_config(
        account_paths.to_vec(),
        accounts_db_config,
        accounts_update_notifier,
        exit,
    );
    accounts_db.initialize_storages(storage, next_append_vec_id.into_inner());
    let (bank, info) = reconstruct_bank_from_fields(
        bank_fields,
        genesis_config,
        runtime_config,
        accounts_db,
        index_generator(limit_load_slot_count_from_snapshot, verify_index),
        debug_keys,
        leader_for_tests,
    )?;
    measure_rebuild.stop();
    info!("{measure_rebuild}");

    if bank.capitalization() != info.calculated_capitalization {
        // When limit_load_slot_count is set, ignore capitalization mismatches.
        // Because skipped slots may have changed the calculated capitalization,
        // causing a mismatch with the bank's capitalization.
        if limit_load_slot_count_from_snapshot.is_none() {
            return Err(SnapshotError::MismatchedCapitalization(
                bank.capitalization(),
                info.calculated_capitalization,
            ));
        }
    }

    verify_epoch_stakes(&bank)?;

    // The status cache is rebuilt from the latest snapshot.  So, if there's an incremental
    // snapshot, use that.  Otherwise use the full snapshot.
    let status_cache_path = incremental_unpacked_snapshots_dir_and_version
        .as_ref()
        .unwrap_or(&full_unpacked_snapshots_dir_and_version)
        .unpacked_snapshots_dir
        .join(snapshot_paths::SNAPSHOT_STATUS_CACHE_FILENAME);
    info!(
        "Rebuilding status cache from {}",
        status_cache_path.display()
    );
    let slot_deltas = serde_snapshot::deserialize_status_cache(&status_cache_path)?;

    verify_slot_deltas(slot_deltas.as_slice(), &bank)?;

    bank.status_cache.write().unwrap().append(&slot_deltas);

    let snapshot_archive_info = incremental_snapshot_archive_info.map_or_else(
        || full_snapshot_archive_info.snapshot_archive_info(),
        |incremental_snapshot_archive_info| {
            incremental_snapshot_archive_info.snapshot_archive_info()
        },
    );
    verify_bank_against_expected_slot_hash(
        &bank,
        snapshot_archive_info.slot,
        snapshot_archive_info.hash,
    )?;

    let mut measure_verify = Measure::start("verify");
    if !bank.verify_snapshot_bank(Some(&info.calculated_accounts_lt_hash))
        && limit_load_slot_count_from_snapshot.is_none()
    {
        panic!("Snapshot bank for slot {} failed to verify", bank.slot());
    }
    measure_verify.stop();

    datapoint_info!(
        "bank_from_snapshot_archives",
        (
            "untar_full_snapshot_archive_us",
            full_measure_untar.as_us(),
            i64
        ),
        (
            "untar_incremental_snapshot_archive_us",
            incremental_measure_untar.as_ref().map(Measure::as_us),
            Option<i64>
        ),
        ("rebuild_bank_us", measure_rebuild.as_us(), i64),
        ("verify_bank_us", measure_verify.as_us(), i64),
    );
    Ok(bank)
}

/// Rebuild bank from snapshot archives
///
/// This function searches `snapshot_config.full_snapshot_archives_dir` and
/// `snapshot_config.incremental_snapshot_archives_dir` for the highest full snapshot and
/// highest corresponding incremental snapshot, then rebuilds the bank.
#[expect(clippy::too_many_arguments)]
pub fn bank_from_latest_snapshot_archives(
    account_paths: &[PathBuf],
    snapshot_config: &SnapshotConfig,
    genesis_config: &GenesisConfig,
    runtime_config: &RuntimeConfig,
    debug_keys: Option<Arc<HashSet<Pubkey>>>,
    limit_load_slot_count_from_snapshot: Option<usize>,
    verify_index: bool,
    accounts_db_config: AccountsDbConfig,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> agave_snapshots::Result<(
    Bank,
    FullSnapshotArchiveInfo,
    Option<IncrementalSnapshotArchiveInfo>,
)> {
    let full_snapshot_archive_info =
        get_highest_full_snapshot_archive_info(&snapshot_config.full_snapshot_archives_dir)
            .ok_or_else(|| {
                SnapshotError::NoSnapshotArchives(
                    snapshot_config.full_snapshot_archives_dir.clone(),
                )
            })?;

    let incremental_snapshot_archive_info = get_highest_incremental_snapshot_archive_info(
        &snapshot_config.incremental_snapshot_archives_dir,
        full_snapshot_archive_info.slot(),
    );

    let bank = bank_from_snapshot_archives(
        account_paths,
        &full_snapshot_archive_info,
        incremental_snapshot_archive_info.as_ref(),
        snapshot_config,
        genesis_config,
        runtime_config,
        debug_keys,
        None, // leader_for_tests
        limit_load_slot_count_from_snapshot,
        verify_index,
        accounts_db_config,
        accounts_update_notifier,
        exit,
    )?;

    Ok((
        bank,
        full_snapshot_archive_info,
        incremental_snapshot_archive_info,
    ))
}

/// Build bank from a snapshot (a snapshot directory, not a snapshot archive)
#[expect(clippy::too_many_arguments)]
pub fn bank_from_snapshot_dir(
    account_paths: &[PathBuf],
    bank_snapshot: &BankSnapshotInfo,
    genesis_config: &GenesisConfig,
    runtime_config: &RuntimeConfig,
    debug_keys: Option<Arc<HashSet<Pubkey>>>,
    leader_for_tests: Option<SlotLeader>,
    limit_load_slot_count_from_snapshot: Option<usize>,
    verify_index: bool,
    mut accounts_db_config: AccountsDbConfig,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> agave_snapshots::Result<Bank> {
    info!(
        "Loading bank from snapshot dir: {}",
        bank_snapshot.snapshot_dir.display()
    );

    // Size the index up front from the snapshot's account count, unless it was configured
    // explicitly. Fastboot only: snapshot archives carry no such count.
    let num_accounts_hint = snapshot_utils::read_startup_hints(&bank_snapshot.snapshot_dir)?
        .and_then(|startup_hints| startup_hints.num_accounts());
    if let Some(num_accounts) = num_accounts_hint {
        let index_config = accounts_db_config.index.get_or_insert_default();
        if index_config.num_initial_accounts.is_none() {
            let num_accounts = num_accounts as usize;
            info!("Sizing accounts index for {num_accounts} accounts, per the snapshot");
            index_config.num_initial_accounts = Some(num_accounts);
        }
    }

    // Storages from this snapshot already live under `account_paths`; the storages list
    // inside the bank snapshot dir tells us which ones belong to it, and stale files
    // (e.g. from later slots) are pruned by `spawn_read_snapshot_dir`.
    let ((accounts_db, snapshot_dir), measure_read_dir) = measure_time!(
        thread::scope(|scope| {
            let reader = spawn_read_snapshot_dir(scope, bank_snapshot, account_paths);
            let accounts_db = AccountsDb::new_with_config(
                account_paths.to_vec(),
                accounts_db_config,
                accounts_update_notifier,
                exit,
            );
            (
                accounts_db,
                reader.join().expect("must join the snapshot dir reader"),
            )
        }),
        "read snapshot dir"
    );
    info!("{measure_read_dir}, ok: {}", snapshot_dir.is_ok());
    let (storages_to_open, bank_fields) = snapshot_dir?;

    let snapshot_bank_fields = SnapshotBankFields::new(bank_fields, None);
    let ((bank, info), measure_rebuild_bank) = measure_time!(
        reconstruct_bank_from_fields(
            snapshot_bank_fields,
            genesis_config,
            runtime_config,
            accounts_db,
            index_generator_from_storages_to_open(
                storages_to_open,
                limit_load_slot_count_from_snapshot,
                verify_index,
            ),
            debug_keys,
            leader_for_tests,
        )?,
        "rebuild bank from snapshot"
    );
    info!("{measure_rebuild_bank}");

    if bank.capitalization() != info.calculated_capitalization {
        // When limit_load_slot_count is set, ignore capitalization mismatches.
        // Because skipped slots may have changed the calculated capitalization,
        // causing a mismatch with the bank's capitalization.
        if limit_load_slot_count_from_snapshot.is_none() {
            return Err(SnapshotError::MismatchedCapitalization(
                bank.capitalization(),
                info.calculated_capitalization,
            ));
        }
    }

    verify_epoch_stakes(&bank)?;

    let status_cache_path = bank_snapshot
        .snapshot_dir
        .join(snapshot_paths::SNAPSHOT_STATUS_CACHE_FILENAME);
    info!(
        "Rebuilding status cache from {}",
        status_cache_path.display()
    );
    let slot_deltas = serde_snapshot::deserialize_status_cache(&status_cache_path)?;

    verify_slot_deltas(slot_deltas.as_slice(), &bank)?;

    bank.status_cache.write().unwrap().append(&slot_deltas);

    if !bank.verify_snapshot_bank(Some(&info.calculated_accounts_lt_hash))
        && limit_load_slot_count_from_snapshot.is_none()
    {
        panic!("Snapshot bank for slot {} failed to verify", bank.slot());
    }

    datapoint_info!(
        "bank_from_snapshot_dir",
        ("read_snapshot_dir_us", measure_read_dir.as_us(), i64),
        ("rebuild_bank_us", measure_rebuild_bank.as_us(), i64),
    );
    Ok(bank)
}

/// Returns the generation of the index of an accounts db from its storages.
pub(crate) fn index_generator(
    limit_load_slot_count_from_snapshot: Option<usize>,
    verify_index: bool,
) -> impl FnOnce(&AccountsDb) -> IndexGenerationInfo {
    move |accounts_db| {
        in_index_generation_pool(|| {
            accounts_db.generate_index(
                limit_load_slot_count_from_snapshot,
                verify_index,
                &INDEX_OWNERS_OF_INTEREST,
            )
        })
    }
}

/// Like `index_generator`, but from `storages` that the index generation threads open as they scan
/// them.
fn index_generator_from_storages_to_open(
    mut storages: Vec<StorageToOpen>,
    limit_load_slot_count_from_snapshot: Option<usize>,
    verify_index: bool,
) -> impl FnOnce(&AccountsDb) -> IndexGenerationInfo {
    move |accounts_db| {
        if let Some(limit) = limit_load_slot_count_from_snapshot {
            storages.sort_unstable_by_key(|storage| storage.item.slot_and_id().0);
            storages.truncate(limit); // get rid of the newer slots and keep just the older
        }
        let num_storages = storages.len();
        storages.shuffle(&mut rng());
        let storages = Mutex::new(storages.into_iter());
        in_index_generation_pool(|| {
            accounts_db.generate_index_from(
                num_storages,
                || {
                    let storage = storages.lock().unwrap().next()?;
                    Some(Arc::new(
                        storage.open().unwrap_or_else(|err| panic!("{err}")),
                    ))
                },
                verify_index,
                &INDEX_OWNERS_OF_INTEREST,
            )
        })
    }
}

const INDEX_OWNERS_OF_INTEREST: [Pubkey; 2] = [solana_sdk_ids::stake::ID, solana_sdk_ids::vote::ID];

fn in_index_generation_pool<R: Send>(op: impl FnOnce() -> R + Send) -> R {
    rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("rayonGenIndex{i:02}"))
        .build()
        .expect("new rayon threadpool")
        .install(op)
}

/// Verifies the snapshot's slot and hash matches the bank's
fn verify_bank_against_expected_slot_hash(
    bank: &Bank,
    snapshot_slot: Slot,
    snapshot_hash: SnapshotHash,
) -> agave_snapshots::Result<()> {
    let bank_slot = bank.slot();
    if bank_slot != snapshot_slot {
        return Err(SnapshotError::MismatchedSlot(bank_slot, snapshot_slot));
    }

    let bank_hash = bank.get_snapshot_hash();
    if bank_hash == snapshot_hash {
        Ok(())
    } else {
        Err(SnapshotError::MismatchedHash(bank_hash, snapshot_hash))
    }
}

/// Returns the validated version and root paths for the given snapshots.
#[cfg(feature = "dev-context-only-utils")]
fn snapshot_version_and_root_paths(
    full_snapshot_unpacked_snapshots_dir_and_version: &UnpackedSnapshotsDirAndVersion,
    incremental_snapshot_unpacked_snapshots_dir_and_version: Option<
        &UnpackedSnapshotsDirAndVersion,
    >,
) -> agave_snapshots::Result<(SnapshotVersion, SnapshotRootPaths)> {
    let (full_snapshot_version, full_snapshot_root_paths) =
        verify_unpacked_snapshots_dir_and_version(
            full_snapshot_unpacked_snapshots_dir_and_version,
        )?;
    let (incremental_snapshot_version, incremental_snapshot_root_paths) =
        if let Some(snapshot_unpacked_snapshots_dir_and_version) =
            incremental_snapshot_unpacked_snapshots_dir_and_version
        {
            Some(verify_unpacked_snapshots_dir_and_version(
                snapshot_unpacked_snapshots_dir_and_version,
            )?)
        } else {
            None
        }
        .unzip();

    let snapshot_version = incremental_snapshot_version.unwrap_or(full_snapshot_version);
    let snapshot_root_paths = SnapshotRootPaths {
        full_snapshot_root_file_path: full_snapshot_root_paths.snapshot_path(),
        incremental_snapshot_root_file_path: incremental_snapshot_root_paths
            .map(|root_paths| root_paths.snapshot_path()),
    };

    Ok((snapshot_version, snapshot_root_paths))
}

/// Verify that the snapshot's slot deltas are not corrupt/invalid
fn verify_slot_deltas(
    slot_deltas: &[BankSlotDelta],
    bank: &Bank,
) -> std::result::Result<(), VerifySlotDeltasError> {
    let max_root_entries = bank.status_cache.read().unwrap().max_root_entries();
    let info = verify_slot_deltas_structural(slot_deltas, bank.slot(), max_root_entries)?;
    let slot_history = bank
        .get_slot_history()
        .expect("snapshot bank must have slot history");
    verify_slot_deltas_with_history(&info.slots, &slot_history, bank.slot(), max_root_entries)
}

/// Verify that the snapshot's slot deltas are not corrupt/invalid
/// These checks are simple/structural
fn verify_slot_deltas_structural(
    slot_deltas: &[BankSlotDelta],
    bank_slot: Slot,
    max_root_entries: usize,
) -> std::result::Result<VerifySlotDeltasStructuralInfo, VerifySlotDeltasError> {
    // there should not be more entries than that status cache's max
    let num_entries = slot_deltas.len();
    if num_entries > max_root_entries {
        return Err(VerifySlotDeltasError::TooManyEntries(
            num_entries,
            max_root_entries,
        ));
    }

    let mut slots_seen_so_far = HashSet::new();
    for &(slot, is_root, ..) in slot_deltas {
        // all entries should be roots
        if !is_root {
            return Err(VerifySlotDeltasError::SlotIsNotRoot(slot));
        }

        // all entries should be for slots less than or equal to the bank's slot
        if slot > bank_slot {
            return Err(VerifySlotDeltasError::SlotGreaterThanMaxRoot(
                slot, bank_slot,
            ));
        }

        // there should only be one entry per slot
        let is_duplicate = !slots_seen_so_far.insert(slot);
        if is_duplicate {
            return Err(VerifySlotDeltasError::SlotHasMultipleEntries(slot));
        }
    }

    // detect serious logic error for future careless changes. :)
    assert_eq!(slots_seen_so_far.len(), slot_deltas.len());

    Ok(VerifySlotDeltasStructuralInfo {
        slots: slots_seen_so_far,
    })
}

/// Computed information from `verify_slot_deltas_structural()`, that may be reused/useful later.
#[derive(Debug, PartialEq, Eq)]
struct VerifySlotDeltasStructuralInfo {
    /// All the slots in the slot deltas
    slots: HashSet<Slot>,
}

/// Verify that the snapshot's slot deltas are not corrupt/invalid
/// These checks use the slot history for verification
fn verify_slot_deltas_with_history(
    slots_from_slot_deltas: &HashSet<Slot>,
    slot_history: &SlotHistory,
    bank_slot: Slot,
    max_root_entries: usize,
) -> std::result::Result<(), VerifySlotDeltasError> {
    // ensure the slot history is valid (as much as possible), since we're using it to verify the
    // slot deltas
    verify_slot_history(slot_history, bank_slot)?;

    // all slots in the slot deltas should be in the bank's slot history
    let slot_missing_from_history = slots_from_slot_deltas
        .iter()
        .find(|slot| slot_history.check(**slot) != Check::Found);
    if let Some(slot) = slot_missing_from_history {
        return Err(VerifySlotDeltasError::SlotNotFoundInHistory(*slot));
    }

    // all slots in the history should be in the slot deltas (up to max_root_entries)
    // this ensures nothing was removed from the status cache
    //
    // go through the slot history and make sure there's an entry for each slot
    // note: it's important to go highest-to-lowest since the status cache removes
    // older entries first
    // note: we already checked above that `bank_slot == slot_history.newest()`
    let slot_missing_from_deltas = (slot_history.oldest()..=slot_history.newest())
        .rev()
        .filter(|slot| slot_history.check(*slot) == Check::Found)
        .take(max_root_entries)
        .find(|slot| !slots_from_slot_deltas.contains(slot));
    if let Some(slot) = slot_missing_from_deltas {
        return Err(VerifySlotDeltasError::SlotNotFoundInDeltas(slot));
    }

    Ok(())
}

/// Verify that the snapshot's SlotHistory is not corrupt/invalid
fn verify_slot_history(
    slot_history: &SlotHistory,
    bank_slot: Slot,
) -> Result<(), VerifySlotHistoryError> {
    if slot_history.newest() != bank_slot {
        return Err(VerifySlotHistoryError::InvalidNewestSlot);
    }

    if slot_history.bits.len() != solana_slot_history::MAX_ENTRIES {
        return Err(VerifySlotHistoryError::InvalidNumEntries);
    }

    Ok(())
}

/// Verifies the bank's epoch stakes are valid after rebuilding from a snapshot
fn verify_epoch_stakes(bank: &Bank) -> std::result::Result<(), VerifyEpochStakesError> {
    // Stakes are required for epochs from the current epoch up-to-and-including the
    // leader schedule epoch.  In practice this will only be two epochs: the current and the next.
    // Using a range mirrors how Bank::new_from_genesis() seeds the initial epoch stakes.
    let current_epoch = bank.epoch();
    let leader_schedule_epoch = bank.get_leader_schedule_epoch(bank.slot());
    let required_epochs = current_epoch..=leader_schedule_epoch;
    _verify_epoch_stakes(bank.epoch_stakes_map(), required_epochs)
}

/// Verifies the bank's epoch stakes are valid after rebuilding from a snapshot
///
/// This version of the function exists to facilitate testing.
/// Normal callers should use `verify_epoch_stakes()`.
fn _verify_epoch_stakes(
    epoch_stakes_map: &HashMap<Epoch, VersionedEpochStakes>,
    required_epochs: RangeInclusive<Epoch>,
) -> std::result::Result<(), VerifyEpochStakesError> {
    // Ensure epoch stakes from the snapshot does not contain entries for invalid epochs.
    // Since epoch stakes are computed for the leader schedule epoch (usually `epoch + 1`),
    // the snapshot's epoch stakes therefore can have entries for epochs at-or-below the
    // leader schedule epoch.
    let max_epoch = *required_epochs.end();
    if let Some(invalid_epoch) = epoch_stakes_map.keys().find(|epoch| **epoch > max_epoch) {
        return Err(VerifyEpochStakesError::EpochGreaterThanMax(
            *invalid_epoch,
            max_epoch,
        ));
    }

    // Ensure epoch stakes contains stakes for all the required epochs
    if let Some(missing_epoch) = required_epochs
        .clone()
        .find(|epoch| !epoch_stakes_map.contains_key(epoch))
    {
        return Err(VerifyEpochStakesError::StakesNotFound(
            missing_epoch,
            required_epochs,
        ));
    }

    Ok(())
}

/// Convenience function to create a full snapshot archive out of any Bank, regardless of state.
/// The Bank will be frozen during the process.
/// This is only called from ledger-tool or tests. Warping is a special case as well.
///
/// Requires:
///     - `bank` is complete
///     - `bank`'s block id is set
pub fn bank_to_full_snapshot_archive(
    snapshot_config: &SnapshotConfig,
    bank: &Bank,
) -> agave_snapshots::Result<FullSnapshotArchiveInfo> {
    let temp_bank_snapshots_dir = tempfile::tempdir_in(&snapshot_config.bank_snapshots_dir)?;
    let snapshot_config = SnapshotConfig {
        bank_snapshots_dir: temp_bank_snapshots_dir.path().to_path_buf(),
        ..snapshot_config.clone()
    };

    assert!(bank.is_complete());
    assert!(bank.block_id().is_some());
    // set accounts-db's latest full snapshot slot here to ensure zero lamport
    // accounts are handled properly.
    bank.rc
        .accounts
        .accounts_db
        .set_latest_full_snapshot_slot(bank.slot());
    bank.squash(); // Bank may not be a root
    bank.rehash(); // Bank may have been manually modified by the caller
    bank.force_flush_accounts_cache();
    bank.clean_accounts();

    let snapshot_archive_kind = SnapshotArchiveKind::Full;

    let snapshot_package = SnapshotPackage::new(
        SnapshotKind::Archive(snapshot_archive_kind),
        bank,
        bank.get_snapshot_storages(None),
        SnapshotCachedRoots::default(),
        bank.status_cache.read().unwrap().root_slot_deltas(),
    );

    let snapshot_storages = snapshot_package.snapshot_storages;

    let io_setup = IoSetupState::default()
        .with_buffers_registered(snapshot_config.use_registered_io_uring_buffers)
        .with_direct_io(snapshot_config.use_direct_io)
        .with_shared_sqpoll()?;
    let bank_snapshot_info = snapshot_utils::serialize_snapshot(
        &snapshot_config.bank_snapshots_dir,
        snapshot_config.snapshot_version,
        snapshot_package.bank_snapshot_package,
        snapshot_storages.as_slice(),
        false, // we do not intend to fastboot, so skip finalization
        &snapshot_package.startup_hints,
        &io_setup,
    )?;

    let snapshot_archive_info = snapshot_utils::archive_snapshot_package(
        snapshot_archive_kind,
        snapshot_package.slot,
        snapshot_package.hash,
        bank_snapshot_info.snapshot_dir,
        snapshot_storages,
        snapshot_package.cached_roots,
        &snapshot_config,
        &io_setup,
    )?;

    Ok(FullSnapshotArchiveInfo::new(snapshot_archive_info))
}

/// Convenience function to create an incremental snapshot archive out of any Bank, regardless of
/// state.  The Bank will be frozen during the process.
/// This is only called from ledger-tool or tests. Warping is a special case as well.
///
/// Requires:
///     - `bank` is complete
///     - `bank`'s block id is set
///     - `bank`'s slot is greater than `full_snapshot_slot`
pub fn bank_to_incremental_snapshot_archive(
    snapshot_config: &SnapshotConfig,
    bank: &Bank,
    full_snapshot_slot: Slot,
) -> agave_snapshots::Result<IncrementalSnapshotArchiveInfo> {
    assert!(bank.is_complete());
    assert!(bank.block_id().is_some());
    assert!(bank.slot() > full_snapshot_slot);
    // set accounts-db's latest full snapshot slot here to ensure zero lamport
    // accounts are handled properly.
    bank.rc
        .accounts
        .accounts_db
        .set_latest_full_snapshot_slot(full_snapshot_slot);
    bank.squash(); // Bank may not be a root
    bank.rehash(); // Bank may have been manually modified by the caller
    bank.force_flush_accounts_cache();
    bank.clean_accounts();

    let snapshot_archive_kind = SnapshotArchiveKind::Incremental(full_snapshot_slot);

    let snapshot_package = SnapshotPackage::new(
        SnapshotKind::Archive(snapshot_archive_kind),
        bank,
        bank.get_snapshot_storages(Some(full_snapshot_slot)),
        SnapshotCachedRoots::default(),
        bank.status_cache.read().unwrap().root_slot_deltas(),
    );

    // Note: Since the snapshot_storages above are *only* the incremental storages,
    // this bank snapshot *cannot* be used by fastboot.
    // Putting the snapshot in a tempdir effectively enforces that.
    let temp_bank_snapshots_dir = tempfile::tempdir_in(&snapshot_config.bank_snapshots_dir)?;
    let snapshot_config = SnapshotConfig {
        bank_snapshots_dir: temp_bank_snapshots_dir.path().to_path_buf(),
        ..snapshot_config.clone()
    };

    let snapshot_storages = snapshot_package.snapshot_storages;

    let io_setup = IoSetupState::default()
        .with_buffers_registered(snapshot_config.use_registered_io_uring_buffers)
        .with_direct_io(snapshot_config.use_direct_io)
        .with_shared_sqpoll()?;
    let bank_snapshot_info = snapshot_utils::serialize_snapshot(
        &snapshot_config.bank_snapshots_dir,
        snapshot_config.snapshot_version,
        snapshot_package.bank_snapshot_package,
        snapshot_storages.as_slice(),
        false, // we do not intend to fastboot, so skip finalization
        &snapshot_package.startup_hints,
        &io_setup,
    )?;

    let snapshot_archive_info = snapshot_utils::archive_snapshot_package(
        snapshot_archive_kind,
        snapshot_package.slot,
        snapshot_package.hash,
        bank_snapshot_info.snapshot_dir,
        snapshot_storages,
        snapshot_package.cached_roots,
        &snapshot_config,
        &io_setup,
    )?;

    Ok(IncrementalSnapshotArchiveInfo::new(
        full_snapshot_slot,
        snapshot_archive_info,
    ))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            bank::{BankTestConfig, tests::create_simple_test_bank},
            genesis_utils::{GenesisConfigInfo, create_genesis_config_with_leader},
            snapshot_package::BankSnapshotPackage,
            snapshot_utils::{
                create_tmp_accounts_dir_for_tests, get_bank_snapshots, get_highest_bank_snapshot,
                get_highest_loadable_bank_snapshot, purge_all_bank_snapshots, purge_bank_snapshot,
                purge_bank_snapshots_older_than_slot, purge_incomplete_bank_snapshots,
                purge_old_bank_snapshots, purge_old_bank_snapshots_at_startup,
                snapshot_storage_rebuilder::parse_storage_filename,
            },
            status_cache::{Status, StatusCache},
        },
        agave_snapshots::{
            SnapshotVersion, error::VerifySlotDeltasError, paths::get_bank_snapshot_dir,
            snapshot_archive_info::SnapshotArchiveInfo, streaming_unarchive_snapshot,
        },
        agave_votor_messages::consensus_message::BlockId,
        semver::Version,
        solana_accounts_db::{
            accounts_db::{ACCOUNTS_DB_CONFIG_FOR_TESTING, AccountsFileId},
            accounts_file::AccountsFileProvider,
        },
        solana_keypair::Keypair,
        solana_native_token::LAMPORTS_PER_SOL,
        solana_pubkey::Pubkey,
        solana_signer::Signer,
        solana_system_transaction as system_transaction,
        solana_transaction::sanitized::SanitizedTransaction,
        std::{
            fs,
            path::Path,
            slice,
            sync::{Arc, atomic::Ordering},
        },
        test_case::{test_case, test_matrix},
    };

    fn snapshot_config_for_tests(
        bank_snapshots_dir: &TempDir,
        full_snapshot_archives_dir: &TempDir,
        incremental_snapshot_archives_dir: &TempDir,
    ) -> SnapshotConfig {
        SnapshotConfig {
            full_snapshot_archives_dir: full_snapshot_archives_dir.path().to_path_buf(),
            incremental_snapshot_archives_dir: incremental_snapshot_archives_dir
                .path()
                .to_path_buf(),
            bank_snapshots_dir: bank_snapshots_dir.path().to_path_buf(),
            ..SnapshotConfig::default()
        }
    }

    fn create_snapshot_dirs_for_tests(
        genesis_config: &GenesisConfig,
        bank_snapshots_dir: impl AsRef<Path>,
        num_total: usize,
        should_finalize: bool,
    ) -> Arc<Bank> {
        let (bank0, bank_forks) =
            Bank::new_for_tests(genesis_config).wrap_with_bank_forks_for_tests();
        let mut bank = bank0;
        for _i in 0..num_total {
            let slot = bank.slot() + 1;
            bank = Bank::new_from_parent_with_bank_forks(
                bank_forks.as_ref(),
                bank,
                SlotLeader::new_unique(),
                slot,
            );
            bank.fill_bank_with_ticks_for_tests();
            bank.set_block_id(Some(BlockId::default()));

            create_bank_snapshot_from_bank(
                &bank_snapshots_dir,
                &bank,
                SnapshotVersion::default(),
                should_finalize,
            )
            .unwrap();
        }

        bank
    }

    /// Creates a bank snapshot from a bank, regardless of state. The Bank will be frozen during
    /// the process. Passing in should_finalize as true will create a
    /// a fastbootable bank snapshot
    ///
    /// Requires:
    ///     - `bank` is complete
    ///     - `bank`'s block id is set
    fn create_bank_snapshot_from_bank(
        bank_snapshots_dir: impl AsRef<Path>,
        bank: &Bank,
        snapshot_version: SnapshotVersion,
        should_finalize: bool,
    ) -> agave_snapshots::Result<()> {
        assert!(bank.is_complete());
        assert!(bank.block_id().is_some());

        bank.squash(); // Bank may not be a root
        bank.rehash(); // Bank may have been manually modified by the caller
        bank.force_flush_accounts_cache();
        bank.clean_accounts();

        let bank_snapshot_package = BankSnapshotPackage {
            bank_fields: bank.get_fields_to_serialize(),
            bank_hash_stats: bank.get_bank_hash_stats(),
            status_cache_slot_deltas: bank.status_cache.read().unwrap().root_slot_deltas(),
        };

        let snapshot_storages = bank.get_snapshot_storages(None);

        snapshot_utils::serialize_snapshot(
            bank_snapshots_dir.as_ref(),
            snapshot_version,
            bank_snapshot_package,
            snapshot_storages.as_slice(),
            should_finalize,
            &serde_snapshot::StartupHints::new_from_bank(bank),
            &IoSetupState::default(),
        )?;

        Ok(())
    }

    /// Like `bank_to_full_snapshot_archive` and `bank_to_incremental_snapshot_archive`, but holds
    /// the roots still in the write cache instead of flushing them
    fn bank_to_snapshot_archive_with_cached_roots(
        snapshot_config: &SnapshotConfig,
        bank: &Bank,
        snapshot_archive_kind: SnapshotArchiveKind,
    ) -> SnapshotArchiveInfo {
        assert!(bank.is_complete());
        assert!(bank.block_id().is_some());
        bank.squash(); // Bank may not be a root
        bank.rehash(); // Bank may have been manually modified by the caller

        let base_slot = match snapshot_archive_kind {
            SnapshotArchiveKind::Full => None,
            SnapshotArchiveKind::Incremental(base_slot) => Some(base_slot),
        };
        let cached_roots = bank
            .rc
            .accounts
            .accounts_db
            .cached_roots_for_snapshot(bank.slot());
        assert!(!cached_roots.is_empty());
        let snapshot_package = SnapshotPackage::new(
            SnapshotKind::Archive(snapshot_archive_kind),
            bank,
            bank.get_snapshot_storages(base_slot),
            cached_roots,
            bank.status_cache.read().unwrap().root_slot_deltas(),
        );

        let temp_bank_snapshots_dir =
            tempfile::tempdir_in(&snapshot_config.bank_snapshots_dir).unwrap();
        let io_setup = IoSetupState::default();
        let bank_snapshot_info = snapshot_utils::serialize_snapshot(
            temp_bank_snapshots_dir.path(),
            snapshot_config.snapshot_version,
            snapshot_package.bank_snapshot_package,
            snapshot_package.snapshot_storages.as_slice(),
            false,
            &snapshot_package.startup_hints,
            &io_setup,
        )
        .unwrap();
        snapshot_utils::archive_snapshot_package(
            snapshot_archive_kind,
            snapshot_package.slot,
            snapshot_package.hash,
            bank_snapshot_info.snapshot_dir,
            snapshot_package.snapshot_storages,
            snapshot_package.cached_roots,
            snapshot_config,
            &io_setup,
        )
        .unwrap()
    }

    /// Test roundtrip of bank to a full snapshot, then back again.  This test creates the simplest
    /// bank possible, so the contents of the snapshot archive will be quite minimal.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_roundtrip_bank_to_and_from_full_snapshot_simple(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let genesis_config = GenesisConfig::default();
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let original_bank = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        );

        original_bank.fill_bank_with_ticks_for_tests();
        original_bank.set_block_id(Some(BlockId::default()));

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();

        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );
        let snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &original_bank).unwrap();

        let roundtrip_bank = bank_from_snapshot_archives(
            &[accounts_dir],
            &snapshot_archive_info,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            Some(*original_bank.leader()), // genesis doesn't have a staked node
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(original_bank, roundtrip_bank);
    }

    /// This tests handling of obsolete accounts during a full snapshot with obsolete accounts
    /// marked in the accounts database. This test injects them directly
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_roundtrip_bank_to_and_from_full_snapshot_with_obsolete_account(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();
        let key3 = Keypair::new();

        // Create genesis config with a staked leader
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };

        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();

        let leader = *bank0.leader();
        bank0
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank0
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        // Force flush the bank to create the account storage entry
        bank0.squash();
        bank0.force_flush_accounts_cache();

        // Create a new slot, and invalidate the account for key1 in slot0
        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(LAMPORTS_PER_SOL, &key3, &key1.pubkey())
            .unwrap();

        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let snapshot_archives_dir = tempfile::TempDir::new().unwrap();

        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &snapshot_archives_dir,
            &snapshot_archives_dir,
        );
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let roundtrip_bank = bank_from_snapshot_archives(
            &[accounts_dir],
            &full_snapshot_archive_info,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(*bank1, roundtrip_bank);
    }

    /// Test roundtrip of bank to a full snapshot, then back again.  This test is more involved
    /// than the simple version above; creating multiple banks over multiple slots and doing
    /// multiple transfers.  So this full snapshot should contain more data.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_roundtrip_bank_to_and_from_snapshot_complex(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();
        let key3 = Keypair::new();
        let key4 = Keypair::new();
        let key5 = Keypair::new();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank0
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank1
            .transfer(4 * LAMPORTS_PER_SOL, &mint_keypair, &key4.pubkey())
            .unwrap();
        bank1
            .transfer(5 * LAMPORTS_PER_SOL, &mint_keypair, &key5.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        bank3
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank4 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank3, leader, slot);
        bank4
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank4.fill_bank_with_ticks_for_tests();
        bank4.set_block_id(Some(BlockId::default()));

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();

        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank4).unwrap();

        let roundtrip_bank = bank_from_snapshot_archives(
            &[accounts_dir],
            &full_snapshot_archive_info,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            ACCOUNTS_DB_CONFIG_FOR_TESTING,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(*bank4, roundtrip_bank);
    }

    /// Test roundtrip of bank to snapshots, then back again, with incremental snapshots.  In this
    /// version, build up a few slots and take a full snapshot.  Continue on a few more slots and
    /// take an incremental snapshot.  Rebuild the bank from both the incremental snapshot and full
    /// snapshot.
    ///
    /// For the full snapshot, touch all the accounts, but only one for the incremental snapshot.
    /// This is intended to mimic the real behavior of transactions, where only a small number of
    /// accounts are modified often, which are captured by the incremental snapshot.  The majority
    /// of the accounts are not modified often, and are captured by the full snapshot.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_roundtrip_bank_to_and_from_incremental_snapshot(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();
        let key3 = Keypair::new();
        let key4 = Keypair::new();
        let key5 = Keypair::new();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank0
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank1
            .transfer(4 * LAMPORTS_PER_SOL, &mint_keypair, &key4.pubkey())
            .unwrap();
        bank1
            .transfer(5 * LAMPORTS_PER_SOL, &mint_keypair, &key5.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );

        let full_snapshot_slot = slot;
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        bank3
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank4 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank3, leader, slot);
        bank4
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank4.fill_bank_with_ticks_for_tests();
        bank4.set_block_id(Some(BlockId::default()));

        let incremental_snapshot_archive_info =
            bank_to_incremental_snapshot_archive(&snapshot_config, &bank4, full_snapshot_slot)
                .unwrap();

        let roundtrip_bank = bank_from_snapshot_archives(
            &[accounts_dir],
            &full_snapshot_archive_info,
            Some(&incremental_snapshot_archive_info),
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(*bank4, roundtrip_bank);
    }

    /// Test roundtrip of banks to full and incremental snapshots that hold the roots still in the
    /// write cache instead of flushing them, then back again. Nothing is flushed, so the
    /// incremental snapshot must leave out the held roots at or below its base slot.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_roundtrip_bank_to_and_from_snapshots_with_cached_roots(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank0
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );

        let full_snapshot_slot = slot;
        let full_snapshot_archive_info =
            FullSnapshotArchiveInfo::new(bank_to_snapshot_archive_with_cached_roots(
                &snapshot_config,
                &bank1,
                SnapshotArchiveKind::Full,
            ));

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        bank3
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();
        bank3.set_block_id(Some(BlockId::default()));

        let incremental_snapshot_archive_info = IncrementalSnapshotArchiveInfo::new(
            full_snapshot_slot,
            bank_to_snapshot_archive_with_cached_roots(
                &snapshot_config,
                &bank3,
                SnapshotArchiveKind::Incremental(full_snapshot_slot),
            ),
        );
        let io_setup = IoSetupState::default();
        let incremental_slots = thread::scope(|scope| {
            let (file_sender, file_receiver) = crossbeam_channel::unbounded();
            let unpack_dir = tempfile::TempDir::new().unwrap();
            let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
            let unarchive_handle = streaming_unarchive_snapshot(
                scope,
                file_sender,
                vec![accounts_dir],
                unpack_dir.path().to_path_buf(),
                incremental_snapshot_archive_info.path().clone(),
                incremental_snapshot_archive_info.archive_format(),
                &io_setup,
            );
            let slots: Vec<_> = file_receiver
                .iter()
                .filter_map(|file_info| {
                    parse_storage_filename(file_info.path.file_name()?.to_str()?)
                })
                .map(|parsed| parsed.slot)
                .collect();
            unarchive_handle.join().unwrap().unwrap();
            slots
        });
        assert!(!incremental_slots.is_empty());
        assert!(
            incremental_slots
                .iter()
                .all(|slot| *slot > full_snapshot_slot)
        );

        let latest_full_snapshot_archive_info =
            FullSnapshotArchiveInfo::new(bank_to_snapshot_archive_with_cached_roots(
                &snapshot_config,
                &bank3,
                SnapshotArchiveKind::Full,
            ));

        for (full_snapshot_archive_info, incremental_snapshot_archive_info) in [
            (
                &full_snapshot_archive_info,
                Some(&incremental_snapshot_archive_info),
            ),
            (&latest_full_snapshot_archive_info, None),
        ] {
            let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
            let roundtrip_bank = bank_from_snapshot_archives(
                &[accounts_dir],
                full_snapshot_archive_info,
                incremental_snapshot_archive_info,
                &snapshot_config,
                &genesis_config,
                &RuntimeConfig::default(),
                None,
                None, // leader_for_tests
                None,
                false,
                accounts_db_config.clone(),
                None,
                Arc::default(),
            )
            .unwrap();
            assert_eq!(*bank3, roundtrip_bank);
        }
    }

    /// Test rebuilding bank from the latest snapshot archives
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_bank_from_latest_snapshot_archives(accounts_file_provider: AccountsFileProvider) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();
        let key3 = Keypair::new();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank0
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank1
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank1
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );

        let full_snapshot_slot = slot;
        bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        bank3
            .transfer(2 * LAMPORTS_PER_SOL, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank4 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank3, leader, slot);
        bank4
            .transfer(3 * LAMPORTS_PER_SOL, &mint_keypair, &key3.pubkey())
            .unwrap();
        bank4.fill_bank_with_ticks_for_tests();
        bank4.set_block_id(Some(BlockId::default()));

        bank_to_incremental_snapshot_archive(&snapshot_config, &bank4, full_snapshot_slot).unwrap();

        let (deserialized_bank, ..) = bank_from_latest_snapshot_archives(
            &[accounts_dir],
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(deserialized_bank, *bank4);
    }

    /// Ensure bank_from_snapshot_archives() catches a snapshot with incorrect capitalization.
    #[test]
    fn test_bank_from_snapshot_archives_bad_capitalization() {
        let genesis_config = GenesisConfig::default();
        let bank = Bank::new_for_tests(&genesis_config);
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        // freeze the bank before mucking with capitalization, since
        // freezing also changes capitalization (fees, incinerator, etc).
        bank.freeze();

        let good_capitalization = bank.capitalization();
        let bad_capitalization = good_capitalization + 1;
        bank.set_capitalization_for_tests(bad_capitalization);

        let snapshot_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config =
            snapshot_config_for_tests(&snapshot_dir, &snapshot_dir, &snapshot_dir);
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank).unwrap();

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let error = bank_from_snapshot_archives(
            &[accounts_dir],
            &full_snapshot_archive_info,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            Some(*bank.leader()),
            None,
            false,
            ACCOUNTS_DB_CONFIG_FOR_TESTING,
            None,
            Arc::default(),
        )
        .unwrap_err();

        match error {
            SnapshotError::MismatchedCapitalization(expected, calculated) => {
                assert_eq!(expected, bad_capitalization);
                assert_eq!(calculated, good_capitalization);
            }
            _ => {
                panic!("wrong error");
            }
        }
    }

    /// Test that the full tombstone path works end to end across snapshots.
    /// Here's the scenario:
    ///
    /// slot 1:
    ///     - fund Account1 (from Account2) to bring it to life
    ///     - take a full snapshot, capturing Account1 with a non-zero balance
    /// slot 2:
    ///     - drain Account1 back to zero lamports (send to Account2)
    ///     - root and flush so slot 2's storage (holding the zero-lamport Account1) is written
    /// slot 3:
    ///     - update Account2 again so its slot-2 version dies, giving slot 2 dead bytes
    ///     - root, flush, and clean so the slot-1 (funded) version of Account1 is removed, leaving
    ///       the zero-lamport account at slot 2 as the lone reference
    ///     - shrink slot 2 into a tombstone: Account1 is removed from the index, its bytes retained
    ///     - take an incremental snapshot, which must carry the tombstone
    ///     - ensure deserializing from full + incremental is equal to this bank
    ///     - ensure Account1 hasn't come back from the dead
    ///
    /// The full snapshot is older than slot 2, so shrink must NOT purge the zero-lamport account; it
    /// has to retain the bytes as a tombstone. The incremental snapshot then carries that tombstone
    /// so that rebuilding from full + incremental overrides the still-funded full-snapshot version
    /// and the account ends up deleted. If the tombstone were dropped during shrink, the rebuild
    /// would resurrect Account1 from the full snapshot and the checks below would fail.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_incremental_snapshots_handle_tombstones(accounts_file_provider: AccountsFileProvider) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );

        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        // test expects 0 transaction fee
        genesis_config.fee_rate_governor = solana_fee_calculator::FeeRateGovernor::new(0, 0);

        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };

        let lamports_to_transfer = 123_456 * LAMPORTS_PER_SOL;
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![accounts_dir.clone()],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let full_snapshot_slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank0,
            leader,
            full_snapshot_slot,
        );
        bank1
            .transfer(lamports_to_transfer, &key2, &key1.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let zeroed_slot = full_snapshot_slot + 1;
        let bank2 =
            Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, zeroed_slot);
        bank2
            .transfer(lamports_to_transfer, &key1, &key2.pubkey())
            .unwrap();
        assert_eq!(
            bank2.get_balance(&key1.pubkey()),
            0,
            "Ensure Account1's balance is zero"
        );
        bank2.fill_bank_with_ticks_for_tests();
        bank2.set_block_id(Some(BlockId::default()));
        // root and flush so slot 2's storage holding the zero-lamport Account1 is written
        bank2.squash();
        bank2.force_flush_accounts_cache();

        let slot = zeroed_slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        bank3
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();
        bank3.set_block_id(Some(BlockId::default()));

        // flush and clean so slot 1's funded Account1 is removed, leaving the zero-lamport account
        // at slot 2 as the lone reference
        bank3.squash();
        bank3.force_flush_accounts_cache();
        bank3.clean_accounts();

        let accounts_db = &bank3.rc.accounts.accounts_db;
        // full snapshot is older than slot 2, so shrink keeps the tombstone instead of purging
        accounts_db.set_latest_full_snapshot_slot(full_snapshot_slot);
        assert!(
            !accounts_db
                .get_storages(zeroed_slot..zeroed_slot + 1)
                .0
                .is_empty(),
            "Ensure the zeroed slot's storage is retained so the tombstone survives for the \
             incremental snapshot"
        );

        let incremental_snapshot_archive_info =
            bank_to_incremental_snapshot_archive(&snapshot_config, &bank3, full_snapshot_slot)
                .unwrap();

        let deserialized_bank = bank_from_snapshot_archives(
            slice::from_ref(&accounts_dir),
            &full_snapshot_archive_info,
            Some(&incremental_snapshot_archive_info),
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            deserialized_bank, *bank3,
            "Ensure rebuilding from full + incremental (with the tombstone) matches the live bank"
        );
        assert!(
            deserialized_bank
                .get_account_modified_slot(&key1.pubkey())
                .is_none(),
            "Ensure Account1 has not been brought back from the dead"
        );
    }

    /// Test that cleaning works well in the edge cases of zero-lamport accounts and snapshots.
    /// Here's the scenario:
    ///
    /// slot 1:
    ///     - send some lamports to Account1 (from Account2) to bring it to life
    ///     - take a full snapshot
    /// slot 2:
    ///     - make Account1 have zero lamports (send back to Account2)
    ///     - take an incremental snapshot
    ///     - ensure deserializing from this snapshot is equal to this bank
    /// slot 3:
    ///     - remove Account2's reference back to slot 2 by transferring from the mint to Account2
    /// slot 4:
    ///     - ensure `clean_accounts()` has run and that Account1 is gone
    ///     - take another incremental snapshot
    ///     - ensure deserializing from this snapshots is equal to this bank
    ///     - ensure Account1 hasn't come back from the dead
    ///
    /// The check at slot 4 will fail with the pre-incremental-snapshot cleaning logic.  Because
    /// of the cleaning/purging at slot 4, the incremental snapshot at slot 4 will no longer have
    /// information about Account1, but the full snapshost _does_ have info for Account1, which is
    /// no longer correct!
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_incremental_snapshots_handle_zero_lamport_accounts(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();

        let (_tmp_dir, accounts_dir) = create_tmp_accounts_dir_for_tests();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let incremental_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &incremental_snapshot_archives_dir,
        );

        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        // test expects 0 transaction fee
        genesis_config.fee_rate_governor = solana_fee_calculator::FeeRateGovernor::new(0, 0);

        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };

        let lamports_to_transfer = 123_456 * LAMPORTS_PER_SOL;
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![accounts_dir.clone()],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(lamports_to_transfer, &key2, &key1.pubkey())
            .unwrap();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let full_snapshot_slot = slot;
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        let blockhash = bank2.last_blockhash();
        let tx = SanitizedTransaction::from_transaction_for_tests(system_transaction::transfer(
            &key1,
            &key2.pubkey(),
            lamports_to_transfer,
            blockhash,
        ));
        let fee = bank2.get_fee_for_message(tx.message()).unwrap();
        let tx = system_transaction::transfer(
            &key1,
            &key2.pubkey(),
            lamports_to_transfer - fee,
            blockhash,
        );
        bank2.process_transaction(&tx).unwrap();
        assert_eq!(
            bank2.get_balance(&key1.pubkey()),
            0,
            "Ensure Account1's balance is zero"
        );
        bank2.fill_bank_with_ticks_for_tests();
        bank2.set_block_id(Some(BlockId::default()));

        // Take an incremental snapshot and then do a roundtrip on the bank and ensure it
        // deserializes correctly.
        let incremental_snapshot_archive_info =
            bank_to_incremental_snapshot_archive(&snapshot_config, &bank2, full_snapshot_slot)
                .unwrap();
        let deserialized_bank = bank_from_snapshot_archives(
            slice::from_ref(&accounts_dir),
            &full_snapshot_archive_info,
            Some(&incremental_snapshot_archive_info),
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config.clone(),
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            deserialized_bank, *bank2,
            "Ensure rebuilding from an incremental snapshot works"
        );

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        // Update Account2 so that it no longer holds a reference to slot2
        bank3
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank4 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank3, leader, slot);
        bank4.fill_bank_with_ticks_for_tests();

        // Ensure account1 has been cleaned/purged from everywhere
        bank4.squash();
        bank4.clean_accounts();
        assert!(
            bank4.get_account_modified_slot(&key1.pubkey()).is_none(),
            "Ensure Account1 has been cleaned and purged from AccountsDb"
        );
        bank4.set_block_id(Some(BlockId::default()));

        // Take an incremental snapshot and then do a roundtrip on the bank and ensure it
        // deserializes correctly
        let incremental_snapshot_archive_info =
            bank_to_incremental_snapshot_archive(&snapshot_config, &bank4, full_snapshot_slot)
                .unwrap();

        let deserialized_bank = bank_from_snapshot_archives(
            &[accounts_dir],
            &full_snapshot_archive_info,
            Some(&incremental_snapshot_archive_info),
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            deserialized_bank, *bank4,
            "Ensure rebuilding from an incremental snapshot works",
        );
        assert!(
            deserialized_bank
                .get_account_modified_slot(&key1.pubkey())
                .is_none(),
            "Ensure Account1 has not been brought back from the dead"
        );
    }

    /// Regression test for https://github.com/anza-xyz/agave/issues/16905.
    ///
    /// A snapshot package contains a list of storages to archive. After it is created,
    /// and before snapshot archiving completes, `clean` can run and could mark every account
    /// in a storage as obsolete (this could happen if there was a flush-without-clean).
    /// That storage would have no accounts to snapshot, creating a zero-byte append vec.
    /// Loading such a snapshot archive would previously fail.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_snapshot_with_storage_entirely_obsolete(accounts_file_provider: AccountsFileProvider) {
        let genesis_config = GenesisConfig::default();
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let bank0_slot = bank0.slot();
        let leader = *bank0.leader();
        bank0.fill_bank_with_ticks_for_tests();

        let bank1 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank0,
            leader,
            bank0_slot + 1,
        );
        let bank1_slot = bank1.slot();
        bank1.fill_bank_with_ticks_for_tests();
        bank1.squash();
        bank1.force_flush_accounts_cache();

        // Rewrite every account from slot 1 in slot 2, so they are all obsolete as of slot 2.
        let bank2 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank1,
            leader,
            bank1_slot + 1,
        );
        let bank2_slot = bank2.slot();
        let storage1 = bank2
            .rc
            .accounts
            .accounts_db
            .storage
            .get_slot_storage_entry(bank1_slot)
            .unwrap();
        storage1
            .accounts
            .scan_pubkeys(|pubkey| bank2.store_account(pubkey, &bank2.get_account(pubkey).unwrap()))
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();
        bank2.set_block_id(Some(BlockId::default()));
        bank2.squash();

        // Flush without reclaiming, since that would remove slot 1's storage.
        bank2
            .rc
            .accounts
            .accounts_db
            .flush_accounts_cache_slot_for_tests(bank2_slot);
        storage1.mark_all_accounts_obsolete_for_tests(bank2_slot);

        // Take the snapshot. Previously, it would contain a zero-byte append vec.
        let bank_snapshots_dir = TempDir::new().unwrap();
        let snapshot_archives_dir = TempDir::new().unwrap();
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &snapshot_archives_dir,
            &snapshot_archives_dir,
        );
        let snapshot = bank_to_full_snapshot_archive(&snapshot_config, &bank2).unwrap();

        // Load the snapshot. Previously, this would fail.
        let accounts_dir = TempDir::new().unwrap();
        let roundtrip_bank = bank_from_snapshot_archives(
            &[accounts_dir.path().to_path_buf()],
            &snapshot,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            Some(leader), // genesis doesn't have a staked node
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(*bank2, roundtrip_bank);
    }

    #[test]
    fn test_bank_fields_from_snapshot() {
        let key1 = Keypair::new();

        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let (bank0, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let leader = *bank0.leader();
        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1.fill_bank_with_ticks_for_tests();
        bank1.set_block_id(Some(BlockId::default()));

        let all_snapshots_dir = tempfile::TempDir::new().unwrap();

        let snapshot_config =
            snapshot_config_for_tests(&all_snapshots_dir, &all_snapshots_dir, &all_snapshots_dir);
        let full_snapshot_slot = slot;
        bank_to_full_snapshot_archive(&snapshot_config, &bank1).unwrap();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2
            .transfer(LAMPORTS_PER_SOL, &mint_keypair, &key1.pubkey())
            .unwrap();
        bank2.fill_bank_with_ticks_for_tests();
        bank2.set_block_id(Some(BlockId::default()));

        bank_to_incremental_snapshot_archive(&snapshot_config, &bank2, full_snapshot_slot).unwrap();

        let bank_fields = bank_fields_from_snapshot_archives(&snapshot_config).unwrap();
        assert_eq!(bank_fields.slot, bank2.slot());
        assert_eq!(bank_fields.parent_slot, bank2.parent_slot());
        assert_eq!(bank_fields.bank_hash_stats, bank2.get_bank_hash_stats());
    }

    #[test]
    fn test_bank_snapshot_dir_storages_list() {
        let bank = Bank::new_for_tests(&GenesisConfig::default());
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();

        let bank_snapshot_dir = get_bank_snapshot_dir(&bank_snapshots_dir, bank.slot());
        let storages_list_file =
            bank_snapshot_dir.join(snapshot_paths::SNAPSHOT_STORAGES_LIST_FILENAME);
        assert!(fs::metadata(&storages_list_file).is_ok());

        assert!(purge_bank_snapshot(&bank_snapshot_dir).is_ok());
        assert!(fs::metadata(&bank_snapshot_dir).is_err());
    }

    #[test]
    fn test_bank_snapshot_dir_startup_hints() {
        let bank = Bank::new_for_tests(&GenesisConfig::default());
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();

        let bank_snapshot_dir = get_bank_snapshot_dir(&bank_snapshots_dir, bank.slot());
        let startup_hints = snapshot_utils::read_startup_hints(&bank_snapshot_dir)
            .unwrap()
            .unwrap();
        let num_accounts = bank.rc.accounts.accounts_db.accounts_index.num_accounts() as u64;
        assert_ne!(num_accounts, 0);
        assert_eq!(startup_hints.num_accounts(), Some(num_accounts));

        // A truncated file is corrupt local state, not a missing hint
        let startup_hints_path =
            bank_snapshot_dir.join(snapshot_paths::SNAPSHOT_STARTUP_HINTS_FILENAME);
        fs::write(&startup_hints_path, [0u8; 3]).unwrap();
        assert!(snapshot_utils::read_startup_hints(&bank_snapshot_dir).is_err());

        // An oversized file is rejected before being read
        fs::write(
            &startup_hints_path,
            vec![0u8; snapshot_utils::MAX_STARTUP_HINTS_FILE_SIZE as usize + 1],
        )
        .unwrap();
        assert!(snapshot_utils::read_startup_hints(&bank_snapshot_dir).is_err());

        // Snapshots predating the hints file still load
        fs::remove_file(&startup_hints_path).unwrap();
        assert!(
            snapshot_utils::read_startup_hints(&bank_snapshot_dir)
                .unwrap()
                .is_none()
        );
    }

    /// Test versioning when fastbooting
    /// If the storages flushed file is present, fastboot should always pass
    /// If only the fastboot version file is present, the version should be checked for compatibility
    #[test]
    fn test_fastboot_versioning() {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let _bank = create_snapshot_dirs_for_tests(&genesis_config, &bank_snapshots_dir, 3, true);

        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &bank_snapshots_dir,
            &bank_snapshots_dir,
        );

        // Verify the snapshot is found with all files present
        let snapshot = get_highest_loadable_bank_snapshot(&snapshot_config).unwrap();
        assert_eq!(snapshot.slot, 3);

        // Test 1: Modify the version in the fastboot version file to something newer
        // than current
        let complete_flag_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_FASTBOOT_VERSION_FILENAME);
        let version = fs::read_to_string(&complete_flag_file).unwrap();
        let version = Version::parse(&version).unwrap();
        let new_version = Version::new(version.major + 1, version.minor, version.patch);

        fs::write(&complete_flag_file, new_version.to_string()).unwrap();

        // With an invalid version, the snapshot will be considered invalid
        let new_snapshot = get_highest_loadable_bank_snapshot(&snapshot_config);
        assert!(new_snapshot.is_none());

        // Test 2: Remove the bank snapshot version file
        let complete_flag_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_VERSION_FILENAME);
        fs::remove_file(complete_flag_file).unwrap();

        // This will now find the previous entry in the directory, which is slot 2
        let snapshot = get_highest_loadable_bank_snapshot(&snapshot_config).unwrap();
        assert_eq!(snapshot.slot, 2);

        // Test 3: Remove the fastboot version file
        let fastboot_version_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_FASTBOOT_VERSION_FILENAME);
        fs::remove_file(fastboot_version_file).unwrap();

        // The fastboot file is not found, no loadable snapshot is found
        let snapshot = get_highest_loadable_bank_snapshot(&snapshot_config);
        assert!(snapshot.is_none());
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_get_highest_bank_snapshot(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            4,
            should_finalize,
        );

        let snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        assert_eq!(snapshot.slot, 4);

        let version_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_VERSION_FILENAME);
        fs::remove_file(version_file).unwrap();
        // The incomplete snapshot dir should still exist
        let snapshot_dir_4 = snapshot.snapshot_dir;
        assert!(snapshot_dir_4.exists());
        let snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        assert_eq!(snapshot.slot, 3);

        let snapshot_version_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_VERSION_FILENAME);
        fs::remove_file(snapshot_version_file).unwrap();
        let snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        assert_eq!(snapshot.slot, 2);

        let status_cache_file = snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_STATUS_CACHE_FILENAME);
        fs::remove_file(status_cache_file).unwrap();
        let snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        assert_eq!(snapshot.slot, 1);
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_purge_incomplete_bank_snapshots(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            2,
            should_finalize,
        );

        // remove the "version" files so the snapshots will be purged
        for slot in [1, 2] {
            let bank_snapshot_dir = get_bank_snapshot_dir(&bank_snapshots_dir, slot);
            let version_file = bank_snapshot_dir.join(snapshot_paths::SNAPSHOT_VERSION_FILENAME);
            fs::remove_file(version_file).unwrap();
        }

        purge_incomplete_bank_snapshots(&bank_snapshots_dir);

        // ensure the bank snapshots dirs are gone
        for slot in [1, 2] {
            let bank_snapshot_dir = get_bank_snapshot_dir(&bank_snapshots_dir, slot);
            assert!(!bank_snapshot_dir.exists());
        }
    }

    /// Test that snapshots correctly handle zero lamport accounts
    ///
    /// slot 1:
    ///     - send some lamports to Account1 (from Account2) to bring it to life
    ///     - Send some lamports to Account3 (from mint) to preserve this slot
    ///     - Root slot 1 and flush write cache
    /// slot 2:
    ///     - make Account1 have zero lamports (send back to Account2)
    /// slot 3:
    ///     - remove Account2's reference back to slot 2 by transferring from the mint to Account2
    ///     - take a full snap shot
    ///     - verify that recovery from full snapshot does not bring account1 back to life
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_snapshots_handle_zero_lamport_accounts(accounts_file_provider: AccountsFileProvider) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();
        let key3 = Keypair::new();

        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let full_snapshot_archives_dir = tempfile::TempDir::new().unwrap();
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );

        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };

        let lamports_to_transfer = 123_456 * LAMPORTS_PER_SOL;
        let bank_test_config = BankTestConfig {
            accounts_db_config: accounts_db_config.clone(),
        };

        let (bank0, bank_forks) =
            Bank::new_with_paths_for_tests(&genesis_config, Some(bank_test_config), vec![], None)
                .wrap_with_bank_forks_for_tests();

        let leader = *bank0.leader();

        bank0
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();

        bank0.fill_bank_with_ticks_for_tests();

        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1
            .transfer(lamports_to_transfer, &key2, &key1.pubkey())
            .unwrap();
        bank1
            .transfer(lamports_to_transfer, &mint_keypair, &key3.pubkey())
            .unwrap();

        bank1.fill_bank_with_ticks_for_tests();

        // Force rooting of slot1
        bank1.squash();
        bank1.force_flush_accounts_cache();

        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        let blockhash = bank2.last_blockhash();
        let tx = SanitizedTransaction::from_transaction_for_tests(system_transaction::transfer(
            &key1,
            &key2.pubkey(),
            lamports_to_transfer,
            blockhash,
        ));

        let fee = bank2.get_fee_for_message(tx.message()).unwrap();
        bank2
            .transfer(lamports_to_transfer - fee, &key1, &key2.pubkey())
            .unwrap();

        assert_eq!(
            bank2.get_balance(&key1.pubkey()),
            0,
            "Ensure Account1's balance is zero"
        );
        bank2.fill_bank_with_ticks_for_tests();

        let slot = slot + 1;
        let bank3 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank2, leader, slot);
        // Update Account2 so that it no longer holds a reference to slot2
        bank3
            .transfer(lamports_to_transfer, &mint_keypair, &key2.pubkey())
            .unwrap();
        bank3.fill_bank_with_ticks_for_tests();
        bank3.set_block_id(Some(BlockId::default()));

        assert!(
            bank3.get_account_modified_slot(&key1.pubkey()).is_none(),
            "Ensure Account1 has been cleaned and purged from AccountsDb"
        );

        // Take full snapshot and then do a roundtrip on the bank and ensure it
        // deserializes correctly
        let snapshot_config = snapshot_config_for_tests(
            &bank_snapshots_dir,
            &full_snapshot_archives_dir,
            &full_snapshot_archives_dir,
        );
        let full_snapshot_archive_info =
            bank_to_full_snapshot_archive(&snapshot_config, &bank3).unwrap();

        let accounts_dir = tempfile::TempDir::new().unwrap();
        let deserialized_bank = bank_from_snapshot_archives(
            &[accounts_dir.path().to_path_buf()],
            &full_snapshot_archive_info,
            None,
            &snapshot_config,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();

        assert!(
            deserialized_bank
                .get_account_modified_slot(&key1.pubkey())
                .is_none(),
            "Ensure Account1 has not been brought back from the dead"
        );

        assert_eq!(*bank3, deserialized_bank);
    }

    /// Test that fastboot correctly handles zero lamport accounts
    ///
    /// slot 0:
    ///     - send some lamports to Account2 (from mint) to bring it to life
    ///     - send some lamports to Account1 (from mint) to bring it to life
    ///
    /// slot 1:
    ///     - send all lamports to account2 from account1 to make account1 zero lamport
    ///
    /// slot 2:
    ///     - send all lamports from account2 to the mint to make account2 zero lamport
    ///
    /// If zero lamport accounts are not handled correctly, Account1 or Account2 will come back
    /// failing the test
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_fastboot_handle_zero_lamport_accounts(accounts_file_provider: AccountsFileProvider) {
        let key1 = Keypair::new();
        let key2 = Keypair::new();

        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let GenesisConfigInfo {
            mut genesis_config,
            mint_keypair: mint,
            ..
        } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );

        // Disable fees so fees don't need to be calculated
        genesis_config.fee_rate_governor = solana_fee_calculator::FeeRateGovernor::new(0, 0);
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };

        let lamports = 123_456 * LAMPORTS_PER_SOL;

        let (bank0, bank_forks) = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        )
        .wrap_with_bank_forks_for_tests();
        let leader = *bank0.leader();
        bank0.transfer(lamports, &mint, &key2.pubkey()).unwrap();
        bank0.transfer(lamports, &mint, &key1.pubkey()).unwrap();
        bank0.fill_bank_with_ticks_for_tests();

        // Squash and flush bank0 to ensure slot0 data is not cleaned before being written to storage
        bank0.squash();
        bank0.force_flush_accounts_cache();

        // In slot 1 transfer from key1 to key2, such that key1 becomes zero lamport
        let slot = 1;
        let bank1 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank0, leader, slot);
        bank1.transfer(lamports, &key1, &key2.pubkey()).unwrap();
        assert_eq!(bank1.get_balance(&key1.pubkey()), 0,);
        bank1.fill_bank_with_ticks_for_tests();

        // In slot 2 transfer into key2 to mint such that key2 becomes zero lamport
        let slot = slot + 1;
        let bank2 = Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank1, leader, slot);
        bank2.transfer(lamports * 2, &key2, &mint.pubkey()).unwrap();
        bank2.fill_bank_with_ticks_for_tests();
        bank2.set_block_id(Some(BlockId::default()));
        assert_eq!(bank2.get_balance(&key2.pubkey()), 0);

        // Take a bank snapshot, passing `true` for `should_finalize`.
        // This ensures that `serialize_snapshot` performs all necessary steps to create
        // a snapshot that supports fastbooting.
        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank2,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();

        let account_paths = &bank2.rc.accounts.accounts_db.paths;
        let bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();

        let deserialized_bank = bank_from_snapshot_dir(
            account_paths,
            &bank_snapshot,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();

        // Ensure both accounts are still zero lamport
        assert_eq!(deserialized_bank.get_balance(&key1.pubkey()), 0);
        assert_eq!(deserialized_bank.get_balance(&key2.pubkey()), 0);

        // Ensure the deserialized bank matches the original bank
        assert_eq!(*bank2, deserialized_bank);
    }

    /// Test that removing the obsolete accounts file causes fastboot to fail.
    /// Fastboot requires obsolete accounts files as of Version 2.0.0.
    #[test]
    #[should_panic(expected = "failed to read obsolete accounts file")]
    fn test_fastboot_missing_obsolete_accounts() {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let bank = create_snapshot_dirs_for_tests(&genesis_config, &bank_snapshots_dir, 3, true);

        let account_paths = &bank.rc.accounts.accounts_db.paths;
        let bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();

        // Remove the obsolete account file
        let obsolete_accounts_file = bank_snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_OBSOLETE_ACCOUNTS_FILENAME);
        fs::remove_file(obsolete_accounts_file).unwrap();

        bank_from_snapshot_dir(
            account_paths,
            &bank_snapshot,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            false,
            ACCOUNTS_DB_CONFIG_FOR_TESTING,
            None,
            Arc::default(),
        )
        .unwrap();
    }

    #[test_matrix(
        [AccountsFileProvider::AppendVec, AccountsFileProvider::Split],
        [false, true]
    )]
    fn test_bank_from_snapshot_dir_good(
        accounts_file_provider: AccountsFileProvider,
        verify_index: bool,
    ) {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let bank = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        );
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        // Take a bank snapshot, passing `true` for `should_finalize`.
        // This ensures that `serialize_snapshot` performs all necessary steps to create
        // a snapshot that supports fastbooting.
        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();

        let bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        let account_paths = &bank.rc.accounts.accounts_db.paths;

        let bank_constructed = bank_from_snapshot_dir(
            account_paths,
            &bank_snapshot,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None, // leader_for_tests
            None,
            verify_index,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(bank_constructed, bank);

        // Verify that the next_append_vec_id tracking is correct
        let mut max_id = 0;
        for path in account_paths {
            fs::read_dir(path).unwrap().for_each(|entry| {
                let path = entry.unwrap().path();
                let filename = path.file_name().unwrap();
                let parsed_filename = parse_storage_filename(filename.to_str().unwrap()).unwrap();
                max_id = std::cmp::max(max_id, parsed_filename.id);
            });
        }
        let next_id = bank.accounts().accounts_db.next_id.load(Ordering::Relaxed);
        assert_eq!(max_id, next_id - 1);
    }

    /// Drop a stale `<slot>.<id>` file into the account_paths run dir before calling
    /// `bank_from_snapshot_dir`, and verify that the fastboot rebuild path removes it (because
    /// the `(slot, id)` pair isn't in the storages list) while keeping the snapshot's own
    /// storage files in place and producing a working bank.
    #[test_case(AccountsFileProvider::AppendVec)]
    #[test_case(AccountsFileProvider::Split)]
    fn test_bank_from_snapshot_dir_prunes_stale_storage(
        accounts_file_provider: AccountsFileProvider,
    ) {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config_with_leader(
            1_000_000 * LAMPORTS_PER_SOL,
            &Pubkey::new_unique(),
            1_000_000 * LAMPORTS_PER_SOL,
        );
        let accounts_db_config = AccountsDbConfig {
            accounts_file_provider,
            ..ACCOUNTS_DB_CONFIG_FOR_TESTING
        };
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let bank = Bank::new_with_paths_for_tests(
            &genesis_config,
            Some(BankTestConfig {
                accounts_db_config: accounts_db_config.clone(),
            }),
            vec![],
            None,
        );
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();
        let bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        let account_paths = &bank.rc.accounts.accounts_db.paths;

        // Collect the legit paths (created by `create_bank_snapshot_from_bank` above) before
        // we drop any stale files, so we can assert they survive the prune.
        let pre_load_legit_files: Vec<_> = account_paths
            .iter()
            .flat_map(|account_path| {
                fs::read_dir(account_path)
                    .unwrap()
                    .map(|e| e.unwrap().path())
            })
            .collect();
        assert!(
            !pre_load_legit_files.is_empty(),
            "expected at least one accounts storage file"
        );

        // Pick a `(slot, id)` that the snapshot doesn't reference. The snapshot only covers
        // storages up to `bank.slot()`, so a far-future slot is guaranteed to be stale.
        let stale_slot = bank.slot() + 1_000;
        let stale_id = AccountsFileId::MAX;
        let stale_files: Vec<_> = account_paths
            .iter()
            .flat_map(|account_path| {
                ["", ".meta", ".data"].map(|suffix| {
                    let stale = account_path.join(format!("{stale_slot}.{stale_id}{suffix}"));
                    fs::write(&stale, b"junk").unwrap();
                    stale
                })
            })
            .collect();

        let bank_constructed = bank_from_snapshot_dir(
            account_paths,
            &bank_snapshot,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            None,
            None,
            false,
            accounts_db_config,
            None,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(bank_constructed, bank);

        for stale in stale_files {
            assert!(
                !stale.exists(),
                "stale storage file '{}' should have been pruned",
                stale.display(),
            );
        }
        for legit in pre_load_legit_files {
            assert!(
                legit.exists(),
                "snapshot storage file '{}' should have survived the prune",
                legit.display(),
            );
        }
    }

    /// Ensure bank_from_snapshot_dir() catches a snapshot with incorrect capitalization.
    #[test]
    fn test_bank_from_snapshot_dir_bad_capitalization() {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let bank = Bank::new_for_tests(&genesis_config);
        bank.fill_bank_with_ticks_for_tests();
        bank.set_block_id(Some(BlockId::default()));

        // freeze the bank before mucking with capitalization, since
        // freezing also changes capitalization (fees, incinerator, etc).
        bank.freeze();

        let good_capitalization = bank.capitalization();
        let bad_capitalization = good_capitalization + 1;
        bank.set_capitalization_for_tests(bad_capitalization);

        create_bank_snapshot_from_bank(
            &bank_snapshots_dir,
            &bank,
            SnapshotVersion::default(),
            true,
        )
        .unwrap();

        let bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();
        let account_paths = &bank.rc.accounts.accounts_db.paths;
        let error = bank_from_snapshot_dir(
            account_paths,
            &bank_snapshot,
            &genesis_config,
            &RuntimeConfig::default(),
            None,
            Some(*bank.leader()),
            None,
            false,
            ACCOUNTS_DB_CONFIG_FOR_TESTING,
            None,
            Arc::default(),
        )
        .unwrap_err();

        match error {
            SnapshotError::MismatchedCapitalization(expected, calculated) => {
                assert_eq!(expected, bad_capitalization);
                assert_eq!(calculated, good_capitalization);
            }
            _ => {
                panic!("wrong error");
            }
        }
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_purge_all_bank_snapshots(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            10,
            should_finalize,
        );
        // Keep bank in this scope so that its account_paths tmp dirs are not released, and purge_all_bank_snapshots
        // can clear the account hardlinks correctly.

        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 10);
        purge_all_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 0);
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_purge_old_bank_snapshots(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            10,
            should_finalize,
        );
        // Keep bank in this scope so that its account_paths tmp dirs are not released, and purge_old_bank_snapshots
        // can clear the account hardlinks correctly.

        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 10);

        purge_old_bank_snapshots(&bank_snapshots_dir, 2);

        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 2);

        purge_old_bank_snapshots(&bank_snapshots_dir, 2);
        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 2);

        purge_old_bank_snapshots(&bank_snapshots_dir, 0);
        assert_eq!(get_bank_snapshots(&bank_snapshots_dir).len(), 0);
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_purge_bank_snapshots_older_than_slot(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();

        // The bank must stay in scope to ensure the temp dirs that it holds are not dropped
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            9,
            should_finalize,
        );
        let bank_snapshots_before = get_bank_snapshots(&bank_snapshots_dir);

        purge_bank_snapshots_older_than_slot(&bank_snapshots_dir, 0);
        let bank_snapshots_after = get_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(bank_snapshots_before.len(), bank_snapshots_after.len());

        purge_bank_snapshots_older_than_slot(&bank_snapshots_dir, 3);
        let bank_snapshots_after = get_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(bank_snapshots_before.len(), bank_snapshots_after.len() + 2);

        purge_bank_snapshots_older_than_slot(&bank_snapshots_dir, 8);
        let bank_snapshots_after = get_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(bank_snapshots_before.len(), bank_snapshots_after.len() + 7);

        purge_bank_snapshots_older_than_slot(&bank_snapshots_dir, Slot::MAX);
        let bank_snapshots_after = get_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(bank_snapshots_before.len(), bank_snapshots_after.len() + 9);
        assert!(bank_snapshots_after.is_empty());
    }

    #[test_case(false)]
    #[test_case(true)]
    fn test_purge_old_bank_snapshots_at_startup(should_finalize: bool) {
        let genesis_config = GenesisConfig::default();
        let bank_snapshots_dir = tempfile::TempDir::new().unwrap();

        // The bank must stay in scope to ensure the temp dirs that it holds are not dropped
        let _bank = create_snapshot_dirs_for_tests(
            &genesis_config,
            &bank_snapshots_dir,
            9,
            should_finalize,
        );

        purge_old_bank_snapshots_at_startup(&bank_snapshots_dir);

        let bank_snapshots = get_bank_snapshots(&bank_snapshots_dir);
        assert_eq!(bank_snapshots.len(), 1);
        assert_eq!(bank_snapshots.first().unwrap().slot, 9);
    }

    #[test]
    fn test_verify_slot_deltas_structural_bad_too_many_entries() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let bank_slot = max_root_entries as Slot + 1;
        let slot_deltas: Vec<_> = (0..bank_slot)
            .map(|slot| (slot, true, Status::default()))
            .collect();

        let result =
            verify_slot_deltas_structural(slot_deltas.as_slice(), bank_slot, max_root_entries);
        assert_eq!(
            result,
            Err(VerifySlotDeltasError::TooManyEntries(
                max_root_entries + 1,
                max_root_entries
            )),
        );
    }

    #[test]
    fn test_verify_slot_deltas_structural_good() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        // NOTE: slot deltas do not need to be sorted
        let slot_deltas = vec![
            (222, true, Status::default()),
            (333, true, Status::default()),
            (111, true, Status::default()),
        ];

        let bank_slot = 333;
        let result =
            verify_slot_deltas_structural(slot_deltas.as_slice(), bank_slot, max_root_entries);
        assert_eq!(
            result,
            Ok(VerifySlotDeltasStructuralInfo {
                slots: HashSet::from([111, 222, 333])
            })
        );
    }

    #[test]
    fn test_verify_slot_deltas_structural_bad_slot_not_root() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let slot_deltas = vec![
            (111, true, Status::default()),
            (222, false, Status::default()), // <-- slot is not a root
            (333, true, Status::default()),
        ];

        let bank_slot = 333;
        let result =
            verify_slot_deltas_structural(slot_deltas.as_slice(), bank_slot, max_root_entries);
        assert_eq!(result, Err(VerifySlotDeltasError::SlotIsNotRoot(222)));
    }

    #[test]
    fn test_verify_slot_deltas_structural_bad_slot_greater_than_bank() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let slot_deltas = vec![
            (222, true, Status::default()),
            (111, true, Status::default()),
            (555, true, Status::default()), // <-- slot is greater than the bank slot
        ];

        let bank_slot = 444;
        let result =
            verify_slot_deltas_structural(slot_deltas.as_slice(), bank_slot, max_root_entries);
        assert_eq!(
            result,
            Err(VerifySlotDeltasError::SlotGreaterThanMaxRoot(
                555, bank_slot
            )),
        );
    }

    #[test]
    fn test_verify_slot_deltas_structural_bad_slot_has_multiple_entries() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let slot_deltas = vec![
            (111, true, Status::default()),
            (222, true, Status::default()),
            (111, true, Status::default()), // <-- slot is a duplicate
        ];

        let bank_slot = 222;
        let result =
            verify_slot_deltas_structural(slot_deltas.as_slice(), bank_slot, max_root_entries);
        assert_eq!(
            result,
            Err(VerifySlotDeltasError::SlotHasMultipleEntries(111)),
        );
    }

    #[test]
    fn test_verify_slot_deltas_with_history_good() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let mut slots_from_slot_deltas = HashSet::default();
        let mut slot_history = SlotHistory::default();
        // note: slot history expects slots to be added in numeric order
        for slot in [0, 111, 222, 333, 444] {
            slots_from_slot_deltas.insert(slot);
            slot_history.add(slot);
        }

        let bank_slot = 444;
        let result = verify_slot_deltas_with_history(
            &slots_from_slot_deltas,
            &slot_history,
            bank_slot,
            max_root_entries,
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn test_verify_slot_deltas_with_history_bad_slot_not_in_history() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let slots_from_slot_deltas = HashSet::from([
            0, // slot history has slot 0 added by default
            444, 222,
        ]);
        let mut slot_history = SlotHistory::default();
        slot_history.add(444); // <-- slot history is missing slot 222

        let bank_slot = 444;
        let result = verify_slot_deltas_with_history(
            &slots_from_slot_deltas,
            &slot_history,
            bank_slot,
            max_root_entries,
        );

        assert_eq!(
            result,
            Err(VerifySlotDeltasError::SlotNotFoundInHistory(222)),
        );
    }

    #[test]
    fn test_verify_slot_deltas_with_history_bad_slot_not_in_deltas() {
        let max_root_entries = StatusCache::<()>::default().max_root_entries();
        let slots_from_slot_deltas = HashSet::from([
            0, // slot history has slot 0 added by default
            444, 222,
            // <-- slot deltas is missing slot 333
        ]);
        let mut slot_history = SlotHistory::default();
        slot_history.add(222);
        slot_history.add(333);
        slot_history.add(444);

        let bank_slot = 444;
        let result = verify_slot_deltas_with_history(
            &slots_from_slot_deltas,
            &slot_history,
            bank_slot,
            max_root_entries,
        );

        assert_eq!(
            result,
            Err(VerifySlotDeltasError::SlotNotFoundInDeltas(333)),
        );
    }

    #[test]
    fn test_verify_slot_history_good() {
        let mut slot_history = SlotHistory::default();
        // note: slot history expects slots to be added in numeric order
        for slot in [0, 111, 222, 333, 444] {
            slot_history.add(slot);
        }

        let bank_slot = 444;
        let result = verify_slot_history(&slot_history, bank_slot);
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn test_verify_slot_history_bad_invalid_newest_slot() {
        let slot_history = SlotHistory::default();
        let bank_slot = 444;
        let result = verify_slot_history(&slot_history, bank_slot);
        assert_eq!(result, Err(VerifySlotHistoryError::InvalidNewestSlot));
    }

    #[test]
    fn test_verify_slot_history_bad_invalid_num_entries() {
        let mut slot_history = SlotHistory::default();
        slot_history.bits.truncate(slot_history.bits.len() - 1);

        let bank_slot = 0;
        let result = verify_slot_history(&slot_history, bank_slot);
        assert_eq!(result, Err(VerifySlotHistoryError::InvalidNumEntries));
    }

    #[test]
    fn test_verify_epoch_stakes_good() {
        let bank = create_simple_test_bank(100 * LAMPORTS_PER_SOL);
        assert_eq!(verify_epoch_stakes(&bank), Ok(()));
    }

    #[test]
    fn test_verify_epoch_stakes_bad() {
        let bank = create_simple_test_bank(100 * LAMPORTS_PER_SOL);
        let current_epoch = bank.epoch();
        let leader_schedule_epoch = bank.get_leader_schedule_epoch(bank.slot());
        let required_epochs = current_epoch..=leader_schedule_epoch;

        // insert an invalid epoch into the epoch stakes
        {
            let mut epoch_stakes_map = bank.epoch_stakes_map().clone();
            let invalid_epoch = *required_epochs.end() + 1;
            epoch_stakes_map.insert(
                invalid_epoch,
                bank.epoch_stakes(bank.epoch()).cloned().unwrap(),
            );

            assert_eq!(
                _verify_epoch_stakes(&epoch_stakes_map, required_epochs.clone()),
                Err(VerifyEpochStakesError::EpochGreaterThanMax(
                    invalid_epoch,
                    *required_epochs.end(),
                )),
            );
        }

        // remove required stakes
        {
            for removed_epoch in required_epochs.clone() {
                let mut epoch_stakes_map = bank.epoch_stakes_map().clone();
                let removed_stakes = epoch_stakes_map.remove(&removed_epoch);
                assert!(removed_stakes.is_some());

                assert_eq!(
                    _verify_epoch_stakes(&epoch_stakes_map, required_epochs.clone()),
                    Err(VerifyEpochStakesError::StakesNotFound(
                        removed_epoch,
                        required_epochs.clone(),
                    )),
                );
            }
        }
    }

    #[test_case(SnapshotConfig::new_load_only())]
    #[test_case(SnapshotConfig::default())]
    fn test_get_highest_loadable_bank_snapshot(snapshot_config: SnapshotConfig) {
        let bank_snapshots_dir = TempDir::new().unwrap();
        let snapshot_archives_dir = TempDir::new().unwrap();

        let snapshot_config = SnapshotConfig {
            bank_snapshots_dir: bank_snapshots_dir.as_ref().to_path_buf(),
            full_snapshot_archives_dir: snapshot_archives_dir.as_ref().to_path_buf(),
            incremental_snapshot_archives_dir: snapshot_archives_dir.as_ref().to_path_buf(),
            ..snapshot_config
        };

        let num_snapshots_to_create = snapshot_config
            .maximum_full_snapshot_archives_to_retain
            .get();

        // Take some snapshots. Do not finalize so that get highest loadable
        // can be tested when the snapshot has not been marked loadable.
        let _bank = create_snapshot_dirs_for_tests(
            &GenesisConfig::default(),
            &snapshot_config.bank_snapshots_dir,
            num_snapshots_to_create,
            false,
        );

        let highest_bank_snapshot = get_highest_bank_snapshot(&bank_snapshots_dir).unwrap();

        // 1. call get_highest_loadable() but bad snapshot dir, so returns None
        assert!(get_highest_loadable_bank_snapshot(&SnapshotConfig::default()).is_none());

        // 2. the bank snapshot has not been marked as loadable, so get_highest_loadable() should return NONE
        assert!(get_highest_loadable_bank_snapshot(&snapshot_config).is_none());

        // 3. Mark the bank snapshot as loadable, get_highest_loadable() should return highest_bank_snapshot_slot
        snapshot_utils::mark_bank_snapshot_as_loadable(&highest_bank_snapshot.snapshot_dir)
            .unwrap();
        let bank_snapshot = get_highest_loadable_bank_snapshot(&snapshot_config).unwrap();
        assert_eq!(bank_snapshot.slot, highest_bank_snapshot.slot);

        // 4. delete highest bank snapshot, get_highest_loadable() should return NONE
        fs::remove_dir_all(&highest_bank_snapshot.snapshot_dir).unwrap();
        assert!(get_highest_loadable_bank_snapshot(&snapshot_config).is_none());

        // 5. Mark the bank snapshot as loadable, get_highest_loadable() should return Some() again, with slot-1
        snapshot_utils::mark_bank_snapshot_as_loadable(get_bank_snapshot_dir(
            &snapshot_config.bank_snapshots_dir,
            highest_bank_snapshot.slot - 1,
        ))
        .unwrap();
        let bank_snapshot = get_highest_loadable_bank_snapshot(&snapshot_config).unwrap();
        assert_eq!(bank_snapshot.slot, highest_bank_snapshot.slot - 1);
    }
}
