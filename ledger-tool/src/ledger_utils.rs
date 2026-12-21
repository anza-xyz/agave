use {
    crate::LEDGER_TOOL_DIRECTORY,
    agave_snapshots::{
        paths::{self as snapshot_paths, BANK_SNAPSHOTS_DIR},
        snapshot_config::{SnapshotConfig, SnapshotUsage},
        snapshot_hash::StartingSnapshotHashes,
    },
    clap::{ArgMatches, value_t, value_t_or_exit, values_t_or_exit},
    crossbeam_channel::unbounded,
    log::*,
    solana_accounts_db::{
        accounts_db::TOTAL_IO_URING_BUFFERS_SIZE_LIMIT,
        utils::{create_all_accounts_run_dirs, validate_account_paths_for_direct_io},
    },
    solana_clock::Slot,
    solana_core::{
        resource_limits,
        validator::{BlockProductionMethod, BlockVerificationMethod},
    },
    solana_genesis_config::GenesisConfig,
    solana_genesis_utils::open_genesis_config,
    solana_geyser_plugin_manager::geyser_plugin_service::{
        GeyserPluginService, GeyserPluginServiceError,
    },
    solana_ledger::{
        bank_forks_utils::{self, BankForksUtilsError},
        blockstore::{Blockstore, BlockstoreError},
        blockstore_options::{AccessType, BlockstoreOptions, BlockstoreRecoveryMode},
        blockstore_processor::{self, BlockstoreProcessorError, ProcessOptions},
        leader_schedule_cache::LeaderScheduleCache,
        use_snapshot_archives_at_startup::UseSnapshotArchivesAtStartup,
    },
    solana_rpc::transaction_status_service::{
        TransactionStatusService, TransactionStatusServiceConfig,
    },
    solana_runtime::{
        accounts_background_service::{
            AbsRequestHandlers, AccountsBackgroundService, PendingSnapshotPackages,
            PrunedBanksRequestHandler, SnapshotRequestHandler,
        },
        bank_forks::BankForks,
        snapshot_controller::SnapshotController,
        snapshot_utils,
        transaction_execution::TransactionStatusSender,
    },
    solana_shred_version::compute_shred_version,
    solana_unified_scheduler_pool::DefaultSchedulerPool,
    std::{
        path::{Path, PathBuf},
        process::exit,
        sync::{
            Arc, Mutex, RwLock,
            atomic::{AtomicBool, Ordering},
        },
    },
    thiserror::Error,
};

pub struct LoadAndProcessLedgerOutput {
    pub bank_forks: Arc<RwLock<BankForks>>,
    pub starting_snapshot_hashes: Option<StartingSnapshotHashes>,
    // Typically, we would want to join all threads before returning. However,
    // AccountsBackgroundService (ABS) performs several long running operations
    // that don't respond to the exit flag. Blocking on these operations could
    // significantly delay getting results that do not need ABS to finish. So,
    // skip joining ABS and instead let the caller decide whether to block or
    // not. It is safe to let ABS continue in the background, and ABS will stop
    // if/when it finally checks the exit flag
    pub accounts_background_service: AccountsBackgroundService,
}

const PROCESS_SLOTS_HELP_STRING: &str =
    "The starting slot is either the latest found snapshot slot, or genesis (slot 0) if the \
     --no-snapshot flag was specified or if no snapshots were found. The ending slot is the \
     snapshot creation slot for create-snapshot, the value for --halt-at-slot if specified, or \
     the highest slot in the blockstore.";

#[derive(Error, Debug)]
pub(crate) enum LoadAndProcessLedgerError {
    #[error("failed to create all account run directories: {0}")]
    CreateAllAccountsRunDirectories(#[source] std::io::Error),

    #[error("custom accounts path is not supported with read-only blockstore access")]
    CustomAccountsPathUnsupported(#[source] BlockstoreError),

    #[error(
        "failed to process blockstore from starting slot {0} to ending slot {1}; the ending slot \
         is less than the starting slot. {2}"
    )]
    EndingSlotLessThanStartingSlot(Slot, Slot, String),

    #[error(
        "failed to process blockstore from starting slot {0} to ending slot {1}; the blockstore \
         does not contain a replayable sequence of blocks between these slots. {2}"
    )]
    EndingSlotNotReachableFromStartingSlot(Slot, Slot, String),

    #[error("failed to setup geyser service: {0}")]
    GeyserServiceSetup(#[source] GeyserPluginServiceError),

    #[error("failed to load bank forks: {0}")]
    LoadBankForks(#[source] BankForksUtilsError),

    #[error("failed to process blockstore from root: {0}")]
    ProcessBlockstoreFromRoot(#[source] BlockstoreProcessorError),

    #[error("failed to validate account paths: {0}")]
    ValidateAccountPaths(#[source] std::io::Error),
}

pub fn load_and_process_ledger_or_exit(
    arg_matches: &ArgMatches,
    genesis_config: &GenesisConfig,
    blockstore: Arc<Blockstore>,
    process_options: ProcessOptions,
    transaction_status_sender: Option<TransactionStatusSender>,
) -> LoadAndProcessLedgerOutput {
    load_and_process_ledger(
        arg_matches,
        genesis_config,
        blockstore,
        process_options,
        transaction_status_sender,
    )
    .unwrap_or_else(|err| {
        eprintln!("Exiting. Failed to load and process ledger: {err}");
        exit(1);
    })
}

pub fn load_and_process_ledger(
    arg_matches: &ArgMatches,
    genesis_config: &GenesisConfig,
    blockstore: Arc<Blockstore>,
    process_options: ProcessOptions,
    transaction_status_sender: Option<TransactionStatusSender>,
) -> Result<LoadAndProcessLedgerOutput, LoadAndProcessLedgerError> {
    let mut starting_slot = 0; // default start check with genesis
    let snapshot_config = {
        let snapshots_dir = arg_matches
            .value_of("snapshots")
            .map(PathBuf::from)
            .unwrap_or_else(|| blockstore.ledger_path().to_path_buf());
        let bank_snapshots_dir = if blockstore.is_primary_access() {
            snapshots_dir.join(BANK_SNAPSHOTS_DIR)
        } else {
            blockstore
                .ledger_path()
                .join(LEDGER_TOOL_DIRECTORY)
                .join(BANK_SNAPSHOTS_DIR)
        };
        let full_snapshot_archives_dir = arg_matches
            .value_of("full_snapshot_archive_path")
            .map(PathBuf::from)
            .unwrap_or_else(|| snapshots_dir.clone());
        let incremental_snapshot_archives_dir = arg_matches
            .value_of("incremental_snapshot_archive_path")
            .map(PathBuf::from)
            .unwrap_or_else(|| snapshots_dir.clone());
        let usage = if arg_matches.is_present("no_snapshot") {
            SnapshotUsage::Disabled
        } else if arg_matches.is_present("snapshot_slot") {
            SnapshotUsage::LoadAndGenerate
        } else {
            SnapshotUsage::LoadOnly
        };
        if usage != SnapshotUsage::Disabled
            && let Some(full_snapshot_slot) =
                snapshot_paths::get_highest_full_snapshot_archive_slot(&full_snapshot_archives_dir)
        {
            let incremental_snapshot_slot =
                snapshot_paths::get_highest_incremental_snapshot_archive_slot(
                    &incremental_snapshot_archives_dir,
                    full_snapshot_slot,
                )
                .unwrap_or_default();
            starting_slot = std::cmp::max(full_snapshot_slot, incremental_snapshot_slot);
        }

        SnapshotConfig {
            usage,
            full_snapshot_archives_dir,
            incremental_snapshot_archives_dir,
            bank_snapshots_dir,
            use_direct_io: !arg_matches.is_present("no_accounts_db_snapshots_direct_io"),
            use_registered_io_uring_buffers: resource_limits::check_memlock_limit_for_disk_io(
                TOTAL_IO_URING_BUFFERS_SIZE_LIMIT,
            ),
            ..SnapshotConfig::new_load_only()
        }
    };

    match process_options.halt_at_slot {
        // Skip the following checks for sentinel values of Some(0) and None.
        // For Some(0), no slots will be be replayed after starting_slot.
        // For None, all available children of starting_slot will be replayed.
        None | Some(0) => {}
        Some(halt_slot) => {
            if halt_slot < starting_slot {
                return Err(LoadAndProcessLedgerError::EndingSlotLessThanStartingSlot(
                    starting_slot,
                    halt_slot,
                    PROCESS_SLOTS_HELP_STRING.to_string(),
                ));
            }
            // Check if we have the slot data necessary to replay from starting_slot to >= halt_slot.
            if !blockstore.slot_range_connected(starting_slot, halt_slot) {
                return Err(
                    LoadAndProcessLedgerError::EndingSlotNotReachableFromStartingSlot(
                        starting_slot,
                        halt_slot,
                        PROCESS_SLOTS_HELP_STRING.to_string(),
                    ),
                );
            }
        }
    }

    let account_paths = if let Some(account_paths) = arg_matches.value_of("account_paths") {
        // If this blockstore access is Primary, no other process (agave-validator) can hold
        // Primary access. So, allow a custom accounts path without worry of wiping the accounts
        // of agave-validator.
        if !blockstore.is_primary_access() {
            // Attempt to open the Blockstore in Primary access; if successful, no other process
            // was holding Primary so allow things to proceed with custom accounts path. Release
            // the Primary access instead of holding it to give priority to agave-validator over
            // agave-ledger-tool should agave-validator start before we've finished.
            info!(
                "Checking if another process currently holding Primary access to {:?}",
                blockstore.ledger_path()
            );
            Blockstore::open_with_options(
                blockstore.ledger_path(),
                BlockstoreOptions {
                    access_type: AccessType::PrimaryForMaintenance,
                    ..BlockstoreOptions::default()
                },
            )
            // Couldn't get Primary access, error out to be defensive.
            .map_err(LoadAndProcessLedgerError::CustomAccountsPathUnsupported)?;
        }
        account_paths.split(',').map(PathBuf::from).collect()
    } else if blockstore.is_primary_access() {
        vec![blockstore.ledger_path().join("accounts")]
    } else {
        let non_primary_accounts_path = blockstore
            .ledger_path()
            .join(LEDGER_TOOL_DIRECTORY)
            .join("accounts");
        info!(
            "Default accounts path is switched aligning with Blockstore's read-only access: \
             {non_primary_accounts_path:?}"
        );
        vec![non_primary_accounts_path]
    };

    let account_run_paths = create_all_accounts_run_dirs(&account_paths)
        .map_err(LoadAndProcessLedgerError::CreateAllAccountsRunDirectories)?;
    // From now on, use run/ paths in the same way as the previous account_paths.
    let account_paths = account_run_paths;

    validate_account_paths_for_direct_io(
        snapshot_config.use_direct_io,
        account_paths.iter().chain([
            &snapshot_config.full_snapshot_archives_dir,
            &snapshot_config.incremental_snapshot_archives_dir,
            &snapshot_config.bank_snapshots_dir,
        ]),
    )
    .map_err(LoadAndProcessLedgerError::ValidateAccountPaths)?;

    snapshot_utils::purge_incomplete_bank_snapshots(&snapshot_config.bank_snapshots_dir);

    let geyser_plugin_active = arg_matches.is_present("geyser_plugin_config");
    let (accounts_update_notifier, transaction_notifier) = if geyser_plugin_active {
        let geyser_config_files = values_t_or_exit!(arg_matches, "geyser_plugin_config", String)
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();

        let (confirmed_bank_sender, confirmed_bank_receiver) = unbounded();
        drop(confirmed_bank_sender);
        let geyser_service =
            GeyserPluginService::new(confirmed_bank_receiver, false, &geyser_config_files)
                .map_err(LoadAndProcessLedgerError::GeyserServiceSetup)?;
        (
            geyser_service.get_accounts_update_notifier(),
            geyser_service.get_transaction_notifier(),
        )
    } else {
        (None, None)
    };

    let exit = Arc::new(AtomicBool::new(false));

    let enable_rpc_transaction_history = arg_matches.is_present("enable_rpc_transaction_history");

    let (transaction_status_sender, transaction_status_service) =
        if geyser_plugin_active || enable_rpc_transaction_history {
            // Need Primary (R/W) access to insert transaction and rewards data;
            // obtain Primary access if we do not already have it
            let write_blockstore =
                if enable_rpc_transaction_history && !blockstore.is_primary_access() {
                    Arc::new(open_blockstore(
                        blockstore.ledger_path(),
                        arg_matches,
                        AccessType::PrimaryForMaintenance,
                    ))
                } else {
                    blockstore.clone()
                };

            let (transaction_status_sender, transaction_status_receiver) = unbounded();
            let transaction_status_service = TransactionStatusService::new(
                transaction_status_receiver,
                Arc::default(),
                Arc::default(),
                write_blockstore.clone(),
                TransactionStatusServiceConfig {
                    enable_rpc_transaction_history,
                    transaction_notifier,
                    enable_extended_tx_metadata_storage: arg_matches
                        .is_present("enable_extended_tx_metadata_storage"),
                    dependency_tracker: None,
                    transaction_history_notification_sender: None,
                },
                exit.clone(),
                None,
            );

            (
                Some(TransactionStatusSender {
                    sender: transaction_status_sender,
                    dependency_tracker: None,
                }),
                Some(transaction_status_service),
            )
        } else {
            (transaction_status_sender, None)
        };

    let (bank_forks, starting_snapshot_hashes) =
        bank_forks_utils::try_load_bank_forks_from_snapshot(
            genesis_config,
            &account_paths,
            &snapshot_config,
            &process_options,
            accounts_update_notifier.clone(),
            exit.clone(),
        )
        .transpose()
        .unwrap_or_else(|| {
            // Clean run from genesis — must not use any existing state from previous runs.
            bank_forks_utils::discard_previous_run_state(
                &snapshot_config.bank_snapshots_dir,
                &account_paths,
            );
            bank_forks_utils::load_bank_forks_from_genesis(
                genesis_config,
                &blockstore,
                account_paths,
                &process_options,
                transaction_status_sender.as_ref(),
                None, // Maybe support this later, though
                accounts_update_notifier,
                exit.clone(),
            )
        })
        .map_err(LoadAndProcessLedgerError::LoadBankForks)?;

    // With hard-linking gone, an AppendVec's Drop removes the only copy of the storage file by
    // default. For a fastboot load we don't want that — the files belong to the validator's
    // local state and need to outlive this process. Storages ledger-tool creates itself (archive
    // or genesis load) can be cleaned up normally. We detect fastboot via the bank snapshot dir
    // at the root slot: archive/genesis paths went through `discard_previous_run_state`, which
    // purges those dirs, so its presence here means we loaded from it.
    {
        let root_bank = bank_forks.read().unwrap().root_bank();
        let loaded_from_fastboot = snapshot_config
            .bank_snapshots_dir
            .join(root_bank.slot().to_string())
            .is_dir();
        if loaded_from_fastboot {
            for storage in root_bank.get_snapshot_storages(None) {
                storage.disable_remove_on_drop();
            }
        }
    }

    let leader_schedule_cache =
        LeaderScheduleCache::new_from_bank(&bank_forks.read().unwrap().root_bank());

    let block_verification_method = value_t_or_exit!(
        arg_matches,
        "block_verification_method",
        BlockVerificationMethod
    );
    let block_production_method = value_t!(
        arg_matches,
        "block_production_method",
        BlockProductionMethod
    )
    .unwrap_or_default();
    block_production_method.warn_if_deprecated_value();
    info!(
        "Using: block-verification-method: {block_verification_method}, block-production-method: \
         {block_production_method}",
    );
    let unified_scheduler_handler_threads =
        value_t!(arg_matches, "unified_scheduler_handler_threads", usize).ok();
    match block_verification_method {
        BlockVerificationMethod::UnifiedScheduler => {
            let no_prioritization_fee_cache = None;

            let scheduler_pool = DefaultSchedulerPool::new(
                unified_scheduler_handler_threads,
                process_options.runtime_config.log_messages_bytes_limit,
                transaction_status_sender.clone(),
                no_prioritization_fee_cache,
                None,
            );
            bank_forks
                .write()
                .unwrap()
                .install_scheduler_pool(scheduler_pool);
        }
    }

    let (snapshot_request_sender, snapshot_request_receiver) = crossbeam_channel::unbounded();

    // If snapshot_slot is present, then ledger-tool is attempting to generate a snapshot. Setting
    // new_generate_snapshots_externally ensures the accounts database retains zero lamport
    // accounts needed to correctly generate incremental snapshots
    let snapshot_config = if arg_matches.is_present("snapshot_slot") {
        SnapshotConfig::new_generate_snapshots_externally()
    } else {
        SnapshotConfig::new_load_only()
    };

    let snapshot_controller = Arc::new(SnapshotController::new(
        snapshot_request_sender,
        snapshot_config,
        bank_forks.read().unwrap().root(),
    ));
    let pending_snapshot_packages = Arc::new(Mutex::new(PendingSnapshotPackages::default()));
    let snapshot_request_handler = SnapshotRequestHandler {
        snapshot_controller: snapshot_controller.clone(),
        snapshot_request_receiver,
        pending_snapshot_packages,
    };
    let pruned_banks_receiver =
        AccountsBackgroundService::setup_bank_drop_callback(bank_forks.clone());
    let pruned_banks_request_handler = PrunedBanksRequestHandler {
        pruned_banks_receiver,
    };
    let abs_request_handler = AbsRequestHandlers {
        snapshot_request_handler,
        pruned_banks_request_handler,
    };
    let accounts_background_service =
        AccountsBackgroundService::new(bank_forks.clone(), exit.clone(), abs_request_handler);
    let shred_version = {
        let hard_forks = bank_forks.read().unwrap().root_bank().hard_forks();
        compute_shred_version(&genesis_config.hash(), Some(&hard_forks))
    };

    let result = blockstore_processor::process_blockstore_from_root(
        blockstore.as_ref(),
        &bank_forks,
        shred_version,
        &leader_schedule_cache,
        &process_options,
        transaction_status_sender.as_ref(),
        None, // entry_notification_sender
        Some(&snapshot_controller),
    )
    .map(|_| LoadAndProcessLedgerOutput {
        bank_forks,
        starting_snapshot_hashes,
        accounts_background_service,
    })
    .map_err(LoadAndProcessLedgerError::ProcessBlockstoreFromRoot);

    exit.store(true, Ordering::Relaxed);
    if let Some(service) = transaction_status_service {
        service.join().unwrap();
    }

    result
}

pub fn open_blockstore(
    ledger_path: &Path,
    matches: &ArgMatches,
    access_type: AccessType,
) -> Blockstore {
    let wal_recovery_mode = matches
        .value_of("wal_recovery_mode")
        .map(BlockstoreRecoveryMode::from);
    let force_update_to_open = matches.is_present("force_update_to_open");

    match Blockstore::open_with_options(
        ledger_path,
        BlockstoreOptions {
            access_type: access_type.clone(),
            recovery_mode: wal_recovery_mode.clone(),
            ..BlockstoreOptions::default()
        },
    ) {
        Ok(blockstore) => blockstore,
        Err(BlockstoreError::RocksDb(err)) => {
            // Missing essential file, indicative of blockstore not existing
            let missing_blockstore = err
                .to_string()
                .starts_with("IO error: No such file or directory:");
            // Missing column in blockstore that is expected by software
            let missing_column = err
                .to_string()
                .starts_with("Invalid argument: Column family not found:");
            // The blockstore settings with Primary access can resolve the
            // above issues automatically, so only emit the help messages
            // if access type is ReadOnly
            let is_read_only = access_type == AccessType::ReadOnly;

            if missing_blockstore && is_read_only {
                eprintln!(
                    "Failed to open blockstore at {ledger_path:?}, it is missing at least one \
                     critical file: {err:?}"
                );
            } else if missing_column && is_read_only {
                eprintln!(
                    "Failed to open blockstore at {ledger_path:?}, it does not have all necessary \
                     columns: {err:?}"
                );
            } else {
                eprintln!("Failed to open blockstore at {ledger_path:?}: {err:?}");
                exit(1);
            }
            if !force_update_to_open {
                eprintln!("Use --force-update-to-open flag to attempt to update the blockstore");
                exit(1);
            }
            open_blockstore_with_temporary_primary_access(
                ledger_path,
                access_type,
                wal_recovery_mode,
            )
            .unwrap_or_else(|err| {
                eprintln!(
                    "Failed to open blockstore (with --force-update-to-open) at {ledger_path:?}: \
                     {err:?}"
                );
                exit(1);
            })
        }
        Err(err) => {
            eprintln!("Failed to open blockstore at {ledger_path:?}: {err:?}");
            exit(1);
        }
    }
}

/// Open blockstore with temporary primary access to allow necessary,
/// persistent changes to be made to the blockstore (such as creation of new
/// column family(s)). Then, continue opening with `original_access_type`
fn open_blockstore_with_temporary_primary_access(
    ledger_path: &Path,
    original_access_type: AccessType,
    wal_recovery_mode: Option<BlockstoreRecoveryMode>,
) -> Result<Blockstore, BlockstoreError> {
    // Open with Primary will allow any configuration that automatically
    // updates to take effect
    info!("Attempting to temporarily open blockstore with Primary access in order to update");
    {
        let _ = Blockstore::open_with_options(
            ledger_path,
            BlockstoreOptions {
                access_type: AccessType::PrimaryForMaintenance,
                recovery_mode: wal_recovery_mode.clone(),
                ..BlockstoreOptions::default()
            },
        )?;
    }
    // Now, attempt to open the blockstore with original AccessType
    info!(
        "Blockstore forced open succeeded, retrying with original access: {original_access_type:?}"
    );
    Blockstore::open_with_options(
        ledger_path,
        BlockstoreOptions {
            access_type: original_access_type,
            recovery_mode: wal_recovery_mode,
            ..BlockstoreOptions::default()
        },
    )
}

pub fn open_genesis_config_by(ledger_path: &Path, matches: &ArgMatches<'_>) -> GenesisConfig {
    let max_genesis_archive_unpacked_size =
        value_t_or_exit!(matches, "max_genesis_archive_unpacked_size", u64);

    open_genesis_config(ledger_path, max_genesis_archive_unpacked_size).unwrap_or_else(|err| {
        eprintln!("Exiting. Failed to open genesis config: {err}");
        exit(1);
    })
}

/// Get the AccessType required, based on `process_options`
pub(crate) fn get_access_type(process_options: &ProcessOptions) -> AccessType {
    match process_options.use_snapshot_archives_at_startup {
        UseSnapshotArchivesAtStartup::Always => AccessType::ReadOnly,
        UseSnapshotArchivesAtStartup::Never => AccessType::PrimaryForMaintenance,
        UseSnapshotArchivesAtStartup::WhenNewest => AccessType::PrimaryForMaintenance,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        agave_snapshots::{paths::BANK_SNAPSHOTS_DIR, snapshot_config::SnapshotConfig},
        clap::{App, Arg},
        solana_hash::Hash,
        solana_ledger::{
            blockstore::Blockstore, blockstore_processor::ProcessOptions,
            genesis_utils::create_genesis_config,
        },
        solana_runtime::{bank::Bank, snapshot_bank_utils},
        std::fs,
        tempfile::TempDir,
    };

    /// Ensure that snapshot slot is properly loaded and set as latest_full_snapshot_slot in accounts db
    /// when snapshot_slot is provided as an argument to load_and_process_ledger.
    #[test]
    fn test_load_and_process_ledger_sets_latest_full_snapshot_slot_when_snapshot_slot_present() {
        let ledger_tmp = TempDir::new().unwrap();
        let ledger_path = ledger_tmp.path();

        let genesis_config = create_genesis_config(10_000).genesis_config;

        // Create a bank from genesis and archive a full snapshot into the ledger directory.
        let bank_snapshots_dir = ledger_path.join(BANK_SNAPSHOTS_DIR);
        fs::create_dir_all(&bank_snapshots_dir).unwrap();
        let bank = Bank::new_for_tests(&genesis_config);
        bank.fill_bank_with_ticks_for_tests();
        Bank::calculate_and_set_block_id_for_dcou(&bank);
        let snapshot_config = SnapshotConfig {
            full_snapshot_archives_dir: ledger_path.to_path_buf(),
            incremental_snapshot_archives_dir: ledger_path.to_path_buf(),
            bank_snapshots_dir: bank_snapshots_dir.clone(),
            ..SnapshotConfig::default()
        };
        snapshot_bank_utils::bank_to_full_snapshot_archive(&snapshot_config, &bank).unwrap();

        // Open the blockstore so load_and_process_ledger can pass it to process_blockstore.
        let blockstore = Arc::new(Blockstore::open(ledger_path).unwrap());

        // Setup the arguments such that a new snapshot will be generated from the loaded snapshot
        let arg_matches = App::new("test")
            .arg(
                Arg::with_name("block_verification_method")
                    .long("block-verification-method")
                    .takes_value(true)
                    .default_value("unified-scheduler"),
            )
            .arg(
                Arg::with_name("snapshot_slot")
                    .long("snapshot-slot")
                    .takes_value(true),
            )
            .get_matches_from(vec!["test", "--snapshot-slot", "0"]);

        let LoadAndProcessLedgerOutput { bank_forks, .. } = load_and_process_ledger(
            &arg_matches,
            &genesis_config,
            blockstore,
            ProcessOptions::default(),
            None,
        )
        .unwrap();

        let root_bank = bank_forks.read().unwrap().root_bank();

        // Verify that latest_full_snapshot_slot is set, which matches the assert in main.rs
        assert!(
            root_bank
                .accounts()
                .accounts_db
                .latest_full_snapshot_slot()
                .is_some()
        );
    }

    /// Process the ledger from genesis when the `--no-snapshot` flag is provided.
    #[test]
    fn test_load_and_process_ledger_starts_at_genesis_with_no_snapshot_flag() {
        const HALT_SLOT: Slot = 1;

        let ledger_tmp = TempDir::new().unwrap();
        let ledger_path = ledger_tmp.path();
        let genesis_config = create_genesis_config(10_000).genesis_config;

        fs::File::create(ledger_path.join(format!("snapshot-5-{}.tar.zst", Hash::default())))
            .unwrap();

        let blockstore = Arc::new(Blockstore::open(ledger_path).unwrap());
        let arg_matches = App::new("test")
            .arg(Arg::with_name("no_snapshot").long("no-snapshot"))
            .get_matches_from(vec!["test", "--no-snapshot"]);

        // The blockstore won't reach HALT_SLOT since it's empty,
        // but we can use the slot range from the Err value to verify the start slot.
        let result = load_and_process_ledger(
            &arg_matches,
            &genesis_config,
            blockstore,
            ProcessOptions {
                halt_at_slot: Some(HALT_SLOT),
                ..ProcessOptions::default()
            },
            None,
        );
        // The start slot should be 0, and not 5 as it would be if the snapshot were loaded.
        assert!(matches!(
            result,
            Err(LoadAndProcessLedgerError::EndingSlotNotReachableFromStartingSlot(0, HALT_SLOT, _))
        ));
    }
}
