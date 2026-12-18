use {
    crate::{args::*, canonicalize_ledger_path, ledger_utils::*},
    clap::{App, AppSettings, Arg, ArgMatches, SubCommand},
    log::*,
    serde::{Deserialize, Serialize},
    serde_json::Result,
    solana_account::{AccountSharedData, state_traits::StateMutWincode as _},
    solana_cli_output::{OutputFormat, QuietDisplay, VerboseDisplay},
    solana_clock::Slot,
    solana_ledger::blockstore_options::AccessType,
    solana_loader_v3_interface::state::UpgradeableLoaderState,
    solana_program_runtime::{
        abi::ABI,
        create_vm,
        invoke_context::{BpfAllocator, InvokeContext},
        memory_context::MemoryContext,
        program_cache::{
            DELAY_VISIBILITY_SLOT_OFFSET,
            entry::{ProgramCacheEntry, ProgramCacheEntryType},
            env::ProgramRuntimeEnvironment,
            metrics::LoadProgramMetrics,
        },
        serialization::{SerializationResult, serialize_parameters},
        vm::parrot_interpreter_enabled,
        with_mock_invoke_context,
    },
    solana_pubkey::Pubkey,
    solana_runtime::bank::Bank,
    solana_sbpf::{
        assembler::assemble,
        ebpf::{MM_HEAP_START, MM_INPUT_START, MM_RODATA_START, MM_STACK_START},
        elf::Executable,
        memory_region::{MemoryMapping, MemoryRegion},
        static_analysis::Analysis,
        verifier::RequisiteVerifier,
        vm::{CallFrame, ExecutionMode},
    },
    solana_sdk_ids::{bpf_loader_upgradeable, sysvar},
    solana_syscalls::create_program_runtime_environment,
    solana_transaction_context::{
        IndexOfAccount, instruction::InstructionContext, instruction_accounts::InstructionAccount,
    },
    std::{
        collections::HashMap,
        fmt::{self, Debug, Formatter},
        fs::File,
        io::{Read, Seek, Write},
        path::Path,
        process::exit,
        sync::Arc,
        time::{Duration, Instant},
    },
};

// The ELF magic number [ELFMAG0, ELFMAG1, ELFGMAG2, ELFMAG3] as defined by
// https://github.com/torvalds/linux/blob/master/include/uapi/linux/elf.h
const ELF_MAGIC_NUMBER: [u8; 4] = [0x7f, 0x45, 0x4c, 0x46];

#[derive(Serialize, Deserialize, Debug)]
struct Account {
    key: String,
    owner: Option<String>,
    is_signer: Option<bool>,
    is_writable: Option<bool>,
    lamports: Option<u64>,
    data: Option<Vec<u8>>,
}
#[derive(Serialize, Deserialize)]
struct Input {
    program_id: String,
    accounts: Vec<Account>,
    #[serde(with = "serde_bytes")]
    instruction_data: Vec<u8>,
}
fn load_accounts(path: &Path) -> Result<Input> {
    let file = File::open(path).unwrap();
    let input: Input = serde_json::from_reader(file)?;
    info!("Program input:");
    info!("program_id: {}", input.program_id);
    info!("accounts {:?}", input.accounts);
    info!("instruction_data {:?}", input.instruction_data);
    info!("----------------------------------------");
    Ok(input)
}

fn load_blockstore(ledger_path: &Path, arg_matches: &ArgMatches<'_>) -> Arc<Bank> {
    let process_options = parse_process_options(ledger_path, arg_matches);

    let genesis_config = open_genesis_config_by(ledger_path, arg_matches);
    info!("genesis hash: {}", genesis_config.hash());
    let blockstore = open_blockstore(ledger_path, arg_matches, AccessType::ReadOnly);
    let LoadAndProcessLedgerOutput { bank_forks, .. } = load_and_process_ledger_or_exit(
        arg_matches,
        &genesis_config,
        Arc::new(blockstore),
        process_options,
        None,
    );

    bank_forks.read().unwrap().working_bank()
}

fn append_program_accounts(
    transaction_accounts: &mut Vec<(Pubkey, AccountSharedData)>,
    loader_id: Pubkey,
    program_id: Pubkey,
    epoch_schedule_account: AccountSharedData,
) -> IndexOfAccount {
    transaction_accounts.push((
        loader_id,
        AccountSharedData::empty(0, &solana_sdk_ids::native_loader::id()),
    ));
    let program_index = transaction_accounts.len().try_into().unwrap();
    transaction_accounts.push((
        program_id, // ID of the loaded program. It can modify accounts with the same owner key
        AccountSharedData::empty(0, &loader_id),
    ));
    transaction_accounts.push((sysvar::epoch_schedule::id(), epoch_schedule_account));
    program_index
}

pub trait ProgramSubCommand {
    fn program_subcommand(self) -> Self;
}

impl ProgramSubCommand for App<'_, '_> {
    fn program_subcommand(self) -> Self {
        let program_arg = Arg::with_name("PROGRAM")
            .help(
                "Program file to use. This is either an ELF shared-object file to be executed, or \
                 an assembly file to be assembled and executed.",
            )
            .required(true)
            .index(1);

        let load_genesis_config_arg = load_genesis_arg();
        let accounts_db_config_args = accounts_db_args();
        let snapshot_config_args = snapshot_args();

        self.subcommand(
            SubCommand::with_name("program")
        .about("Run to test, debug, and analyze on-chain programs.")
        .setting(AppSettings::InferSubcommands)
        .setting(AppSettings::SubcommandRequiredElseHelp)
        .subcommand(
            SubCommand::with_name("cfg")
                .about("generates Control Flow Graph of the program.")
                .arg(&program_arg)
        )
        .subcommand(
            SubCommand::with_name("disassemble")
                .about("dumps disassembled code of the program.")
                .arg(&program_arg)
        )
        .subcommand(
            SubCommand::with_name("run")
                .about(
                    "The command executes on-chain programs in a mocked environment.",
                )
                .arg(
                    Arg::with_name("input")
                        .help(
                            r#"Input for the program to run on, where FILE is a name of a JSON file
with input data, or BYTES is the number of 0-valued bytes to allocate for program parameters"

The input data for a program execution have to be in JSON format
and the following fields are required
{
    "program_id": "DozgQiYtGbdyniV2T74xMdmjZJvYDzoRFFqw7UR5MwPK",
    "accounts": [
        {
            "key": "524HMdYYBy6TAn4dK5vCcjiTmT2sxV6Xoue5EXrz22Ca",
            "owner": "BPFLoaderUpgradeab1e11111111111111111111111",
            "is_signer": false,
            "is_writable": true,
            "lamports": 1000,
            "data": [0, 0, 0, 3]
        }
    ],
    "instruction_data": [31, 32, 23, 24]
}
"#,
                        )
                        .short("i")
                        .long("input")
                        .value_name("FILE / BYTES")
                        .takes_value(true)
                        .default_value("0"),
                )
                .arg(&load_genesis_config_arg)
                .args(&accounts_db_config_args)
                .args(&snapshot_config_args)
                .arg(
                    Arg::with_name("mode")
                        .help(
                            "Mode of execution, where 'interpreter' runs \
                             the program in the virtual machine's interpreter, 'debugger' is the same as 'interpreter' \
                             but hosts a GDB interface, and 'jit' precompiles the program to native machine code \
                             before executing it in the virtual machine.",
                        )
                        .short("e")
                        .long("mode")
                        .takes_value(true)
                        .value_name("VALUE")
                        .possible_values(&["interpreter", "debugger", "jit"])
                        .default_value("jit"),
                )
                .arg(
                    Arg::with_name("instruction limit")
                        .help("Limit the number of instructions to execute")
                        .long("limit")
                        .takes_value(true)
                        .value_name("COUNT")
                        .default_value("9223372036854775807"),
                )
                .arg(
                    Arg::with_name("port")
                        .help("Port to use for the connection with a remote debugger")
                        .long("port")
                        .takes_value(true)
                        .value_name("PORT")
                        .default_value("9001"),
                )
                .arg(
                    Arg::with_name("trace")
                        .help("Output instruction trace")
                        .short("t")
                        .long("trace")
                        .takes_value(true)
                        .value_name("FILE"),
                )
                .arg(&program_arg)
        )
        )
    }
}

#[derive(Serialize)]
struct Output {
    result: String,
    instruction_count: u64,
    execution_time: Duration,
    log: Vec<String>,
}

impl fmt::Display for Output {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Program output:")?;
        writeln!(f, "Result: {}", self.result)?;
        writeln!(f, "Instruction Count: {}", self.instruction_count)?;
        writeln!(f, "Execution time: {} us", self.execution_time.as_micros())?;
        for line in &self.log {
            writeln!(f, "{line}")?;
        }
        Ok(())
    }
}

impl QuietDisplay for Output {}
impl VerboseDisplay for Output {}

// Replace with std::lazy::Lazy when stabilized.
// https://github.com/rust-lang/rust/issues/74465
struct LazyAnalysis<'a, 'b> {
    analysis: Option<Analysis<'a>>,
    executable: &'a Executable<InvokeContext<'b, 'b>>,
}

impl<'a, 'b> LazyAnalysis<'a, 'b> {
    fn new(executable: &'a Executable<InvokeContext<'b, 'b>>) -> Self {
        Self {
            analysis: None,
            executable,
        }
    }

    fn analyze(&mut self) -> &Analysis<'_> {
        if let Some(ref analysis) = self.analysis {
            return analysis;
        }
        self.analysis
            .insert(Analysis::from_executable(self.executable).unwrap())
    }
}

fn load_program<'a>(
    filename: &Path,
    program_id: Pubkey,
    invoke_context: &InvokeContext<'a, 'a>,
) -> Executable<InvokeContext<'a, 'a>> {
    let mut file = File::open(filename).unwrap();
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).unwrap();
    file.rewind().unwrap();
    let is_elf = magic == ELF_MAGIC_NUMBER;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents).unwrap();
    let slot = Slot::default();
    let loader_key = bpf_loader_upgradeable::id();
    let mut load_program_metrics = LoadProgramMetrics {
        program_id: program_id.to_string(),
        ..LoadProgramMetrics::default()
    };
    let program_runtime_environment = create_program_runtime_environment(
        invoke_context.get_feature_set(),
        invoke_context.get_compute_budget(),
        false, /* deployment */
        true,  /* debugging_features */
    )
    .unwrap();
    // Allowing mut here, since it may be needed for jit compile, which is under a config flag
    #[allow(unused_mut)]
    let mut verified_executable = if is_elf {
        let result = ProgramCacheEntry::load(
            &loader_key,
            ProgramRuntimeEnvironment::clone(&program_runtime_environment),
            slot,
            &contents,
            &mut load_program_metrics,
        );
        match result {
            Ok(loaded_program) => match loaded_program.program {
                ProgramCacheEntryType::Loaded(program) => Ok(program),
                _ => unreachable!(),
            },
            Err(err) => Err(format!("Loading executable failed: {err:?}")),
        }
    } else {
        assemble::<InvokeContext>(
            std::str::from_utf8(contents.as_slice()).unwrap(),
            Arc::clone(&*program_runtime_environment),
        )
        .map_err(|err| format!("Assembling executable failed: {err:?}"))
        .and_then(|executable| {
            executable
                .verify::<RequisiteVerifier>()
                .map_err(|err| format!("Verifying executable failed: {err:?}"))?;
            Ok(executable)
        })
    }
    .unwrap();
    #[cfg(all(not(target_os = "windows"), target_arch = "x86_64"))]
    if solana_program_runtime::vm::parrot_jit_enabled() {
        verified_executable.parrot_compile().unwrap();
    } else if !parrot_interpreter_enabled() {
        verified_executable.jit_compile().unwrap();
    }
    unsafe {
        std::mem::transmute::<
            Executable<InvokeContext<'static, 'static>>,
            Executable<InvokeContext<'a, 'a>>,
        >(verified_executable)
    }
}

enum Action {
    Cfg,
    Dis,
}

fn process_static_action(action: Action, matches: &ArgMatches<'_>) {
    let transaction_accounts = Vec::new();
    let program_id = Pubkey::new_unique();
    with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);
    let program = matches.value_of("PROGRAM").unwrap();
    let verified_executable = load_program(Path::new(program), program_id, &invoke_context);
    let mut analysis = LazyAnalysis::new(&verified_executable);
    match action {
        Action::Cfg => {
            let mut file = File::create("cfg.dot").unwrap();
            analysis
                .analyze()
                .visualize_graphically(&mut file, None)
                .unwrap();
        }
        Action::Dis => {
            let stdout = std::io::stdout();
            analysis.analyze().disassemble(&mut stdout.lock()).unwrap();
        }
    };
}

pub fn program(ledger_path: &Path, matches: &ArgMatches<'_>) {
    let matches = match matches.subcommand() {
        ("cfg", Some(arg_matches)) => {
            process_static_action(Action::Cfg, arg_matches);
            return;
        }
        ("disassemble", Some(arg_matches)) => {
            process_static_action(Action::Dis, arg_matches);
            return;
        }
        ("run", Some(arg_matches)) => arg_matches,
        _ => unreachable!(),
    };
    let ledger_path = canonicalize_ledger_path(ledger_path);
    let bank = load_blockstore(&ledger_path, matches);
    let loader_id = bpf_loader_upgradeable::id();
    let mut transaction_accounts = Vec::new();
    let mut instruction_accounts = Vec::new();
    let mut program_id = Pubkey::new_unique();
    let mut cached_account_keys = vec![];

    let instruction_data = match matches.value_of("input").unwrap().parse::<usize>() {
        Ok(allocation_size) => {
            let pubkey = Pubkey::new_unique();
            transaction_accounts.push((
                pubkey,
                AccountSharedData::new_with_data(
                    0,
                    vec![0; allocation_size],
                    &Pubkey::new_unique(),
                ),
            ));
            instruction_accounts.push(InstructionAccount::new(0, false, true));
            vec![]
        }
        Err(_) => {
            let input = load_accounts(Path::new(matches.value_of("input").unwrap())).unwrap();
            program_id = input.program_id.parse::<Pubkey>().unwrap_or_else(|err| {
                eprintln!(
                    "Invalid program ID in input {}, error {}",
                    input.program_id, err,
                );
                program_id
            });
            // Maps a public key to the transaction account index
            let mut txn_acct_indices =
                HashMap::<Pubkey, usize>::with_capacity(input.accounts.len());
            instruction_accounts = input
                .accounts
                .into_iter()
                .map(|account_info| {
                    let pubkey = account_info.key.parse::<Pubkey>().unwrap_or_else(|err| {
                        eprintln!("Invalid key in input {}, error {}", account_info.key, err);
                        exit(1);
                    });
                    let data = account_info.data.unwrap_or_default();
                    let space = data.len();
                    let account = if let Some(account) = bank.get_account(&pubkey) {
                        let owner = *account.owner();
                        if bpf_loader_upgradeable::check_id(&owner)
                            && let Ok(UpgradeableLoaderState::Program {
                                programdata_address,
                            }) = account.state()
                        {
                            debug!("Program data address {programdata_address}");
                            if bank.get_account(&programdata_address).is_some() {
                                cached_account_keys.push(pubkey);
                            }
                        }
                        // Override account data and lamports from input file if provided
                        if space > 0 {
                            let lamports = account_info.lamports.unwrap_or(account.lamports());
                            AccountSharedData::new_with_data(lamports, data, &owner)
                        } else {
                            account
                        }
                    } else {
                        let owner = account_info
                            .owner
                            .unwrap_or(Pubkey::new_unique().to_string());
                        let owner = owner.parse::<Pubkey>().unwrap_or_else(|err| {
                            eprintln!("Invalid owner key in input {owner}, error {err}");
                            Pubkey::new_unique()
                        });
                        let lamports = account_info.lamports.unwrap_or(0);
                        AccountSharedData::new_with_data(lamports, data, &owner)
                    };
                    let txn_acct_index = if let Some(idx) = txn_acct_indices.get(&pubkey) {
                        *idx
                    } else {
                        let idx = transaction_accounts.len();
                        txn_acct_indices.insert(pubkey, idx);
                        transaction_accounts.push((pubkey, account));
                        idx
                    };
                    InstructionAccount::new(
                        txn_acct_index as IndexOfAccount,
                        account_info.is_signer.unwrap_or(false),
                        account_info.is_writable.unwrap_or(false),
                    )
                })
                .collect();
            input.instruction_data
        }
    };
    let epoch_schedule_account = AccountSharedData::new_data_with_space(
        1,
        bank.epoch_schedule(),
        solana_epoch_schedule::SIZE,
        &sysvar::id(),
    )
    .unwrap();
    let program_index = append_program_accounts(
        &mut transaction_accounts,
        loader_id,
        program_id,
        epoch_schedule_account,
    );
    with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);

    // Adding `DELAY_VISIBILITY_SLOT_OFFSET` to slots to accommodate for delay visibility of the program
    let mut program_cache_for_tx_batch =
        ProgramCacheForTxBatch::new(bank.slot() + DELAY_VISIBILITY_SLOT_OFFSET);
    for key in cached_account_keys {
        program_cache_for_tx_batch.replenish(
            key,
            bank.load_program(&key, bank.epoch())
                .expect("Couldn't find program account"),
        );
        debug!("Loaded program {key}");
    }
    invoke_context.program_cache_for_tx_batch = &mut program_cache_for_tx_batch;

    invoke_context
        .transaction_context
        .configure_top_level_instruction_for_tests(
            program_index,
            instruction_accounts,
            instruction_data,
        )
        .unwrap();
    invoke_context.push().unwrap();
    let SerializationResult {
        parameter_bytes: _parameter_bytes,
        regions,
        accounts_metadata: account_lengths,
        instruction_data_offset,
        ..
    } = serialize_parameters(
        &invoke_context
            .transaction_context
            .get_current_instruction_context()
            .unwrap(),
        ABI::V1,
        false, // direct_account_pointers_in_program_input
    )
    .unwrap();

    let regions = [
        MemoryRegion::new_empty(MM_RODATA_START),
        MemoryRegion::new_empty(MM_STACK_START),
        MemoryRegion::new_empty(MM_HEAP_START),
    ]
    .into_iter()
    .chain(regions)
    .collect::<Vec<_>>();
    let program = matches.value_of("PROGRAM").unwrap();
    let verified_executable = load_program(Path::new(program), program_id, &invoke_context);

    let heap_size = invoke_context.get_compute_budget().heap_size;
    let mut memory_mapping = MemoryMapping::new(
        regions.len(),
        verified_executable.get_config(),
        verified_executable.get_sbpf_version(),
    );
    // SAFETY: the regions point to memory that outlives the mapping.
    for (slot, region) in unsafe { memory_mapping.get_regions_mut() }
        .iter_mut()
        .zip(regions)
    {
        *slot = region;
    }

    invoke_context
        .memory_contexts
        .set_memory_context_abi_v1(MemoryContext::new(
            BpfAllocator::new(heap_size as u64),
            account_lengths,
            memory_mapping,
        ))
        .unwrap();

    let (mut vm, _stack, _heap) = unsafe {
        create_vm!(vm, &verified_executable, &mut invoke_context,);
        vm.unwrap()
    };
    let start_time = Instant::now();

    let mode = matches.value_of("mode").unwrap();
    let mut execution_mode = if mode == "jit" {
        ExecutionMode::Jit
    } else if mode == "debugger" {
        vm.debug_port = Some(matches.value_of("port").unwrap().parse::<u16>().unwrap());
        ExecutionMode::Interpreted
    } else if parrot_interpreter_enabled() {
        ExecutionMode::ParrotInterpreted
    } else {
        ExecutionMode::Interpreted
    };
    let mut call_frames = match execution_mode {
        ExecutionMode::Jit => vec![],
        ExecutionMode::Interpreted
        | ExecutionMode::PreferJit
        | ExecutionMode::ParrotInterpreted => {
            vec![CallFrame::default(); verified_executable.get_config().max_call_depth]
        }
    };
    vm.registers[1] = MM_INPUT_START;
    vm.registers[2] = instruction_data_offset as u64;

    let (instruction_count, result) =
        vm.execute_program(&verified_executable, &mut execution_mode, &mut call_frames);
    let duration = Instant::now() - start_time;
    if let Some(trace_option) = matches.value_of("trace") {
        vm.context()
            .iterate_vm_traces(&|instruction_context: InstructionContext,
                                 executable,
                                 register_trace| {
                let mut analysis = LazyAnalysis::new(executable);
                if trace_option == "stdout" {
                    writeln!(
                        &mut std::io::stdout(),
                        "TX Instruction {} Program {:?}",
                        instruction_context.get_index_in_trace(),
                        instruction_context.get_program_key(),
                    )
                    .unwrap();
                    analysis
                        .analyze()
                        .disassemble_register_trace(&mut std::io::stdout(), register_trace)
                        .unwrap();
                } else {
                    let filename = format!(
                        "{}.{}",
                        trace_option,
                        instruction_context.get_index_in_trace()
                    );
                    let mut fd = File::create(filename).unwrap();
                    writeln!(
                        &fd,
                        "TX Instruction {} Program {:?}",
                        instruction_context.get_index_in_trace(),
                        instruction_context.get_program_key(),
                    )
                    .unwrap();
                    analysis
                        .analyze()
                        .disassemble_register_trace(&mut fd, register_trace)
                        .unwrap();
                }
            });
    }
    drop(vm);

    let output = Output {
        result: format!("{result:?}"),
        instruction_count,
        execution_time: duration,
        log: invoke_context
            .get_log_collector()
            .unwrap()
            .borrow()
            .get_recorded_content()
            .to_vec(),
    };
    let output_format = OutputFormat::from_matches(matches, "output_format", false);
    println!("{}", output_format.formatted_string(&output));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_account_index_with_duplicate_accounts() {
        let duplicate_account_key = Pubkey::new_unique();
        let program_id = Pubkey::new_unique();
        let loader_id = bpf_loader_upgradeable::id();
        let mut transaction_accounts = vec![(
            duplicate_account_key,
            AccountSharedData::empty(0, &Pubkey::new_unique()),
        )];
        let instruction_accounts = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(0, false, true),
        ];
        let epoch_schedule_account = AccountSharedData::empty(0, &sysvar::id());

        // Duplicate input accounts are deduplicated into a single transaction
        // account, so the instruction account count differs from the number of
        // transaction accounts preceding the program account.
        assert_ne!(transaction_accounts.len(), instruction_accounts.len());

        let program_index = append_program_accounts(
            &mut transaction_accounts,
            loader_id,
            program_id,
            epoch_schedule_account,
        );
        with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);
        invoke_context
            .transaction_context
            .configure_top_level_instruction_for_tests(program_index, instruction_accounts, vec![])
            .unwrap();
        invoke_context.push().unwrap();

        assert_eq!(
            *invoke_context
                .transaction_context
                .get_current_instruction_context()
                .unwrap()
                .get_program_key()
                .unwrap(),
            program_id
        );
    }
}
