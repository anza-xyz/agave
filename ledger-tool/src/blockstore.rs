//! The `blockstore` subcommand

use {
    crate::{
        error::{LedgerToolError, Result},
        ledger_path::canonicalize_ledger_path,
        output::{CliDuplicateSlotProof, SlotBounds, SlotInfo, output_ledger, output_slot},
    },
    chrono::{DateTime, Utc},
    clap::{
        App, AppSettings, Arg, ArgMatches, SubCommand, value_t, value_t_or_exit, values_t_or_exit,
    },
    log::*,
    regex::Regex,
    serde_json::json,
    solana_clap_utils::input_validators::is_slot,
    solana_cli_output::OutputFormat,
    solana_clock::{Slot, UnixTimestamp},
    solana_hash::Hash,
    solana_ledger::{
        ancestor_iterator::AncestorIterator,
        blockstore::{
            Blockstore, BlockstoreError, PurgeType,
            column::{Column, ColumnName},
        },
        blockstore_options::AccessType,
        shred::Shred,
    },
    solana_svm_transaction::svm_message::SVMStaticMessage,
    solana_transaction::versioned::sanitized::SanitizedVersionedTransaction,
    std::{
        collections::{BTreeMap, BTreeSet},
        fs::File,
        io::{BufRead, BufReader},
        path::{Path, PathBuf},
        sync::atomic::AtomicBool,
        time::{Duration, UNIX_EPOCH},
    },
};

fn analyze_column(blockstore: &Blockstore, column_name: &str) -> Result<()> {
    let mut key_len: u64 = 0;
    let mut key_tot: u64 = 0;
    let mut val_hist = histogram::Histogram::new();
    let mut val_tot: u64 = 0;
    let mut row_hist = histogram::Histogram::new();
    let column_iterator = blockstore.iterator_cf(column_name)?;
    for (key, val) in column_iterator {
        // Key length is fixed, only need to calculate it once
        if key_len == 0 {
            key_len = key.len() as u64;
        }
        let val_len = val.len() as u64;

        key_tot += key_len;
        val_hist.increment(val_len).unwrap();
        val_tot += val_len;

        row_hist.increment(key_len + val_len).unwrap();
    }

    let json_result = if val_hist.entries() > 0 {
        json!({
            "column":column_name,
            "entries":val_hist.entries(),
            "key_stats":{
                "max":key_len,
                "total_bytes":key_tot,
            },
            "val_stats":{
                "p50":val_hist.percentile(50.0).unwrap(),
                "p90":val_hist.percentile(90.0).unwrap(),
                "p99":val_hist.percentile(99.0).unwrap(),
                "p999":val_hist.percentile(99.9).unwrap(),
                "min":val_hist.minimum().unwrap(),
                "max":val_hist.maximum().unwrap(),
                "stddev":val_hist.stddev().unwrap(),
                "total_bytes":val_tot,
            },
            "row_stats":{
                "p50":row_hist.percentile(50.0).unwrap(),
                "p90":row_hist.percentile(90.0).unwrap(),
                "p99":row_hist.percentile(99.0).unwrap(),
                "p999":row_hist.percentile(99.9).unwrap(),
                "min":row_hist.minimum().unwrap(),
                "max":row_hist.maximum().unwrap(),
                "stddev":row_hist.stddev().unwrap(),
                "total_bytes":key_tot + val_tot,
            },
        })
    } else {
        json!({
        "column":column_name,
        "entries":val_hist.entries(),
        "key_stats":{
            "max":key_len,
            "total_bytes":0,
        },
        "val_stats":{
            "total_bytes":0,
        },
        "row_stats":{
            "total_bytes":0,
        },
        })
    };

    println!("{}", serde_json::to_string_pretty(&json_result)?);
    Ok(())
}

fn analyze_storage(blockstore: &Blockstore) -> Result<()> {
    Blockstore::column_names()
        .into_iter()
        .try_for_each(|column_name| analyze_column(blockstore, column_name))
}

fn raw_key_to_slot(key: &[u8], column_name: &str) -> Option<Slot> {
    use solana_ledger::blockstore::column::columns as cf;
    match column_name {
        cf::SlotMeta::NAME => Some(cf::SlotMeta::slot(cf::SlotMeta::index(key))),
        cf::Orphans::NAME => Some(cf::Orphans::slot(cf::Orphans::index(key))),
        cf::DeadSlots::NAME => Some(cf::DeadSlots::slot(cf::DeadSlots::index(key))),
        cf::DuplicateSlots::NAME => Some(cf::DuplicateSlots::slot(cf::DuplicateSlots::index(key))),
        cf::ErasureMeta::NAME => Some(cf::ErasureMeta::slot(cf::ErasureMeta::index(key))),
        cf::BankHash::NAME => Some(cf::BankHash::slot(cf::BankHash::index(key))),
        cf::Root::NAME => Some(cf::Root::slot(cf::Root::index(key))),
        cf::Index::NAME => Some(cf::Index::slot(cf::Index::index(key))),
        cf::ShredData::NAME => Some(cf::ShredData::slot(cf::ShredData::index(key))),
        cf::ShredCode::NAME => Some(cf::ShredCode::slot(cf::ShredCode::index(key))),
        cf::TransactionStatus::NAME => Some(cf::TransactionStatus::slot(
            cf::TransactionStatus::index(key),
        )),
        cf::AddressSignatures::NAME => Some(cf::AddressSignatures::slot(
            cf::AddressSignatures::index(key),
        )),
        cf::TransactionMemos::NAME => None, // does not implement slot()
        cf::Rewards::NAME => Some(cf::Rewards::slot(cf::Rewards::index(key))),
        cf::Blocktime::NAME => Some(cf::Blocktime::slot(cf::Blocktime::index(key))),
        cf::PerfSamples::NAME => Some(cf::PerfSamples::slot(cf::PerfSamples::index(key))),
        cf::BlockHeight::NAME => Some(cf::BlockHeight::slot(cf::BlockHeight::index(key))),
        cf::OptimisticSlots::NAME => {
            Some(cf::OptimisticSlots::slot(cf::OptimisticSlots::index(key)))
        }
        cf::MerkleRootMeta::NAME => Some(cf::MerkleRootMeta::slot(cf::MerkleRootMeta::index(key))),
        cf::AlternateSlotMeta::NAME => Some(cf::AlternateSlotMeta::slot(
            cf::AlternateSlotMeta::index(key),
        )),
        cf::AlternateIndex::NAME => Some(cf::AlternateIndex::slot(cf::AlternateIndex::index(key))),
        cf::AlternateShredData::NAME => Some(cf::AlternateShredData::slot(
            cf::AlternateShredData::index(key),
        )),
        cf::AlternateMerkleRootMeta::NAME => Some(cf::AlternateMerkleRootMeta::slot(
            cf::AlternateMerkleRootMeta::index(key),
        )),
        cf::DoubleMerkleMeta::NAME => {
            Some(cf::DoubleMerkleMeta::slot(cf::DoubleMerkleMeta::index(key)))
        }
        &_ => None,
    }
}

/// Returns true if the supplied slot contains any nonvote transactions
fn slot_contains_nonvote_tx(blockstore: &Blockstore, slot: Slot) -> bool {
    let Some(slot_meta) = blockstore.meta(slot).expect("Failed to get slot meta") else {
        return false;
    };

    let (entries, _, _) = blockstore
        .get_slot_entries_with_shred_info(slot, u64::from(slot_meta.replay_fec_set_index), false)
        .expect("Failed to get slot entries");

    entries
        .into_iter()
        .flat_map(|entry| entry.transactions.into_iter())
        .enumerate()
        .any(
            |(transaction_index, tx)| match SanitizedVersionedTransaction::try_new(tx) {
                Ok(transaction) => transaction
                    .program_instructions_iter()
                    .any(|(program_id, _)| *program_id != solana_vote_program::id()),
                Err(err) => {
                    error!(
                        "Failed to sanitize transaction {transaction_index} in slot {slot}: \
                         {err:?}"
                    );
                    true
                }
            },
        )
}

type OptimisticSlotInfo = (Slot, Option<(Hash, UnixTimestamp)>, bool);

/// Return the latest `num_slots` optimistically confirmed slots, including
/// ancestors of optimistically confirmed slots that may not have been marked
/// as optimistically confirmed themselves.
fn get_latest_optimistic_slots(
    blockstore: &Blockstore,
    num_slots: usize,
    exclude_vote_only_slots: bool,
) -> Vec<OptimisticSlotInfo> {
    // Consider a chain X -> Y -> Z where X and Z have been optimistically
    // confirmed. Given that Y is an ancestor of Z, Y can implicitly be
    // considered as optimistically confirmed. However, there isn't an explicit
    // guarantee that Y will be marked as optimistically confirmed in the
    // blockstore.
    //
    // Because retrieving optimistically confirmed slots is an important part
    // of cluster restarts, exercise caution in this function and manually walk
    // the ancestors of the latest optimistically confirmed slot instead of
    // solely relying on the contents of the optimistically confirmed column.
    let Some(latest_slot) = blockstore
        .get_latest_optimistic_slots(1)
        .expect("get_latest_optimistic_slots() failed")
        .pop()
    else {
        eprintln!("Blockstore does not contain any optimistically confirmed slots");
        return vec![];
    };
    let latest_slot = latest_slot.0;

    let slot_iter = AncestorIterator::new_inclusive(latest_slot, blockstore).map(|slot| {
        let contains_nonvote_tx = slot_contains_nonvote_tx(blockstore, slot);
        let hash_and_timestamp_opt = blockstore
            .get_optimistic_slot(slot)
            .expect("get_optimistic_slot() failed");
        if hash_and_timestamp_opt.is_none() {
            warn!(
                "Slot {slot} is an ancestor of latest optimistically confirmed slot \
                 {latest_slot}, but was not marked as optimistically confirmed in blockstore."
            );
        }
        (slot, hash_and_timestamp_opt, contains_nonvote_tx)
    });

    if exclude_vote_only_slots {
        slot_iter
            .filter(|(_, _, contains_nonvote)| *contains_nonvote)
            .take(num_slots)
            .collect()
    } else {
        slot_iter.take(num_slots).collect()
    }
}

fn print_blockstore_file_metadata(blockstore: &Blockstore, file_name: &Option<&str>) -> Result<()> {
    let live_files = blockstore.live_files_metadata()?;

    // All files under live_files_metadata are prefixed with "/".
    let sst_file_name = file_name.as_ref().map(|name| format!("/{name}"));
    for file in live_files {
        if sst_file_name.is_none() || file.name.eq(sst_file_name.as_ref().unwrap()) {
            println!(
                "[{}] cf_name: {}, level: {}, start_slot: {:?}, end_slot: {:?}, size: {}, \
                 num_entries: {}",
                file.name,
                file.column_family_name,
                file.level,
                raw_key_to_slot(&file.start_key.unwrap(), &file.column_family_name),
                raw_key_to_slot(&file.end_key.unwrap(), &file.column_family_name),
                file.size,
                file.num_entries,
            );
            if sst_file_name.is_some() {
                return Ok(());
            }
        }
    }
    if sst_file_name.is_some() {
        return Err(LedgerToolError::BadArgument(format!(
            "failed to find or load the metadata of the specified file {file_name:?}"
        )));
    }
    Ok(())
}

pub trait BlockstoreSubCommand {
    fn blockstore_subcommand(self) -> Self;
}

impl BlockstoreSubCommand for App<'_, '_> {
    fn blockstore_subcommand(self) -> Self {
        self.subcommand(
            SubCommand::with_name("blockstore")
                .about("Commands to interact with a local Blockstore")
                .setting(AppSettings::InferSubcommands)
                .setting(AppSettings::SubcommandRequiredElseHelp)
                .subcommands(blockstore_subcommands(false)),
        )
    }
}

pub fn blockstore_subcommands<'a, 'b>(hidden: bool) -> Vec<App<'a, 'b>> {
    let hidden = if hidden {
        vec![AppSettings::Hidden]
    } else {
        vec![]
    };

    let starting_slot_arg = Arg::with_name("starting_slot")
        .long("starting-slot")
        .value_name("SLOT")
        .takes_value(true)
        .default_value("0")
        .help("Start at this slot");
    let ending_slot_arg = Arg::with_name("ending_slot")
        .long("ending-slot")
        .value_name("SLOT")
        .takes_value(true)
        .help("The last slot to iterate to");
    let allow_dead_slots_arg = Arg::with_name("allow_dead_slots")
        .long("allow-dead-slots")
        .takes_value(false)
        .help("Output dead slots as well");

    vec![
        SubCommand::with_name("analyze-storage")
            .about(
                "Output statistics in JSON format about all column families in the ledger rocksdb",
            )
            .settings(&hidden),
        SubCommand::with_name("bounds")
            .about(
                "Print lowest and highest non-empty slots. Note that there may be empty slots \
                 within the bounds",
            )
            .settings(&hidden)
            .arg(
                Arg::with_name("all")
                    .long("all")
                    .takes_value(false)
                    .required(false)
                    .help("Additionally print all the non-empty slots within the bounds"),
            ),
        SubCommand::with_name("copy")
            .about("Copy the ledger")
            .settings(&hidden)
            .arg(&starting_slot_arg)
            .arg(&ending_slot_arg)
            .arg(
                Arg::with_name("target_ledger")
                    .long("target-ledger")
                    .value_name("DIR")
                    .takes_value(true)
                    .help("Target ledger directory to write inner \"rocksdb\" within."),
            ),
        SubCommand::with_name("dead-slots")
            .about("Print all the dead slots in the ledger")
            .settings(&hidden)
            .arg(&starting_slot_arg),
        SubCommand::with_name("duplicate-slots")
            .about("Print all the duplicate slots in the ledger")
            .settings(&hidden)
            .arg(&starting_slot_arg),
        SubCommand::with_name("latest-optimistic-slots")
            .about(
                "Output up to the most recent <num-slots> optimistic slots with their hashes and \
                 timestamps.",
            )
            // This command is important in cluster restart scenarios, so do not hide it ever
            // such that the subcommand will be visible as the top level of agave-ledger-tool
            .arg(
                Arg::with_name("num_slots")
                    .long("num-slots")
                    .value_name("NUM")
                    .takes_value(true)
                    .default_value("1")
                    .required(false)
                    .help("Number of slots in the output"),
            )
            .arg(
                Arg::with_name("exclude_vote_only_slots")
                    .long("exclude-vote-only-slots")
                    .required(false)
                    .help("Exclude slots that contain only votes from output"),
            ),
        SubCommand::with_name("list-roots")
            .about(
                "Output up to last <num-roots> root hashes and their heights starting at the \
                 given block height",
            )
            .settings(&hidden)
            .arg(
                Arg::with_name("max_height")
                    .long("max-height")
                    .value_name("NUM")
                    .takes_value(true)
                    .help("Maximum block height"),
            )
            .arg(
                Arg::with_name("start_root")
                    .long("start-root")
                    .value_name("NUM")
                    .takes_value(true)
                    .help("First root to start searching from"),
            )
            .arg(
                Arg::with_name("num_roots")
                    .long("num-roots")
                    .value_name("NUM")
                    .takes_value(true)
                    .default_value("1")
                    .required(false)
                    .help("Number of roots in the output"),
            ),
        SubCommand::with_name("parse_full_frozen")
            .about(
                "Parses log for information about critical events about ancestors of the given \
                 `ending_slot`",
            )
            .settings(&hidden)
            .arg(&starting_slot_arg)
            .arg(&ending_slot_arg)
            .arg(
                Arg::with_name("log_path")
                    .long("log-path")
                    .value_name("PATH")
                    .takes_value(true)
                    .help("path to log file to parse"),
            ),
        SubCommand::with_name("print")
            .about("Print the ledger")
            .settings(&hidden)
            .arg(&starting_slot_arg)
            .arg(&ending_slot_arg)
            .arg(&allow_dead_slots_arg)
            .arg(
                Arg::with_name("num_slots")
                    .long("num-slots")
                    .value_name("SLOT")
                    .validator(is_slot)
                    .takes_value(true)
                    .help("Number of slots to print"),
            )
            .arg(
                Arg::with_name("only_rooted")
                    .long("only-rooted")
                    .takes_value(false)
                    .help("Only print root slots"),
            ),
        SubCommand::with_name("print-file-metadata")
            .about(
                "Print the metadata of the specified ledger-store file. If no file name is \
                 specified, it will print the metadata of all ledger files.",
            )
            .settings(&hidden)
            .arg(
                Arg::with_name("file_name")
                    .long("file-name")
                    .takes_value(true)
                    .value_name("SST_FILE_NAME")
                    .help(
                        "The ledger file name (e.g. 011080.sst.) If no file name is specified, it \
                         will print the metadata of all ledger files.",
                    ),
            ),
        SubCommand::with_name("purge")
            .about("Delete a range of slots from the ledger")
            .settings(&hidden)
            .arg(
                Arg::with_name("start_slot")
                    .index(1)
                    .value_name("SLOT")
                    .takes_value(true)
                    .required(true)
                    .help("Start slot to purge from (inclusive)"),
            )
            .arg(Arg::with_name("end_slot").index(2).value_name("SLOT").help(
                "Ending slot to stop purging (inclusive). [default: the highest slot in the \
                 ledger]",
            ))
            .arg(
                Arg::with_name("dead_slots_only")
                    .long("dead-slots-only")
                    .required(false)
                    .takes_value(false)
                    .help("Limit purging to dead slots only"),
            ),
        SubCommand::with_name("remove-dead-slot")
            .about("Remove the dead flag for a slot")
            .settings(&hidden)
            .arg(
                Arg::with_name("slots")
                    .index(1)
                    .value_name("SLOTS")
                    .validator(is_slot)
                    .takes_value(true)
                    .multiple(true)
                    .required(true)
                    .help("Slots to mark as not dead"),
            ),
        SubCommand::with_name("repair-roots")
            .about(
                "Traverses the AncestorIterator backward from a last known root to restore \
                 missing roots to the Root column",
            )
            .settings(&hidden)
            .arg(
                Arg::with_name("start_root")
                    .long("before")
                    .value_name("NUM")
                    .takes_value(true)
                    .help("Recent root after the range to repair"),
            )
            .arg(
                Arg::with_name("end_root")
                    .long("until")
                    .value_name("NUM")
                    .takes_value(true)
                    .help("Earliest slot to check for root repair"),
            )
            .arg(
                Arg::with_name("max_slots")
                    .long("repair-limit")
                    .value_name("NUM")
                    .takes_value(true)
                    .default_value("2000")
                    .required(true)
                    .help("Override the maximum number of slots to check for root repair"),
            ),
        SubCommand::with_name("set-dead-slot")
            .about("Mark one or more slots dead")
            .settings(&hidden)
            .arg(
                Arg::with_name("slots")
                    .index(1)
                    .value_name("SLOTS")
                    .validator(is_slot)
                    .takes_value(true)
                    .multiple(true)
                    .required(true)
                    .help("Slots to mark dead"),
            ),
        SubCommand::with_name("shred-meta")
            .about("Prints raw shred metadata")
            .settings(&hidden)
            .arg(&starting_slot_arg)
            .arg(&ending_slot_arg),
        SubCommand::with_name("slot")
            .about("Print the contents of one or more slots")
            .settings(&hidden)
            .arg(&allow_dead_slots_arg)
            .arg(
                Arg::with_name("slots")
                    .index(1)
                    .value_name("SLOTS")
                    .validator(is_slot)
                    .takes_value(true)
                    .multiple(true)
                    .required(true)
                    .help("Slots to print"),
            ),
    ]
}

pub fn blockstore_process_command(ledger_path: &Path, matches: &ArgMatches<'_>) {
    do_blockstore_process_command(ledger_path, matches).unwrap_or_else(|err| {
        eprintln!("Failed to complete command: {err:?}");
        std::process::exit(1);
    });
}

fn do_blockstore_process_command(ledger_path: &Path, matches: &ArgMatches<'_>) -> Result<()> {
    let ledger_path = canonicalize_ledger_path(ledger_path);
    let verbose_level = matches.occurrences_of("verbose");

    match matches.subcommand() {
        ("analyze-storage", Some(arg_matches)) => analyze_storage(&crate::open_blockstore(
            &ledger_path,
            arg_matches,
            AccessType::ReadOnly,
        ))?,
        ("bounds", Some(arg_matches)) => {
            let output_format = OutputFormat::from_matches(arg_matches, "output_format", false);
            let all = arg_matches.is_present("all");

            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let slot_meta_iterator = blockstore.slot_meta_iterator(0)?;
            let slots: Vec<_> = slot_meta_iterator.map(|(slot, _)| slot).collect();

            let slot_bounds = if slots.is_empty() {
                SlotBounds::default()
            } else {
                // Collect info about slot bounds
                let mut bounds = SlotBounds {
                    slots: SlotInfo {
                        total: slots.len(),
                        first: Some(*slots.first().unwrap()),
                        last: Some(*slots.last().unwrap()),
                        ..SlotInfo::default()
                    },
                    ..SlotBounds::default()
                };
                if all {
                    bounds.all_slots = Some(&slots);
                }

                // Consider also rooted slots, if present
                let rooted_slot_iterator = blockstore.rooted_slot_iterator(0)?;
                let mut first_rooted = None;
                let mut last_rooted = None;
                let mut total_rooted = 0;
                for (i, slot) in rooted_slot_iterator.into_iter().enumerate() {
                    if i == 0 {
                        first_rooted = Some(slot);
                    }
                    last_rooted = Some(slot);
                    total_rooted += 1;
                }
                let last_root_for_comparison = last_rooted.unwrap_or_default();
                let count_past_root = slots
                    .iter()
                    .rev()
                    .take_while(|slot| *slot > &last_root_for_comparison)
                    .count();

                bounds.roots = SlotInfo {
                    total: total_rooted,
                    first: first_rooted,
                    last: last_rooted,
                    num_after_last_root: Some(count_past_root),
                };

                bounds
            };

            // Print collected data
            println!("{}", output_format.formatted_string(&slot_bounds));
        }
        ("copy", Some(arg_matches)) => {
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            let ending_slot = value_t_or_exit!(arg_matches, "ending_slot", Slot);
            let target_ledger =
                PathBuf::from(value_t_or_exit!(arg_matches, "target_ledger", String));

            let source = crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let target = crate::open_blockstore(
                &target_ledger,
                arg_matches,
                AccessType::PrimaryForMaintenance,
            );
            let mut pinnable_slice = target.new_pinnable_slice();
            let mut write_batch = target.get_write_batch();

            for (slot, _meta) in source.slot_meta_iterator(starting_slot)? {
                if slot > ending_slot {
                    break;
                }
                let shreds = source.get_data_shreds_for_slot(slot, 0)?;
                if target
                    .insert_trusted_shreds(shreds, &mut pinnable_slice, &mut write_batch)
                    .is_err()
                {
                    warn!("error inserting shreds for slot {slot}");
                }
            }
        }
        ("dead-slots", Some(arg_matches)) => {
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            for slot in blockstore.dead_slots_iterator(starting_slot)? {
                println!("{slot}");
            }
        }
        ("duplicate-slots", Some(arg_matches)) => {
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            let output_format =
                OutputFormat::from_matches(arg_matches, "output_format", verbose_level > 1);
            for slot in blockstore.duplicate_slots_iterator(starting_slot)? {
                println!("{slot}");
                if verbose_level > 0 {
                    let proof = blockstore.get_duplicate_slot(slot).unwrap();
                    let cli_duplicate_proof = CliDuplicateSlotProof::from(proof);
                    println!("{}", output_format.formatted_string(&cli_duplicate_proof));
                }
            }
        }
        ("latest-optimistic-slots", Some(arg_matches)) => {
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let num_slots = value_t_or_exit!(arg_matches, "num_slots", usize);
            let exclude_vote_only_slots = arg_matches.is_present("exclude_vote_only_slots");
            let slots =
                get_latest_optimistic_slots(&blockstore, num_slots, exclude_vote_only_slots);

            for (slot, hash_and_timestamp_opt, contains_nonvote) in slots.iter() {
                let (time_str, hash_str) = if let Some((hash, timestamp)) = hash_and_timestamp_opt {
                    let secs: u64 = (timestamp / 1_000) as u64;
                    let nanos: u32 = ((timestamp % 1_000) * 1_000_000) as u32;
                    let t = UNIX_EPOCH + Duration::new(secs, nanos);
                    let datetime: DateTime<Utc> = t.into();

                    (datetime.to_rfc3339(), format!("{hash}"))
                } else {
                    let unknown = "Unknown";
                    (String::from(unknown), String::from(unknown))
                };
                let vote_only = !contains_nonvote;
                println!(
                    "Slot {slot}\n  Bank Hash: {hash_str:>44}, Timestamp: {time_str}, Vote Only: \
                     {vote_only}",
                );
            }
        }
        ("list-roots", Some(arg_matches)) => {
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);

            let max_height = value_t!(arg_matches, "max_height", usize).unwrap_or(usize::MAX);
            let start_root = value_t!(arg_matches, "start_root", Slot).unwrap_or(0);
            let num_roots = value_t_or_exit!(arg_matches, "num_roots", usize);

            let iter = blockstore.rooted_slot_iterator(start_root)?;

            for slot in iter
                .take(num_roots)
                .take_while(|slot| *slot <= max_height as u64)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                let slot_meta = blockstore
                    .meta(slot)?
                    .ok_or(BlockstoreError::SlotUnavailable)?;
                let blockhash = blockstore
                    .get_slot_entries(slot, u64::from(slot_meta.replay_fec_set_index))?
                    .last()
                    .unwrap()
                    .hash;
                println!("{slot}: {blockhash:?}");
            }
        }
        ("parse_full_frozen", Some(arg_matches)) => {
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            let ending_slot = value_t_or_exit!(arg_matches, "ending_slot", Slot);
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let mut ancestors = BTreeSet::new();
            assert!(
                blockstore.meta(ending_slot)?.is_some(),
                "Ending slot doesn't exist"
            );
            for a in AncestorIterator::new(ending_slot, &blockstore) {
                ancestors.insert(a);
                if a <= starting_slot {
                    break;
                }
            }
            println!("ancestors: {:?}", ancestors.iter());

            let mut frozen = BTreeMap::new();
            let mut full = BTreeMap::new();
            let frozen_regex = Regex::new(r"bank frozen: (\d*)").unwrap();
            let full_regex = Regex::new(r"slot (\d*) is full").unwrap();

            let log_file = PathBuf::from(value_t_or_exit!(arg_matches, "log_path", String));
            let f = BufReader::new(File::open(log_file)?);
            println!("Reading log file");
            for line in f.lines().map_while(std::io::Result::ok) {
                let parse_results = {
                    if let Some(slot_string) = frozen_regex.captures_iter(&line).next() {
                        Some((slot_string, &mut frozen))
                    } else {
                        full_regex
                            .captures_iter(&line)
                            .next()
                            .map(|slot_string| (slot_string, &mut full))
                    }
                };

                if let Some((slot_string, map)) = parse_results {
                    let slot = slot_string
                        .get(1)
                        .expect("Only one match group")
                        .as_str()
                        .parse::<u64>()
                        .unwrap();
                    if ancestors.contains(&slot) && !map.contains_key(&slot) {
                        map.insert(slot, line);
                    }
                    if slot == ending_slot && frozen.contains_key(&slot) && full.contains_key(&slot)
                    {
                        break;
                    }
                }
            }

            for ((slot1, frozen_log), (slot2, full_log)) in frozen.iter().zip(full.iter()) {
                assert_eq!(slot1, slot2);
                println!("Slot: {slot1}\n, full: {full_log}\n, frozen: {frozen_log}");
            }
        }
        ("print", Some(arg_matches)) => {
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            let ending_slot = value_t!(arg_matches, "ending_slot", Slot).unwrap_or(Slot::MAX);
            let num_slots = value_t!(arg_matches, "num_slots", Slot).ok();
            let allow_dead_slots = arg_matches.is_present("allow_dead_slots");
            let only_rooted = arg_matches.is_present("only_rooted");
            let output_format = OutputFormat::from_matches(arg_matches, "output_format", false);

            output_ledger(
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly),
                starting_slot,
                ending_slot,
                allow_dead_slots,
                output_format,
                num_slots,
                verbose_level,
                only_rooted,
            )?;
        }
        ("print-file-metadata", Some(arg_matches)) => {
            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            let sst_file_name = arg_matches.value_of("file_name");
            print_blockstore_file_metadata(&blockstore, &sst_file_name)?;
        }
        ("purge", Some(arg_matches)) => {
            let start_slot = value_t_or_exit!(arg_matches, "start_slot", Slot);
            let end_slot = value_t!(arg_matches, "end_slot", Slot).ok();
            let dead_slots_only = arg_matches.is_present("dead_slots_only");

            let blockstore = crate::open_blockstore(
                &ledger_path,
                arg_matches,
                AccessType::PrimaryForMaintenance,
            );

            let Some(highest_slot) = blockstore.highest_slot()? else {
                return Err(LedgerToolError::BadArgument(
                    "blockstore is empty".to_string(),
                ));
            };

            let end_slot = if let Some(slot) = end_slot {
                std::cmp::min(slot, highest_slot)
            } else {
                highest_slot
            };
            if end_slot < start_slot {
                return Err(LedgerToolError::BadArgument(format!(
                    "starting slot {start_slot} should be less than or equal to ending slot \
                     {end_slot}"
                )));
            }

            if !dead_slots_only {
                blockstore.purge_slots_cleanup_chaining(start_slot, end_slot, PurgeType::Exact)?;
            } else {
                let dead_slots: Vec<_> = blockstore
                    .dead_slots_iterator(start_slot)?
                    .take_while(|s| *s <= end_slot)
                    .collect();
                // Iterate the slots in reverse order so that purging does not
                // retain an empty `SlotMeta` for dead slots that are chained to
                // each other
                for dead_slot in dead_slots.into_iter().rev() {
                    info!("Purging dead slot {dead_slot}");
                    blockstore.purge_slots_cleanup_chaining(
                        dead_slot,
                        dead_slot,
                        PurgeType::Exact,
                    )?;
                }
            }
        }
        ("remove-dead-slot", Some(arg_matches)) => {
            let slots = values_t_or_exit!(arg_matches, "slots", Slot);
            let blockstore = crate::open_blockstore(
                &ledger_path,
                arg_matches,
                AccessType::PrimaryForMaintenance,
            );
            for slot in slots {
                blockstore
                    .remove_dead_slot(slot)
                    .map(|_| println!("Slot {slot} not longer marked dead"))?;
            }
        }
        ("repair-roots", Some(arg_matches)) => {
            let blockstore = crate::open_blockstore(
                &ledger_path,
                arg_matches,
                AccessType::PrimaryForMaintenance,
            );

            let start_root =
                value_t!(arg_matches, "start_root", Slot).unwrap_or_else(|_| blockstore.max_root());
            let max_slots = value_t_or_exit!(arg_matches, "max_slots", u64);
            let end_root = value_t!(arg_matches, "end_root", Slot)
                .unwrap_or_else(|_| start_root.saturating_sub(max_slots));
            assert!(start_root > end_root);
            // Adjust by one since start_root need not be checked
            let num_slots = start_root - end_root - 1;
            if arg_matches.is_present("end_root") && num_slots > max_slots {
                return Err(LedgerToolError::BadArgument(format!(
                    "Requested range {num_slots} too large, max {max_slots}. Either adjust \
                     `--until` value, or pass a larger `--repair-limit` to override the limit",
                )));
            }

            let num_repaired_roots = blockstore.scan_and_fix_roots(
                Some(start_root),
                Some(end_root),
                &AtomicBool::new(false),
            )?;
            println!("Successfully repaired {num_repaired_roots} roots");
        }
        ("set-dead-slot", Some(arg_matches)) => {
            let slots = values_t_or_exit!(arg_matches, "slots", Slot);
            let blockstore = crate::open_blockstore(
                &ledger_path,
                arg_matches,
                AccessType::PrimaryForMaintenance,
            );
            for slot in slots {
                blockstore
                    .set_dead_slot(slot)
                    .map(|_| println!("Slot {slot} marked dead"))?;
            }
        }
        ("shred-meta", Some(arg_matches)) => {
            #[derive(Debug)]
            #[allow(dead_code)]
            struct ShredMeta<'a> {
                slot: Slot,
                full_slot: bool,
                shred_index: usize,
                data: bool,
                code: bool,
                last_in_slot: bool,
                data_complete: bool,
                shred: &'a Shred,
            }
            let starting_slot = value_t_or_exit!(arg_matches, "starting_slot", Slot);
            let ending_slot = value_t!(arg_matches, "ending_slot", Slot).unwrap_or(Slot::MAX);
            let ledger = crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            for (slot, _meta) in ledger
                .slot_meta_iterator(starting_slot)?
                .take_while(|(slot, _)| *slot <= ending_slot)
            {
                let full_slot = ledger.is_full(slot);
                if let Ok(shreds) = ledger.get_data_shreds_for_slot(slot, 0) {
                    for (shred_index, shred) in shreds.iter().enumerate() {
                        println!(
                            "{:#?}",
                            ShredMeta {
                                slot,
                                full_slot,
                                shred_index,
                                data: shred.is_data(),
                                code: shred.is_code(),
                                data_complete: shred.data_complete(),
                                last_in_slot: shred.last_in_slot(),
                                shred,
                            }
                        );
                    }
                }
            }
        }
        ("slot", Some(arg_matches)) => {
            let slots = values_t_or_exit!(arg_matches, "slots", Slot);
            let allow_dead_slots = arg_matches.is_present("allow_dead_slots");
            let output_format = OutputFormat::from_matches(arg_matches, "output_format", false);

            let blockstore =
                crate::open_blockstore(&ledger_path, arg_matches, AccessType::ReadOnly);
            for slot in slots {
                output_slot(
                    &blockstore,
                    slot,
                    allow_dead_slots,
                    &output_format,
                    verbose_level,
                )?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use {
        super::*,
        solana_entry::entry::next_versioned_entry,
        solana_instruction::Instruction,
        solana_ledger::{
            blockstore::{entries_to_test_shreds, make_many_slot_entries},
            get_tmp_ledger_path_auto_delete,
        },
        solana_message::{Message, VersionedMessage, v0},
        solana_pubkey::Pubkey,
        solana_signature::Signature,
        solana_transaction::versioned::VersionedTransaction,
        test_case::{test_case, test_matrix},
    };

    fn new_legacy_transaction(program_id: Pubkey) -> VersionedTransaction {
        let payer = Pubkey::new_unique();
        let instructions = [Instruction::new_with_bytes(program_id, &[], vec![])];
        VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::Legacy(Message::new(&instructions, Some(&payer))),
        }
    }

    fn new_v0_transaction(program_id: Pubkey) -> VersionedTransaction {
        let payer = Pubkey::new_unique();
        let instructions = [Instruction::new_with_bytes(program_id, &[], vec![])];
        VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::V0(
                v0::Message::try_compile(&payer, &instructions, &[], Hash::default()).unwrap(),
            ),
        }
    }

    #[test_case(new_legacy_transaction(solana_vote_program::id()), false)]
    #[test_case(new_legacy_transaction(Pubkey::new_unique()), true)]
    #[test_case(new_v0_transaction(solana_vote_program::id()), false)]
    #[test_case(new_v0_transaction(Pubkey::new_unique()), true)]
    fn test_slot_contains_nonvote_tx(transaction: VersionedTransaction, is_nonvote: bool) {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let entry = next_versioned_entry(&Hash::default(), 1, vec![transaction]);
        let shreds = entries_to_test_shreds(&[entry], 1, 0, true, 0);

        blockstore.insert_shreds(shreds, false).unwrap();

        assert_eq!(slot_contains_nonvote_tx(&blockstore, 1), is_nonvote);
    }

    enum SanitizationFailure {
        MissingSignatures,
        InvalidProgramIdIndex,
    }

    #[test_matrix(
        [
            new_legacy_transaction(Pubkey::new_unique()),
            new_v0_transaction(Pubkey::new_unique()),
        ],
        [SanitizationFailure::MissingSignatures, SanitizationFailure::InvalidProgramIdIndex]
    )]
    fn test_slot_contains_nonvote_tx_includes_unsanitized_transaction(
        mut transaction: VersionedTransaction,
        failure: SanitizationFailure,
    ) {
        match failure {
            SanitizationFailure::MissingSignatures => transaction.signatures.clear(),
            SanitizationFailure::InvalidProgramIdIndex => {
                let instructions = match &mut transaction.message {
                    VersionedMessage::Legacy(message) => &mut message.instructions,
                    VersionedMessage::V0(message) => &mut message.instructions,
                    VersionedMessage::V1(message) => &mut message.instructions,
                };
                instructions[0].program_id_index = u8::MAX;
            }
        }

        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let entry = next_versioned_entry(
            &Hash::default(),
            1,
            vec![
                new_legacy_transaction(solana_vote_program::id()),
                transaction,
            ],
        );
        let shreds = entries_to_test_shreds(&[entry], 1, 0, true, 0);

        blockstore.insert_shreds(shreds, false).unwrap();

        assert!(slot_contains_nonvote_tx(&blockstore, 1));
    }

    #[test]
    fn test_latest_optimistic_ancestors() {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        // Insert 5 slots into blockstore
        let start_slot = 0;
        let num_slots = 5;
        let entries_per_shred = 5;
        let (shreds, _) = make_many_slot_entries(start_slot, num_slots, entries_per_shred);
        blockstore.insert_shreds(shreds, false).unwrap();

        // Mark even shreds as optimistically confirmed
        (0..num_slots).step_by(2).for_each(|slot| {
            blockstore
                .insert_optimistic_slot(slot, &Hash::default(), UnixTimestamp::default())
                .unwrap();
        });

        let exclude_vote_only_slots = false;
        let optimistic_slots: Vec<_> =
            get_latest_optimistic_slots(&blockstore, num_slots as usize, exclude_vote_only_slots)
                .iter()
                .map(|(slot, _, _)| *slot)
                .collect();

        // Should see all slots here since they're all chained, despite only evens getting marked
        // get_latest_optimistic_slots() returns slots in descending order so use .rev()
        let expected: Vec<_> = (start_slot..num_slots).rev().collect();
        assert_eq!(optimistic_slots, expected);
    }

    #[test_case(0)]
    #[test_case(42)]
    #[test_case(Slot::MAX)]
    fn test_raw_key_to_slot(slot: Slot) {
        use solana_ledger::blockstore::column::columns as cf;

        fn check<C: Column + ColumnName>(slot: Slot) -> &'static str {
            check_index::<C>(C::as_index(slot), slot)
        }

        fn check_index<C: Column + ColumnName>(index: C::Index, slot: Slot) -> &'static str {
            let key = C::key(&index);
            assert_eq!(
                raw_key_to_slot(key.as_ref(), C::NAME),
                Some(slot),
                "{}",
                C::NAME
            );
            C::NAME
        }

        let mut checked = BTreeSet::from([
            check::<cf::SlotMeta>(slot),
            check::<cf::Orphans>(slot),
            check::<cf::DeadSlots>(slot),
            check::<cf::DuplicateSlots>(slot),
            check::<cf::ErasureMeta>(slot),
            check::<cf::BankHash>(slot),
            check::<cf::Root>(slot),
            check::<cf::Index>(slot),
            check::<cf::ShredData>(slot),
            check::<cf::ShredCode>(slot),
            // as_index() ignores the slot for columns that are not keyed by slot
            check_index::<cf::TransactionStatus>((Signature::default(), slot), slot),
            check_index::<cf::AddressSignatures>(
                (Pubkey::default(), slot, 0, Signature::default()),
                slot,
            ),
            check::<cf::Rewards>(slot),
            check::<cf::Blocktime>(slot),
            check::<cf::PerfSamples>(slot),
            check::<cf::BlockHeight>(slot),
            check::<cf::OptimisticSlots>(slot),
            check::<cf::MerkleRootMeta>(slot),
            check::<cf::AlternateSlotMeta>(slot),
            check::<cf::AlternateIndex>(slot),
            check::<cf::AlternateShredData>(slot),
            check::<cf::AlternateMerkleRootMeta>(slot),
            check::<cf::DoubleMerkleMeta>(slot),
        ]);

        // TransactionMemos is explicitly mapped to None
        let key = cf::TransactionMemos::key(&cf::TransactionMemos::as_index(slot));
        assert_eq!(raw_key_to_slot(&key, cf::TransactionMemos::NAME), None);
        checked.insert(cf::TransactionMemos::NAME);

        // A column added to the schema must also be handled above
        assert_eq!(checked, BTreeSet::from(Blockstore::column_names()));
    }
}
