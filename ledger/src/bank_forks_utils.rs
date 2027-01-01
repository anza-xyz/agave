use {
    crate::{
        blockstore::Blockstore,
        blockstore_processor::{self, BlockstoreProcessorError, ProcessOptions},
        entry_notifier_service::EntryNotifierSender,
        use_snapshot_archives_at_startup::{self, UseSnapshotArchivesAtStartup},
    },
    agave_snapshots::{
        error::SnapshotError,
        paths as snapshot_paths,
        snapshot_archive_info::{
            FullSnapshotArchiveInfo, IncrementalSnapshotArchiveInfo, SnapshotArchiveInfoGetter,
        },
        snapshot_config::SnapshotConfig,
        snapshot_hash::{FullSnapshotHash, IncrementalSnapshotHash, StartingSnapshotHashes},
    },
    log::*,
    solana_accounts_db::{
        accounts_update_notifier_interface::AccountsUpdateNotifier,
        utils::move_and_async_delete_path_contents,
    },
    solana_genesis_config::GenesisConfig,
    solana_runtime::{
        bank::Bank, bank_forks::BankForks, snapshot_bank_utils, snapshot_utils,
        transaction_execution::TransactionStatusSender,
    },
    std::{
        fs, io,
        path::{Path, PathBuf},
        sync::{Arc, RwLock, atomic::AtomicBool},
    },
    thiserror::Error,
};

#[derive(Error, Debug)]
pub enum BankForksUtilsError {
    #[error("accounts path(s) not present when booting from snapshot")]
    AccountPathsNotPresent,

    #[error(
        "failed to load bank: {source}, full snapshot archive: {full_snapshot_archive}, \
         incremental snapshot archive: {incremental_snapshot_archive}"
    )]
    BankFromSnapshotsArchive {
        source: Box<SnapshotError>,
        full_snapshot_archive: String,
        incremental_snapshot_archive: String,
    },

    #[error(
        "there is no local state to startup from. Ensure --{flag} is NOT set to \"{value}\" and \
         restart"
    )]
    NoBankSnapshotDirectory { flag: String, value: String },

    #[error("failed to load bank from snapshot '{path}': {source}")]
    BankFromSnapshotsDirectory {
        source: Box<SnapshotError>,
        path: PathBuf,
    },

    #[error("failed to invalidate fastboot snapshot '{path}': {source}")]
    InvalidateFastbootSnapshot { path: PathBuf, source: io::Error },

    #[error("failed to process blockstore from genesis: {0}")]
    ProcessBlockstoreFromGenesis(#[source] BlockstoreProcessorError),
}

/// How a successfully loaded local fastboot bank snapshot should be treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastbootSnapshotPolicy {
    /// Remove only the fastboot marker after loading and leave loaded storages with their default
    /// remove-on-drop ownership. Used by validators whose clean/shrink can later remove or rewrite
    /// live account storages referenced by this snapshot, so a crash before a replacement snapshot
    /// falls back instead of retrying diverged fastboot state.
    Consume,
    /// Keep the fastboot marker intact and disable remove-on-drop on loaded storages. Used by
    /// offline tools that must leave a validator's fastboot state reusable after dropping the bank.
    Preserve,
}

impl FastbootSnapshotPolicy {
    fn apply(self, bank: &Bank, snapshot_dir: &Path) -> Result<(), BankForksUtilsError> {
        let preserve_storages = || {
            for storage in bank.get_snapshot_storages(None) {
                storage.disable_remove_on_drop();
            }
        };
        match self {
            Self::Consume => {
                invalidate_fastboot_snapshot(snapshot_dir).map_err(|(path, source)| {
                    // Loaded storages delete their files on drop by default. Preserve them on
                    // error because the marker may still be present if unlink failed, or the
                    // unlink may not be durable if directory sync failed.
                    preserve_storages();
                    BankForksUtilsError::InvalidateFastbootSnapshot { path, source }
                })
            }
            Self::Preserve => {
                preserve_storages();
                Ok(())
            }
        }
    }
}

fn invalidate_fastboot_snapshot(snapshot_dir: &Path) -> Result<(), (PathBuf, io::Error)> {
    let fastboot_version_path =
        snapshot_dir.join(snapshot_paths::SNAPSHOT_FASTBOOT_VERSION_FILENAME);
    match fs::remove_file(&fastboot_version_path) {
        Ok(()) => {
            // On Unix, directory handles can be opened and synced to make the marker deletion
            // durable before admitting storage changes.
            #[cfg(unix)]
            fs::File::open(snapshot_dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|err| (snapshot_dir.to_path_buf(), err))?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err((fastboot_version_path, err)),
    }
}

pub type BankAndHashes = (Arc<RwLock<BankForks>>, Option<StartingSnapshotHashes>);

/// Tear down state left over from a previous run: purges old bank snapshots, wipes the account
/// run dirs, and wipes the legacy snapshot sibling trees.
///
/// Call from any load path that commits to NOT fastbooting (archive load, genesis boot) —
/// i.e. anywhere the existing storages must not be loaded.
pub fn discard_previous_run_state(bank_snapshots_dir: &Path, account_run_paths: &[PathBuf]) {
    snapshot_utils::purge_all_bank_snapshots(bank_snapshots_dir);
    for account_run_path in account_run_paths {
        move_and_async_delete_path_contents(account_run_path);
    }
    snapshot_utils::wipe_account_snapshot_dirs(account_run_paths);
}

/// Load the banks via genesis
pub fn load_bank_forks_from_genesis(
    genesis_config: &GenesisConfig,
    blockstore: &Blockstore,
    account_paths: Vec<PathBuf>,
    process_options: &ProcessOptions,
    transaction_status_sender: Option<&TransactionStatusSender>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> Result<BankAndHashes, BankForksUtilsError> {
    info!("Processing ledger from genesis");
    let bank_forks = blockstore_processor::process_blockstore_for_bank_0(
        genesis_config,
        blockstore,
        account_paths,
        process_options,
        transaction_status_sender,
        entry_notification_sender,
        accounts_update_notifier,
        exit,
    )
    .map_err(BankForksUtilsError::ProcessBlockstoreFromGenesis)?;

    let root_bank = bank_forks.read().unwrap().root_bank();
    root_bank.register_hard_forks(process_options.new_hard_forks.as_ref());

    Ok((bank_forks, None))
}

fn get_snapshots_to_load(
    snapshot_config: &SnapshotConfig,
) -> Option<(
    FullSnapshotArchiveInfo,
    Option<IncrementalSnapshotArchiveInfo>,
)> {
    if !snapshot_config.should_load_snapshots() {
        info!("Snapshots disabled");
        return None;
    };

    let Some(full_snapshot_archive_info) = snapshot_paths::get_highest_full_snapshot_archive_info(
        &snapshot_config.full_snapshot_archives_dir,
    ) else {
        warn!(
            "No snapshot package found in directory: {}",
            snapshot_config.full_snapshot_archives_dir.display()
        );
        return None;
    };

    let incremental_snapshot_archive_info =
        snapshot_paths::get_highest_incremental_snapshot_archive_info(
            &snapshot_config.incremental_snapshot_archives_dir,
            full_snapshot_archive_info.slot(),
        );

    Some((
        full_snapshot_archive_info,
        incremental_snapshot_archive_info,
    ))
}

/// Load the banks via snapshot if snapshots are available, otherwise return `Ok(None)`
pub fn try_load_bank_forks_from_snapshot(
    genesis_config: &GenesisConfig,
    account_paths: &[PathBuf],
    snapshot_config: &SnapshotConfig,
    process_options: &ProcessOptions,
    fastboot_snapshot_policy: FastbootSnapshotPolicy,
    accounts_update_notifier: Option<AccountsUpdateNotifier>,
    exit: Arc<AtomicBool>,
) -> Result<Option<BankAndHashes>, BankForksUtilsError> {
    let Some((full_snapshot_archive_info, incremental_snapshot_archive_info)) =
        get_snapshots_to_load(snapshot_config)
    else {
        return Ok(None);
    };

    info!(
        "Initializing bank snapshots dir: {}",
        snapshot_config.bank_snapshots_dir.display()
    );
    std::fs::create_dir_all(&snapshot_config.bank_snapshots_dir)
        .expect("create bank snapshots dir");

    // Fail hard here if snapshot fails to load, don't silently continue
    if account_paths.is_empty() {
        return Err(BankForksUtilsError::AccountPathsNotPresent);
    }

    let latest_snapshot_archive_slot = std::cmp::max(
        full_snapshot_archive_info.slot(),
        incremental_snapshot_archive_info
            .as_ref()
            .map(SnapshotArchiveInfoGetter::slot)
            .unwrap_or(0),
    );

    let fastboot_snapshot = match process_options.use_snapshot_archives_at_startup {
        UseSnapshotArchivesAtStartup::Always => None,
        UseSnapshotArchivesAtStartup::Never => {
            let Some(bank_snapshot) =
                snapshot_utils::get_highest_loadable_bank_snapshot(snapshot_config)
            else {
                return Err(BankForksUtilsError::NoBankSnapshotDirectory {
                    flag: use_snapshot_archives_at_startup::cli::LONG_ARG.to_string(),
                    value: UseSnapshotArchivesAtStartup::Never.to_string(),
                });
            };
            // If a newer snapshot archive was downloaded, it is possible that its slot is
            // higher than the local state we will load.  Did the user intend for this?
            if bank_snapshot.slot < latest_snapshot_archive_slot {
                warn!(
                    "Starting up from local state at slot {}, which is *older* than the latest \
                     snapshot archive at slot {}. If this is not desired, change the --{} CLI \
                     option to *not* \"{}\" and restart.",
                    bank_snapshot.slot,
                    latest_snapshot_archive_slot,
                    use_snapshot_archives_at_startup::cli::LONG_ARG,
                    UseSnapshotArchivesAtStartup::Never,
                );
            }
            Some(bank_snapshot)
        }
        UseSnapshotArchivesAtStartup::WhenNewest => {
            snapshot_utils::get_highest_loadable_bank_snapshot(snapshot_config)
                .filter(|bank_snapshot| bank_snapshot.slot >= latest_snapshot_archive_slot)
        }
    };

    let bank = if let Some(fastboot_snapshot) = fastboot_snapshot {
        let bank = snapshot_bank_utils::bank_from_snapshot_dir(
            account_paths,
            &fastboot_snapshot,
            genesis_config,
            &process_options.runtime_config,
            process_options.debug_keys.clone(),
            None, // leader_for_tests
            process_options.limit_load_slot_count_from_snapshot,
            process_options.verify_index,
            process_options.accounts_db_config.clone(),
            accounts_update_notifier,
            exit,
        )
        .map_err(|err| BankForksUtilsError::BankFromSnapshotsDirectory {
            source: Box::new(err),
            path: fastboot_snapshot.snapshot_path(),
        })?;
        fastboot_snapshot_policy.apply(&bank, &fastboot_snapshot.snapshot_dir)?;
        bank
    } else {
        // Committed to loading from a snapshot archive — the existing storages a previous run
        // left around (kept for fastboot) are now orphans, and the archive will be extracted
        // into the (cleared) run dirs.
        discard_previous_run_state(&snapshot_config.bank_snapshots_dir, account_paths);

        snapshot_bank_utils::bank_from_snapshot_archives(
            account_paths,
            &full_snapshot_archive_info,
            incremental_snapshot_archive_info.as_ref(),
            snapshot_config,
            genesis_config,
            &process_options.runtime_config,
            process_options.debug_keys.clone(),
            None, // leader_for_tests
            process_options.limit_load_slot_count_from_snapshot,
            process_options.verify_index,
            process_options.accounts_db_config.clone(),
            accounts_update_notifier,
            exit,
        )
        .map_err(|err| BankForksUtilsError::BankFromSnapshotsArchive {
            source: Box::new(err),
            full_snapshot_archive: full_snapshot_archive_info.path().display().to_string(),
            incremental_snapshot_archive: incremental_snapshot_archive_info
                .as_ref()
                .map(|archive| archive.path().display().to_string())
                .unwrap_or("none".to_string()),
        })?
    };

    // We must inform accounts-db of the latest full snapshot slot, which is used by the background
    // processes to handle zero lamport accounts.  Since we've now successfully loaded the bank
    // from snapshots, this is a good time to do that update.
    // Note, this must only be set if we should generate snapshots, so that we correctly
    // handle (i.e. purge) zero lamport accounts.
    if snapshot_config.should_generate_snapshots() {
        bank.rc
            .accounts
            .accounts_db
            .set_latest_full_snapshot_slot(full_snapshot_archive_info.slot());
        // Set the last swept slot so the first full snapshot only triggers
        // cleaning of zero lamport single ref accounts between the previous
        // full snapshot and the new full snapshot
        bank.rc
            .accounts
            .accounts_db
            .set_last_swept_full_snapshot_slot(full_snapshot_archive_info.slot());
    } else {
        assert!(
            bank.rc
                .accounts
                .accounts_db
                .latest_full_snapshot_slot()
                .is_none()
        );
    }

    let full_snapshot_hash = FullSnapshotHash((
        full_snapshot_archive_info.slot(),
        *full_snapshot_archive_info.hash(),
    ));
    let incremental_snapshot_hash =
        incremental_snapshot_archive_info.map(|incremental_snapshot_archive_info| {
            IncrementalSnapshotHash((
                incremental_snapshot_archive_info.slot(),
                *incremental_snapshot_archive_info.hash(),
            ))
        });
    let starting_snapshot_hashes = StartingSnapshotHashes {
        full: full_snapshot_hash,
        incremental: incremental_snapshot_hash,
    };
    bank.register_hard_forks(process_options.new_hard_forks.as_ref());

    Ok(Some((
        BankForks::new_rw_arc(bank),
        Some(starting_snapshot_hashes),
    )))
}

#[cfg(test)]
mod tests {
    use {
        super::*, crate::genesis_utils::create_genesis_config, agave_fs::io_setup::IoSetupState,
        agave_snapshots::SnapshotKind,
        solana_accounts_db::accounts_db::ACCOUNTS_DB_CONFIG_FOR_TESTING, solana_clock::Slot,
        solana_runtime::snapshot_package::SnapshotPackage, tempfile::TempDir,
    };

    #[test]
    fn test_try_load_bank_forks_fastboot_policy_lifecycle() {
        use {
            FastbootSnapshotPolicy::{Consume, Preserve},
            UseSnapshotArchivesAtStartup::{Never, WhenNewest},
        };

        let genesis_config = create_genesis_config(10_000).genesis_config;
        let (_accounts_dir_guard, accounts_dir) =
            snapshot_utils::create_tmp_accounts_dir_for_tests();
        let archives_dir = TempDir::new().unwrap();
        let bank_snapshots_dir = TempDir::new().unwrap();
        let snapshot_config = SnapshotConfig {
            full_snapshot_archives_dir: archives_dir.path().to_path_buf(),
            incremental_snapshot_archives_dir: archives_dir.path().to_path_buf(),
            bank_snapshots_dir: bank_snapshots_dir.path().to_path_buf(),
            use_direct_io: false,
            use_registered_io_uring_buffers: false,
            ..SnapshotConfig::new_load_only()
        };

        let fastboot_snapshot = {
            let bank0 = Bank::new_with_paths_for_tests(
                &genesis_config,
                None,
                vec![accounts_dir.clone()],
                None,
            );
            let leader = *bank0.leader();
            bank0.fill_bank_with_ticks_for_tests();
            Bank::calculate_and_set_block_id_for_dcou(&bank0);
            snapshot_bank_utils::bank_to_full_snapshot_archive(&snapshot_config, &bank0).unwrap();

            let bank1 = Bank::new_from_parent(Arc::new(bank0), leader, 1);
            bank1.fill_bank_with_ticks_for_tests();
            Bank::calculate_and_set_block_id_for_dcou(&bank1);
            bank1.squash();
            bank1.force_flush_accounts_cache();

            let snapshot_package = SnapshotPackage::new(
                SnapshotKind::Fastboot,
                &bank1,
                bank1.get_snapshot_storages(None),
                bank1.status_cache.read().unwrap().root_slot_deltas(),
            );
            snapshot_utils::serialize_snapshot(
                &snapshot_config.bank_snapshots_dir,
                snapshot_config.snapshot_version,
                snapshot_package.bank_snapshot_package,
                snapshot_package.snapshot_storages.as_slice(),
                true, // should_finalize
                &snapshot_package.startup_hints,
                &IoSetupState::default(),
            )
            .unwrap()
        };

        let fastboot_version_path = fastboot_snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_FASTBOOT_VERSION_FILENAME);
        let account_paths = [accounts_dir];
        let load_root =
            |policy, use_snapshot_archives_at_startup| -> Result<Slot, BankForksUtilsError> {
                let process_options = ProcessOptions {
                    accounts_db_config: ACCOUNTS_DB_CONFIG_FOR_TESTING,
                    use_snapshot_archives_at_startup,
                    ..ProcessOptions::default()
                };
                let loaded = try_load_bank_forks_from_snapshot(
                    &genesis_config,
                    &account_paths,
                    &snapshot_config,
                    &process_options,
                    policy,
                    None,
                    Arc::default(),
                )?;
                let bank_forks = loaded.expect("expected a snapshot").0;
                if policy == Consume {
                    assert!(!fastboot_version_path.try_exists().unwrap());
                }
                Ok(bank_forks.read().unwrap().root())
            };

        // Early fastboot read failure must not consume the marker.
        let storages_list_path = fastboot_snapshot
            .snapshot_dir
            .join(snapshot_paths::SNAPSHOT_STORAGES_LIST_FILENAME);
        let hidden_storages_list_path = fastboot_snapshot.snapshot_dir.join("storages_list.hidden");
        fs::rename(&storages_list_path, &hidden_storages_list_path).unwrap();
        assert!(matches!(
            load_root(Consume, WhenNewest),
            Err(BankForksUtilsError::BankFromSnapshotsDirectory { .. })
        ));
        assert!(fastboot_version_path.is_file());
        fs::rename(&hidden_storages_list_path, &storages_list_path).unwrap();

        // Preserve keeps the marker and storages reusable after drop. Consume then loads slot 1,
        // leaves the snapshot directory intact, and removes fastboot eligibility.
        assert_eq!(load_root(Preserve, Never).unwrap(), 1);
        assert!(fastboot_version_path.is_file());

        assert_eq!(load_root(Consume, WhenNewest).unwrap(), 1);
        assert!(fastboot_snapshot.snapshot_path().is_file());
        assert!(snapshot_utils::get_highest_loadable_bank_snapshot(&snapshot_config).is_none());

        // Without a replacement snapshot, Never rejects and WhenNewest falls back to archive 0.
        assert!(matches!(
            load_root(Consume, Never),
            Err(BankForksUtilsError::NoBankSnapshotDirectory { .. })
        ));
        assert_eq!(load_root(Consume, WhenNewest).unwrap(), 0);
    }

    #[test]
    fn test_fastboot_policy_invalidation_edge_cases() {
        let snapshot_dir = TempDir::new().unwrap();
        // Missing marker is treated as already invalidated (idempotent).
        invalidate_fastboot_snapshot(snapshot_dir.path()).unwrap();

        let genesis_config = create_genesis_config(10_000).genesis_config;
        let (_accounts_dir_guard, accounts_dir) =
            snapshot_utils::create_tmp_accounts_dir_for_tests();
        let bank = Bank::new_with_paths_for_tests(&genesis_config, None, vec![accounts_dir], None);
        bank.squash();
        bank.force_flush_accounts_cache();

        let storage_path = bank
            .get_snapshot_storages(None)
            .into_iter()
            .next()
            .expect("flushed bank should have a storage")
            .path()
            .to_path_buf();
        assert!(storage_path.exists());

        // Creating a directory at the marker path causes a deterministic unlink failure, even as
        // root.
        let fastboot_version_path = snapshot_dir
            .path()
            .join(snapshot_paths::SNAPSHOT_FASTBOOT_VERSION_FILENAME);
        fs::create_dir(&fastboot_version_path).unwrap();

        let err = FastbootSnapshotPolicy::Consume
            .apply(&bank, snapshot_dir.path())
            .unwrap_err();
        assert!(matches!(
            err,
            BankForksUtilsError::InvalidateFastbootSnapshot { path, source }
                if path == fastboot_version_path && source.kind() != io::ErrorKind::NotFound
        ));

        drop(bank);
        assert!(storage_path.exists());
    }
}
