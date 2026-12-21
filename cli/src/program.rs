use {
    crate::{
        checks::*,
        cli::{
            CliCommand, CliCommandInfo, CliConfig, CliError, ProcessResult,
            log_instruction_custom_error, message_into_signed_transaction,
        },
        compute_budget::{
            ComputeUnitConfig, set_compute_unit_limit, simulate_and_update_compute_unit_limit,
        },
        feature::{CliFeatureStatus, get_feature_is_active, status_from_account},
        message_builder::MessageBuilder,
    },
    agave_feature_set::{FEATURE_NAMES, FeatureSet},
    bip39::{Language, Mnemonic},
    clap::{App, AppSettings, Arg, ArgMatches, SubCommand},
    log::*,
    rand::RngCore,
    solana_account::state_traits::StateMutWincode as _,
    solana_account_decoder_client_types::{UiAccount, UiAccountEncoding, UiDataSliceConfig},
    solana_clap_utils::{
        self,
        compute_budget::{ComputeUnitLimit, compute_unit_price_arg},
        fee_payer::{FEE_PAYER_ARG, fee_payer_arg},
        hidden_unless_forced,
        input_parsers::*,
        input_validators::*,
        keypair::*,
        offline::{DUMP_TRANSACTION_MESSAGE, OfflineArgs, SIGN_ONLY_ARG},
    },
    solana_cli_output::{
        CliProgram, CliProgramAccountType, CliProgramAuthority, CliProgramBuffer, CliProgramId,
        CliUpgradeableBuffer, CliUpgradeableBuffers, CliUpgradeableProgram,
        CliUpgradeableProgramClosed, CliUpgradeableProgramExtended, CliUpgradeablePrograms,
        ReturnSignersConfig, return_signers_with_config,
    },
    solana_client::{
        nonblocking::tpu_client::{TpuClient, TpuClientConfig},
        send_and_confirm_transactions_in_parallel::{
            SendAndConfirmConfigV3, SendTransport, send_and_confirm_transactions_in_parallel_v3,
        },
    },
    solana_commitment_config::CommitmentConfig,
    solana_hash::Hash,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_keypair::{Keypair, keypair_from_seed, read_keypair_file},
    solana_loader_v3_interface::{
        get_program_data_address,
        instruction::{self as loader_v3_instruction, MINIMUM_EXTEND_PROGRAM_BYTES},
        state::UpgradeableLoaderState,
    },
    solana_message::VersionedMessage,
    solana_packet::PACKET_DATA_SIZE,
    solana_program_runtime::{
        deploy::morph_into_deployment_environment, execution_budget::SVMTransactionExecutionBudget,
        invoke_context::InvokeContext,
    },
    solana_pubkey::Pubkey,
    solana_remote_wallet::remote_wallet::RemoteWalletManager,
    solana_rpc_client::nonblocking::rpc_client::RpcClient,
    solana_rpc_client_api::{
        client_error::ErrorKind as ClientErrorKind,
        config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
        filter::{Memcmp, RpcFilterType},
        request::MAX_MULTIPLE_ACCOUNTS,
    },
    solana_rpc_client_nonce_utils::nonblocking::blockhash_query::BlockhashQuery,
    solana_runtime_transaction::transaction_limits::MAX_V1_TRANSACTION_SIZE,
    solana_sbpf::{
        elf::{ElfError, Executable, get_sbpf_version},
        error::EbpfError,
        program::SBPFVersion,
        verifier::{LocalVerifier, RequisiteVerifier},
        vm::Config,
    },
    solana_sdk_ids::{bpf_loader, bpf_loader_deprecated, bpf_loader_upgradeable},
    solana_signature::Signature,
    solana_signer::Signer,
    solana_syscalls::create_program_runtime_environment,
    solana_system_interface::{MAX_PERMITTED_DATA_LENGTH, error::SystemError},
    solana_transaction::versioned::VersionedTransaction,
    solana_transaction_error::TransactionError,
    std::{
        fs::File,
        io::{Read, Write},
        mem::size_of,
        num::{NonZeroUsize, Saturating},
        path::PathBuf,
        rc::Rc,
        str::FromStr,
        sync::Arc,
        time::Duration,
    },
};

pub const CLOSE_PROGRAM_WARNING: &str = "WARNING! Closed programs cannot be recreated at the same \
                                         program id. Once a program is closed, it can never be \
                                         invoked again. To proceed with closing, rerun the \
                                         `close` command with the `--bypass-warning` flag";

#[derive(Debug, PartialEq, Eq)]
pub enum ProgramCliCommand {
    Deploy {
        program_location: Option<String>,
        fee_payer_signer_index: SignerIndex,
        program_signer_index: Option<SignerIndex>,
        program_pubkey: Option<Pubkey>,
        buffer_signer_index: Option<SignerIndex>,
        buffer_pubkey: Option<Pubkey>,
        upgrade_authority_signer_index: SignerIndex,
        is_final: bool,
        max_len: Option<usize>,
        skip_fee_check: bool,
        compute_unit_price: Option<u64>,
        max_sign_attempts: usize,
        send_interval: Duration,
        check_interval: Duration,
        auto_extend: bool,
        use_rpc: bool,
        generate_ephemeral_program_id: bool,
        skip_feature_verification: bool,
    },
    Upgrade {
        fee_payer_signer_index: SignerIndex,
        program_pubkey: Pubkey,
        buffer_pubkey: Pubkey,
        upgrade_authority_signer_index: SignerIndex,
        sign_only: bool,
        dump_transaction_message: bool,
        blockhash_query: BlockhashQuery,
        skip_feature_verification: bool,
    },
    WriteBuffer {
        program_location: String,
        fee_payer_signer_index: SignerIndex,
        buffer_signer_index: Option<SignerIndex>,
        buffer_pubkey: Option<Pubkey>,
        buffer_authority_signer_index: SignerIndex,
        max_len: Option<usize>,
        skip_fee_check: bool,
        compute_unit_price: Option<u64>,
        max_sign_attempts: usize,
        send_interval: Duration,
        check_interval: Duration,
        use_rpc: bool,
        skip_feature_verification: bool,
    },
    SetBufferAuthority {
        buffer_pubkey: Pubkey,
        buffer_authority_index: Option<SignerIndex>,
        new_buffer_authority: Pubkey,
    },
    SetUpgradeAuthority {
        program_pubkey: Pubkey,
        upgrade_authority_index: Option<SignerIndex>,
        new_upgrade_authority: Option<Pubkey>,
        sign_only: bool,
        dump_transaction_message: bool,
        blockhash_query: BlockhashQuery,
    },
    SetUpgradeAuthorityChecked {
        program_pubkey: Pubkey,
        upgrade_authority_index: SignerIndex,
        new_upgrade_authority_index: SignerIndex,
        sign_only: bool,
        dump_transaction_message: bool,
        blockhash_query: BlockhashQuery,
    },
    Show {
        account_pubkey: Option<Pubkey>,
        authority_pubkey: Pubkey,
        get_programs: bool,
        get_buffers: bool,
        all: bool,
        use_lamports_unit: bool,
    },
    Dump {
        account_pubkey: Option<Pubkey>,
        output_location: String,
    },
    Close {
        account_pubkey: Option<Pubkey>,
        recipient_pubkey: Pubkey,
        authority_index: SignerIndex,
        use_lamports_unit: bool,
        bypass_warning: bool,
    },
    ExtendProgram {
        program_pubkey: Pubkey,
        payer_signer_index: SignerIndex,
        additional_bytes: u32,
    },
}

pub trait ProgramSubCommands {
    fn program_subcommands(self) -> Self;
}

impl ProgramSubCommands for App<'_, '_> {
    fn program_subcommands(self) -> Self {
        self.subcommand(
            SubCommand::with_name("program")
                .about("Program management")
                .setting(AppSettings::SubcommandRequiredElseHelp)
                .arg(
                    Arg::with_name("skip_fee_check")
                        .long("skip-fee-check")
                        .hidden(hidden_unless_forced())
                        .takes_value(false)
                        .global(true),
                )
                .subcommand(
                    SubCommand::with_name("deploy")
                        .about("Deploy an upgradeable program")
                        .arg(
                            Arg::with_name("program_location")
                                .index(1)
                                .value_name("PROGRAM_FILEPATH")
                                .takes_value(true)
                                .help("/path/to/program.so"),
                        )
                        .arg(fee_payer_arg())
                        .arg(
                            Arg::with_name("buffer")
                                .long("buffer")
                                .value_name("BUFFER_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Intermediate buffer account to write data to, which can be \
                                     used to resume a failed deploy [default: random address]",
                                ),
                        )
                        .arg(
                            Arg::with_name("upgrade_authority")
                                .long("upgrade-authority")
                                .value_name("UPGRADE_AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Upgrade authority [default: the default configured keypair]",
                                ),
                        )
                        .arg(pubkey!(
                            Arg::with_name("program_id")
                                .long("program-id")
                                .value_name("PROGRAM_ID"),
                            "Executable program. For initial deployments, this must be a signer \
                             unless `--generate-ephemeral-program-id` was passed. For upgrades, \
                             can be an address or path to a keypair, but is not required to sign."
                        ))
                        .arg(
                            Arg::with_name("generate_ephemeral_program_id")
                                .long("generate-ephemeral-program-id")
                                .takes_value(false)
                                .conflicts_with("program_id")
                                .help(
                                    "Generates an ephemeral in-memory program keypair during \
                                     initial program deploys. Use when --program-id is not \
                                     provided and no keypair exists at the default location.",
                                ),
                        )
                        .arg(
                            Arg::with_name("final")
                                .long("final")
                                .help("The program will not be upgradeable"),
                        )
                        .arg(
                            Arg::with_name("max_len")
                                .long("max-len")
                                .value_name("max_len")
                                .takes_value(true)
                                .required(false)
                                .help(
                                    "Maximum length of the upgradeable program [default: the \
                                     length of the original deployed program]. Once SIMD-0433 is \
                                     active, upgrades resize the program data account to fit the \
                                     new program, releasing any extra length",
                                ),
                        )
                        .arg(
                            Arg::with_name("allow_excessive_balance")
                                .long("allow-excessive-deploy-account-balance")
                                .hidden(hidden_unless_forced())
                                .takes_value(false)
                                .help(
                                    "Use the designated program id even if the account already \
                                     holds a large balance of SOL (Obsolete)",
                                ),
                        )
                        .arg(
                            Arg::with_name("max_sign_attempts")
                                .long("max-sign-attempts")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("5")
                                .help(
                                    "Maximum number of attempts to sign or resign transactions \
                                     after blockhash expiration. If any transactions sent during \
                                     the program deploy are still unconfirmed after the initially \
                                     chosen recent blockhash expires, those transactions will be \
                                     resigned with a new recent blockhash and resent. Use this \
                                     setting to adjust the maximum number of transaction signing \
                                     iterations. Each blockhash is valid for about 60 seconds, \
                                     which means using the default value of 5 will lead to \
                                     sending transactions for at least 5 minutes or until all \
                                     transactions are confirmed,whichever comes first.",
                                ),
                        )
                        .arg(
                            Arg::with_name("send_interval_ms")
                                .long("send-interval-ms")
                                .value_name("MILLISECONDS")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("5")
                                .help(
                                    "Delay between consecutive write transactions within a send \
                                     pass. Applies to both the TPU and --use-rpc transports, and \
                                     to TPU resends. Use 0 to disable throttling.",
                                ),
                        )
                        .arg(
                            Arg::with_name("check_interval_ms")
                                .long("check-interval-ms")
                                .value_name("MILLISECONDS")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("1000")
                                .help(
                                    "Delay between checks of whether the write transactions have \
                                     landed. Transactions that have not landed are resent after \
                                     each check. The default is 1000 ms. Should be at least the \
                                     duration of a slot.",
                                ),
                        )
                        .arg(Arg::with_name("use_rpc").long("use-rpc").help(
                            "Send write transactions to the configured RPC instead of validator \
                             TPUs",
                        ))
                        .arg(compute_unit_price_arg())
                        .arg(
                            Arg::with_name("no_auto_extend")
                                .long("no-auto-extend")
                                .takes_value(false)
                                .help(
                                    "Don't automatically extend the program's data account size \
                                     (Deprecated: has no effect once SIMD-0433 is active, as \
                                     upgrades resize the account automatically)",
                                ),
                        )
                        .arg(
                            Arg::with_name("skip_feature_verify")
                                .long("skip-feature-verify")
                                .takes_value(false)
                                .help(
                                    "Don't verify program against the activated feature set. This \
                                     setting means a program containing a syscall not yet active \
                                     on mainnet will succeed local verification, but fail during \
                                     the last step of deployment.",
                                ),
                        ),
                )
                .subcommand(
                    SubCommand::with_name("upgrade")
                        .about("Upgrade an upgradeable program")
                        .arg(pubkey!(
                            Arg::with_name("buffer")
                                .index(1)
                                .required(true)
                                .value_name("BUFFER_PUBKEY"),
                            "Intermediate buffer account with new program data"
                        ))
                        .arg(pubkey!(
                            Arg::with_name("program_id")
                                .index(2)
                                .required(true)
                                .value_name("PROGRAM_ID"),
                            "Executable program's address (pubkey)"
                        ))
                        .arg(fee_payer_arg())
                        .arg(
                            Arg::with_name("upgrade_authority")
                                .long("upgrade-authority")
                                .value_name("UPGRADE_AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Upgrade authority [default: the default configured keypair]",
                                ),
                        )
                        .arg(
                            Arg::with_name("skip_feature_verify")
                                .long("skip-feature-verify")
                                .takes_value(false)
                                .help(
                                    "Don't verify program against the activated feature set. This \
                                     setting means a program containing a syscall not yet active \
                                     on mainnet will succeed local verification, but fail during \
                                     the last step of deployment.",
                                ),
                        )
                        .offline_args(),
                )
                .subcommand(
                    SubCommand::with_name("write-buffer")
                        .about("Writes a program into a buffer account")
                        .arg(
                            Arg::with_name("program_location")
                                .index(1)
                                .value_name("PROGRAM_FILEPATH")
                                .takes_value(true)
                                .required(true)
                                .help("/path/to/program.so"),
                        )
                        .arg(fee_payer_arg())
                        .arg(
                            Arg::with_name("buffer")
                                .long("buffer")
                                .value_name("BUFFER_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Buffer account to write data into [default: random address]",
                                ),
                        )
                        .arg(
                            Arg::with_name("buffer_authority")
                                .long("buffer-authority")
                                .value_name("BUFFER_AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help("Buffer authority [default: the default configured keypair]"),
                        )
                        .arg(
                            Arg::with_name("max_len")
                                .long("max-len")
                                .value_name("max_len")
                                .takes_value(true)
                                .required(false)
                                .help(
                                    "Maximum length of the upgradeable program [default: the \
                                     length of the original deployed program]",
                                ),
                        )
                        .arg(
                            Arg::with_name("max_sign_attempts")
                                .long("max-sign-attempts")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("5")
                                .help(
                                    "Maximum number of attempts to sign or resign transactions \
                                     after blockhash expiration. If any transactions sent during \
                                     the program deploy are still unconfirmed after the initially \
                                     chosen recent blockhash expires, those transactions will be \
                                     resigned with a new recent blockhash and resent. Use this \
                                     setting to adjust the maximum number of transaction signing \
                                     iterations. Each blockhash is valid for about 60 seconds, \
                                     which means using the default value of 5 will lead to \
                                     sending transactions for at least 5 minutes or until all \
                                     transactions are confirmed,whichever comes first.",
                                ),
                        )
                        .arg(
                            Arg::with_name("send_interval_ms")
                                .long("send-interval-ms")
                                .value_name("MILLISECONDS")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("5")
                                .help(
                                    "Delay between consecutive write transactions within a send \
                                     pass. Applies to both the TPU and --use-rpc transports, and \
                                     to TPU resends. Use 0 to disable throttling.",
                                ),
                        )
                        .arg(
                            Arg::with_name("check_interval_ms")
                                .long("check-interval-ms")
                                .value_name("MILLISECONDS")
                                .takes_value(true)
                                .validator(is_parsable::<u64>)
                                .default_value("1000")
                                .help(
                                    "Delay between checks of whether the write transactions have \
                                     landed. Transactions that have not landed are resent after \
                                     each check. The default is 1000 ms. Should be at least the \
                                     duration of a slot.",
                                ),
                        )
                        .arg(Arg::with_name("use_rpc").long("use-rpc").help(
                            "Send transactions to the configured RPC instead of validator TPUs",
                        ))
                        .arg(compute_unit_price_arg())
                        .arg(
                            Arg::with_name("skip_feature_verify")
                                .long("skip-feature-verify")
                                .takes_value(false)
                                .help(
                                    "Don't verify program against the activated feature set. This \
                                     setting means a program containing a syscall not yet active \
                                     on mainnet will succeed local verification, but fail during \
                                     the last step of deployment.",
                                ),
                        ),
                )
                .subcommand(
                    SubCommand::with_name("set-buffer-authority")
                        .about("Set a new buffer authority")
                        .arg(
                            Arg::with_name("buffer")
                                .index(1)
                                .value_name("BUFFER_PUBKEY")
                                .takes_value(true)
                                .required(true)
                                .help("Public key of the buffer"),
                        )
                        .arg(
                            Arg::with_name("buffer_authority")
                                .long("buffer-authority")
                                .value_name("BUFFER_AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help("Buffer authority [default: the default configured keypair]"),
                        )
                        .arg(pubkey!(
                            Arg::with_name("new_buffer_authority")
                                .long("new-buffer-authority")
                                .value_name("NEW_BUFFER_AUTHORITY")
                                .required(true),
                            "New buffer authority."
                        )),
                )
                .subcommand(
                    SubCommand::with_name("set-upgrade-authority")
                        .about("Set a new program authority")
                        .arg(
                            Arg::with_name("program_id")
                                .index(1)
                                .value_name("PROGRAM_ADDRESS")
                                .takes_value(true)
                                .required(true)
                                .help("Address of the program to upgrade"),
                        )
                        .arg(
                            Arg::with_name("upgrade_authority")
                                .long("upgrade-authority")
                                .value_name("UPGRADE_AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Upgrade authority [default: the default configured keypair]",
                                ),
                        )
                        .arg(
                            Arg::with_name("new_upgrade_authority")
                                .long("new-upgrade-authority")
                                .value_name("NEW_UPGRADE_AUTHORITY")
                                .required_unless("final")
                                .takes_value(true)
                                .help(
                                    "New upgrade authority (keypair or pubkey). It is strongly \
                                     recommended to pass in a keypair to prevent mistakes in \
                                     setting the upgrade authority. You can opt out of this \
                                     behavior by passing \
                                     --skip-new-upgrade-authority-signer-check if you are really \
                                     confident that you are setting the correct authority. \
                                     Alternatively, If you wish to make the program immutable, \
                                     you should ignore this arg and pass the --final flag.",
                                ),
                        )
                        .arg(
                            Arg::with_name("final")
                                .long("final")
                                .conflicts_with("new_upgrade_authority")
                                .help("The program will not be upgradeable"),
                        )
                        .arg(
                            Arg::with_name("skip_new_upgrade_authority_signer_check")
                                .long("skip-new-upgrade-authority-signer-check")
                                .requires("new_upgrade_authority")
                                .takes_value(false)
                                .help(
                                    "Set this flag if you don't want the new authority to sign \
                                     the set-upgrade-authority transaction.",
                                ),
                        )
                        .offline_args(),
                )
                .subcommand(
                    SubCommand::with_name("show")
                        .about("Display information about a buffer or program")
                        .arg(
                            Arg::with_name("account")
                                .index(1)
                                .value_name("ACCOUNT_ADDRESS")
                                .takes_value(true)
                                .help("Address of the buffer or program to show"),
                        )
                        .arg(
                            Arg::with_name("programs")
                                .long("programs")
                                .conflicts_with("account")
                                .conflicts_with("buffers")
                                .required_unless_one(&["account", "buffers"])
                                .help("Show every upgradeable program that matches the authority"),
                        )
                        .arg(
                            Arg::with_name("buffers")
                                .long("buffers")
                                .conflicts_with("account")
                                .conflicts_with("programs")
                                .required_unless_one(&["account", "programs"])
                                .help("Show every upgradeable buffer that matches the authority"),
                        )
                        .arg(
                            Arg::with_name("all")
                                .long("all")
                                .conflicts_with("account")
                                .conflicts_with("buffer_authority")
                                .help("Show accounts for all authorities"),
                        )
                        .arg(pubkey!(
                            Arg::with_name("buffer_authority")
                                .long("buffer-authority")
                                .value_name("AUTHORITY")
                                .conflicts_with("all"),
                            "Authority [default: the default configured keypair]."
                        ))
                        .arg(
                            Arg::with_name("lamports")
                                .long("lamports")
                                .takes_value(false)
                                .help("Display balance in lamports instead of SOL"),
                        ),
                )
                .subcommand(
                    SubCommand::with_name("dump")
                        .about("Write the program data to a file")
                        .arg(
                            Arg::with_name("account")
                                .index(1)
                                .value_name("ACCOUNT_ADDRESS")
                                .takes_value(true)
                                .required(true)
                                .help("Address of the buffer or program"),
                        )
                        .arg(
                            Arg::with_name("output_location")
                                .index(2)
                                .value_name("OUTPUT_FILEPATH")
                                .takes_value(true)
                                .required(true)
                                .help("/path/to/program.so"),
                        ),
                )
                .subcommand(
                    SubCommand::with_name("close")
                        .about("Close a program or buffer account and withdraw all lamports")
                        .arg(
                            Arg::with_name("account")
                                .index(1)
                                .value_name("ACCOUNT_ADDRESS")
                                .takes_value(true)
                                .validator(is_valid_pubkey)
                                .help("Address of the program or buffer account to close"),
                        )
                        .arg(
                            Arg::with_name("buffers")
                                .long("buffers")
                                .conflicts_with("account")
                                .required_unless("account")
                                .help("Close all buffer accounts that match the authority"),
                        )
                        .arg(
                            Arg::with_name("authority")
                                .long("authority")
                                .alias("buffer-authority")
                                .value_name("AUTHORITY_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Upgrade or buffer authority [default: the default configured \
                                     keypair]",
                                ),
                        )
                        .arg(pubkey!(
                            Arg::with_name("recipient_account")
                                .long("recipient")
                                .value_name("RECIPIENT_ADDRESS"),
                            "Recipient of closed account's lamports [default: the default \
                             configured keypair]."
                        ))
                        .arg(
                            Arg::with_name("lamports")
                                .long("lamports")
                                .takes_value(false)
                                .help("Display balance in lamports instead of SOL"),
                        )
                        .arg(
                            Arg::with_name("bypass_warning")
                                .long("bypass-warning")
                                .takes_value(false)
                                .help("Bypass the permanent program closure warning"),
                        ),
                )
                .subcommand(
                    SubCommand::with_name("extend")
                        .about(
                            "Extend the length of an upgradeable program to deploy larger \
                             programs (Deprecated since v4.5: not needed once SIMD-0433 is \
                             active, as upgrades resize the program data account automatically. \
                             Returns a transaction error once SIMD-0685 is active)",
                        )
                        .arg(
                            Arg::with_name("program_id")
                                .index(1)
                                .value_name("PROGRAM_ID")
                                .takes_value(true)
                                .required(true)
                                .validator(is_valid_pubkey)
                                .help("Address of the program to extend"),
                        )
                        .arg(
                            Arg::with_name("additional_bytes")
                                .index(2)
                                .value_name("ADDITIONAL_BYTES")
                                .takes_value(true)
                                .required(true)
                                .validator(is_parsable::<u32>)
                                .help(
                                    "Number of bytes that will be allocated for the program's \
                                     data account",
                                ),
                        )
                        .arg(
                            Arg::with_name("payer")
                                .long("payer")
                                .value_name("PAYER_SIGNER")
                                .takes_value(true)
                                .validator(is_valid_signer)
                                .help(
                                    "Payer for the additional rent [default: the default \
                                     configured keypair]",
                                ),
                        ),
                ),
        )
        .subcommand(
            SubCommand::with_name("deploy")
                .about(
                    "Deploy has been removed. Use `solana program deploy` instead to deploy \
                     upgradeable programs",
                )
                .setting(AppSettings::Hidden),
        )
    }
}

pub fn parse_program_subcommand(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let (subcommand, sub_matches) = matches.subcommand();
    let matches_skip_fee_check = matches.is_present("skip_fee_check");
    let sub_matches_skip_fee_check = sub_matches
        .map(|m| m.is_present("skip_fee_check"))
        .unwrap_or(false);
    let skip_fee_check = matches_skip_fee_check || sub_matches_skip_fee_check;

    let response = match (subcommand, sub_matches) {
        ("deploy", Some(matches)) => {
            let (fee_payer, fee_payer_pubkey) =
                signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;

            let mut bulk_signers = vec![
                Some(default_signer.signer_from_path(matches, wallet_manager)?),
                fee_payer, // if None, default signer will be supplied
            ];

            let program_location = matches
                .value_of("program_location")
                .map(|location| location.to_string());

            let buffer_pubkey = if let Ok((buffer_signer, Some(buffer_pubkey))) =
                signer_of(matches, "buffer", wallet_manager)
            {
                bulk_signers.push(buffer_signer);
                Some(buffer_pubkey)
            } else {
                pubkey_of_signer(matches, "buffer", wallet_manager)?
            };

            let program_pubkey = if let Ok((program_signer, Some(program_pubkey))) =
                signer_of(matches, "program_id", wallet_manager)
            {
                bulk_signers.push(program_signer);
                Some(program_pubkey)
            } else {
                pubkey_of_signer(matches, "program_id", wallet_manager)?
            };

            let (upgrade_authority, upgrade_authority_pubkey) =
                signer_of(matches, "upgrade_authority", wallet_manager)?;
            bulk_signers.push(upgrade_authority);

            let max_len = value_of(matches, "max_len");

            let signer_info =
                default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

            let compute_unit_price = value_of(matches, "compute_unit_price");
            let max_sign_attempts = value_of(matches, "max_sign_attempts").unwrap();
            let send_interval =
                Duration::from_millis(value_of(matches, "send_interval_ms").unwrap());
            let check_interval =
                Duration::from_millis(value_of(matches, "check_interval_ms").unwrap());

            let auto_extend = !matches.is_present("no_auto_extend");
            if !auto_extend {
                eprintln!(
                    "Warning: --no-auto-extend is deprecated and has no effect once SIMD-0433 is \
                     active, as upgrades resize the program data account automatically"
                );
            }

            let skip_feature_verify = matches.is_present("skip_feature_verify");

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location,
                    fee_payer_signer_index: signer_info.index_of(fee_payer_pubkey).unwrap(),
                    program_signer_index: signer_info.index_of_or_none(program_pubkey),
                    program_pubkey,
                    buffer_signer_index: signer_info.index_of_or_none(buffer_pubkey),
                    buffer_pubkey,
                    upgrade_authority_signer_index: signer_info
                        .index_of(upgrade_authority_pubkey)
                        .unwrap(),
                    is_final: matches.is_present("final"),
                    max_len,
                    skip_fee_check,
                    compute_unit_price,
                    max_sign_attempts,
                    send_interval,
                    check_interval,
                    use_rpc: matches.is_present("use_rpc"),
                    auto_extend,
                    generate_ephemeral_program_id: matches
                        .is_present("generate_ephemeral_program_id"),
                    skip_feature_verification: skip_feature_verify,
                }),
                signers: signer_info.signers,
            }
        }
        ("upgrade", Some(matches)) => {
            let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
            let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
            let blockhash_query = BlockhashQuery::new_from_matches(matches);
            let buffer_pubkey = pubkey_of_signer(matches, "buffer", wallet_manager)
                .unwrap()
                .unwrap();
            let program_pubkey = pubkey_of_signer(matches, "program_id", wallet_manager)
                .unwrap()
                .unwrap();

            let (fee_payer, fee_payer_pubkey) =
                signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;

            let mut bulk_signers = vec![
                fee_payer, // if None, default signer will be supplied
            ];

            let (upgrade_authority, upgrade_authority_pubkey) =
                signer_of(matches, "upgrade_authority", wallet_manager)?;
            bulk_signers.push(upgrade_authority);

            let signer_info =
                default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

            let skip_feature_verify = matches.is_present("skip_feature_verify");

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Upgrade {
                    fee_payer_signer_index: signer_info.index_of(fee_payer_pubkey).unwrap(),
                    program_pubkey,
                    buffer_pubkey,
                    upgrade_authority_signer_index: signer_info
                        .index_of(upgrade_authority_pubkey)
                        .unwrap(),
                    sign_only,
                    dump_transaction_message,
                    blockhash_query,
                    skip_feature_verification: skip_feature_verify,
                }),
                signers: signer_info.signers,
            }
        }
        ("write-buffer", Some(matches)) => {
            let (fee_payer, fee_payer_pubkey) =
                signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;

            let mut bulk_signers = vec![
                Some(default_signer.signer_from_path(matches, wallet_manager)?),
                fee_payer, // if None, default signer will be supplied
            ];

            let buffer_pubkey = if let Ok((buffer_signer, Some(buffer_pubkey))) =
                signer_of(matches, "buffer", wallet_manager)
            {
                bulk_signers.push(buffer_signer);
                Some(buffer_pubkey)
            } else {
                pubkey_of_signer(matches, "buffer", wallet_manager)?
            };

            let (buffer_authority, buffer_authority_pubkey) =
                signer_of(matches, "buffer_authority", wallet_manager)?;
            bulk_signers.push(buffer_authority);

            let max_len = value_of(matches, "max_len");

            let signer_info =
                default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

            let compute_unit_price = value_of(matches, "compute_unit_price");
            let max_sign_attempts = value_of(matches, "max_sign_attempts").unwrap();
            let send_interval =
                Duration::from_millis(value_of(matches, "send_interval_ms").unwrap());
            let check_interval =
                Duration::from_millis(value_of(matches, "check_interval_ms").unwrap());
            let skip_feature_verify = matches.is_present("skip_feature_verify");

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: matches.value_of("program_location").unwrap().to_string(),
                    fee_payer_signer_index: signer_info.index_of(fee_payer_pubkey).unwrap(),
                    buffer_signer_index: signer_info.index_of_or_none(buffer_pubkey),
                    buffer_pubkey,
                    buffer_authority_signer_index: signer_info
                        .index_of(buffer_authority_pubkey)
                        .unwrap(),
                    max_len,
                    skip_fee_check,
                    compute_unit_price,
                    max_sign_attempts,
                    send_interval,
                    check_interval,
                    use_rpc: matches.is_present("use_rpc"),
                    skip_feature_verification: skip_feature_verify,
                }),
                signers: signer_info.signers,
            }
        }
        ("set-buffer-authority", Some(matches)) => {
            let buffer_pubkey = pubkey_of(matches, "buffer").unwrap();

            let (buffer_authority_signer, buffer_authority_pubkey) =
                signer_of(matches, "buffer_authority", wallet_manager)?;
            let new_buffer_authority =
                pubkey_of_signer(matches, "new_buffer_authority", wallet_manager)?.unwrap();

            let signer_info = default_signer.generate_unique_signers(
                vec![
                    Some(default_signer.signer_from_path(matches, wallet_manager)?),
                    buffer_authority_signer,
                ],
                matches,
                wallet_manager,
            )?;

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetBufferAuthority {
                    buffer_pubkey,
                    buffer_authority_index: signer_info.index_of(buffer_authority_pubkey),
                    new_buffer_authority,
                }),
                signers: signer_info.signers,
            }
        }
        ("set-upgrade-authority", Some(matches)) => {
            let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
            let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
            let blockhash_query = BlockhashQuery::new_from_matches(matches);
            let (upgrade_authority_signer, upgrade_authority_pubkey) =
                signer_of(matches, "upgrade_authority", wallet_manager)?;
            let program_pubkey = pubkey_of(matches, "program_id").unwrap();
            let is_final = matches.is_present("final");
            let new_upgrade_authority = if is_final {
                None
            } else {
                pubkey_of_signer(matches, "new_upgrade_authority", wallet_manager)?
            };

            let mut signers = vec![
                Some(default_signer.signer_from_path(matches, wallet_manager)?),
                upgrade_authority_signer,
            ];

            if !is_final && !matches.is_present("skip_new_upgrade_authority_signer_check") {
                let (new_upgrade_authority_signer, _) =
                    signer_of(matches, "new_upgrade_authority", wallet_manager)?;
                signers.push(new_upgrade_authority_signer);
            }

            let signer_info =
                default_signer.generate_unique_signers(signers, matches, wallet_manager)?;

            if matches.is_present("skip_new_upgrade_authority_signer_check") || is_final {
                CliCommandInfo {
                    command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthority {
                        program_pubkey,
                        upgrade_authority_index: signer_info.index_of(upgrade_authority_pubkey),
                        new_upgrade_authority,
                        sign_only,
                        dump_transaction_message,
                        blockhash_query,
                    }),
                    signers: signer_info.signers,
                }
            } else {
                CliCommandInfo {
                    command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthorityChecked {
                        program_pubkey,
                        upgrade_authority_index: signer_info
                            .index_of(upgrade_authority_pubkey)
                            .expect("upgrade authority is missing from signers"),
                        new_upgrade_authority_index: signer_info
                            .index_of(new_upgrade_authority)
                            .expect("new upgrade authority is missing from signers"),
                        sign_only,
                        dump_transaction_message,
                        blockhash_query,
                    }),
                    signers: signer_info.signers,
                }
            }
        }
        ("show", Some(matches)) => {
            let authority_pubkey = if let Some(authority_pubkey) =
                pubkey_of_signer(matches, "buffer_authority", wallet_manager)?
            {
                authority_pubkey
            } else {
                default_signer
                    .signer_from_path(matches, wallet_manager)?
                    .pubkey()
            };

            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: pubkey_of(matches, "account"),
                authority_pubkey,
                get_programs: matches.is_present("programs"),
                get_buffers: matches.is_present("buffers"),
                all: matches.is_present("all"),
                use_lamports_unit: matches.is_present("lamports"),
            }))
        }
        ("dump", Some(matches)) => {
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Dump {
                account_pubkey: pubkey_of(matches, "account"),
                output_location: matches.value_of("output_location").unwrap().to_string(),
            }))
        }
        ("close", Some(matches)) => {
            let account_pubkey = if matches.is_present("buffers") {
                None
            } else {
                pubkey_of_signer(matches, "account", wallet_manager)?
            };

            let recipient_pubkey = if let Some(recipient_pubkey) =
                pubkey_of_signer(matches, "recipient_account", wallet_manager)?
            {
                recipient_pubkey
            } else {
                default_signer
                    .signer_from_path(matches, wallet_manager)?
                    .pubkey()
            };

            let (authority_signer, authority_pubkey) =
                signer_of(matches, "authority", wallet_manager)?;

            let signer_info = default_signer.generate_unique_signers(
                vec![
                    Some(default_signer.signer_from_path(matches, wallet_manager)?),
                    authority_signer,
                ],
                matches,
                wallet_manager,
            )?;

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey,
                    recipient_pubkey,
                    authority_index: signer_info.index_of(authority_pubkey).unwrap(),
                    use_lamports_unit: matches.is_present("lamports"),
                    bypass_warning: matches.is_present("bypass_warning"),
                }),
                signers: signer_info.signers,
            }
        }
        ("extend", Some(matches)) => {
            eprintln!(
                "Warning: `solana program extend` is deprecated since v4.5. Once SIMD-0433 is \
                 activated, use `solana program upgrade`, which will resize the program data \
                 account automatically. Once SIMD-0685 - which depends on SIMD-0433 - is \
                 activated, this command will result in a transaction error."
            );

            let program_pubkey = pubkey_of(matches, "program_id").unwrap();
            let additional_bytes = value_of(matches, "additional_bytes").unwrap();
            let (payer_signer, payer_pubkey) = signer_of(matches, "payer", wallet_manager)?;

            let signer_info = default_signer.generate_unique_signers(
                vec![
                    Some(default_signer.signer_from_path(matches, wallet_manager)?),
                    payer_signer,
                ],
                matches,
                wallet_manager,
            )?;

            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::ExtendProgram {
                    program_pubkey,
                    payer_signer_index: signer_info.index_of(payer_pubkey).unwrap(),
                    additional_bytes,
                }),
                signers: signer_info.signers,
            }
        }
        _ => unreachable!(),
    };
    Ok(response)
}

pub async fn process_program_subcommand(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_subcommand: &ProgramCliCommand,
) -> ProcessResult {
    match program_subcommand {
        ProgramCliCommand::Deploy {
            program_location,
            fee_payer_signer_index,
            program_signer_index,
            program_pubkey,
            buffer_signer_index,
            buffer_pubkey,
            upgrade_authority_signer_index,
            is_final,
            max_len,
            skip_fee_check,
            compute_unit_price,
            max_sign_attempts,
            send_interval,
            check_interval,
            auto_extend,
            use_rpc,
            generate_ephemeral_program_id,
            skip_feature_verification,
        } => {
            process_program_deploy(
                rpc_client,
                config,
                program_location,
                *fee_payer_signer_index,
                *program_signer_index,
                *program_pubkey,
                *buffer_signer_index,
                *buffer_pubkey,
                *upgrade_authority_signer_index,
                *is_final,
                *max_len,
                *skip_fee_check,
                *compute_unit_price,
                *max_sign_attempts,
                *send_interval,
                *check_interval,
                *auto_extend,
                *use_rpc,
                *generate_ephemeral_program_id,
                *skip_feature_verification,
            )
            .await
        }
        ProgramCliCommand::Upgrade {
            fee_payer_signer_index,
            program_pubkey,
            buffer_pubkey,
            upgrade_authority_signer_index,
            sign_only,
            dump_transaction_message,
            blockhash_query,
            skip_feature_verification,
        } => {
            process_program_upgrade(
                rpc_client,
                config,
                *fee_payer_signer_index,
                *program_pubkey,
                *buffer_pubkey,
                *upgrade_authority_signer_index,
                *sign_only,
                *dump_transaction_message,
                blockhash_query,
                *skip_feature_verification,
            )
            .await
        }
        ProgramCliCommand::WriteBuffer {
            program_location,
            fee_payer_signer_index,
            buffer_signer_index,
            buffer_pubkey,
            buffer_authority_signer_index,
            max_len,
            skip_fee_check,
            compute_unit_price,
            max_sign_attempts,
            send_interval,
            check_interval,
            use_rpc,
            skip_feature_verification,
        } => {
            process_write_buffer(
                rpc_client,
                config,
                program_location,
                *fee_payer_signer_index,
                *buffer_signer_index,
                *buffer_pubkey,
                *buffer_authority_signer_index,
                *max_len,
                *skip_fee_check,
                *compute_unit_price,
                *max_sign_attempts,
                *send_interval,
                *check_interval,
                *use_rpc,
                *skip_feature_verification,
            )
            .await
        }
        ProgramCliCommand::SetBufferAuthority {
            buffer_pubkey,
            buffer_authority_index,
            new_buffer_authority,
        } => {
            process_set_authority(
                &rpc_client,
                config,
                None,
                Some(*buffer_pubkey),
                *buffer_authority_index,
                Some(*new_buffer_authority),
                false,
                false,
                &BlockhashQuery::default(),
            )
            .await
        }
        ProgramCliCommand::SetUpgradeAuthority {
            program_pubkey,
            upgrade_authority_index,
            new_upgrade_authority,
            sign_only,
            dump_transaction_message,
            blockhash_query,
        } => {
            process_set_authority(
                &rpc_client,
                config,
                Some(*program_pubkey),
                None,
                *upgrade_authority_index,
                *new_upgrade_authority,
                *sign_only,
                *dump_transaction_message,
                blockhash_query,
            )
            .await
        }
        ProgramCliCommand::SetUpgradeAuthorityChecked {
            program_pubkey,
            upgrade_authority_index,
            new_upgrade_authority_index,
            sign_only,
            dump_transaction_message,
            blockhash_query,
        } => {
            process_set_authority_checked(
                &rpc_client,
                config,
                *program_pubkey,
                *upgrade_authority_index,
                *new_upgrade_authority_index,
                *sign_only,
                *dump_transaction_message,
                blockhash_query,
            )
            .await
        }
        ProgramCliCommand::Show {
            account_pubkey,
            authority_pubkey,
            get_programs,
            get_buffers,
            all,
            use_lamports_unit,
        } => {
            process_show(
                &rpc_client,
                config,
                *account_pubkey,
                *authority_pubkey,
                *get_programs,
                *get_buffers,
                *all,
                *use_lamports_unit,
            )
            .await
        }
        ProgramCliCommand::Dump {
            account_pubkey,
            output_location,
        } => process_dump(&rpc_client, config, *account_pubkey, output_location).await,
        ProgramCliCommand::Close {
            account_pubkey,
            recipient_pubkey,
            authority_index,
            use_lamports_unit,
            bypass_warning,
        } => {
            process_close(
                &rpc_client,
                config,
                *account_pubkey,
                *recipient_pubkey,
                *authority_index,
                *use_lamports_unit,
                *bypass_warning,
            )
            .await
        }
        ProgramCliCommand::ExtendProgram {
            program_pubkey,
            payer_signer_index,
            additional_bytes,
        } => {
            process_extend_program(
                &rpc_client,
                config,
                *program_pubkey,
                *payer_signer_index,
                *additional_bytes,
            )
            .await
        }
    }
}

fn get_default_program_keypair(program_location: &Option<String>) -> Result<Keypair, CliError> {
    let Some(program_location) = program_location else {
        return Err(CliError::BadParameter(
            "Keypair could not be found because program location was not provided. Either provide \
             a program location or use either one of --program-id <ADDRESS>, --program-id \
             <KEYPAIR_JSON>, or --generate-ephemeral-program-id"
                .to_string(),
        ));
    };
    let mut keypair_file = PathBuf::from(program_location);
    let Some(mut filename) = keypair_file.file_stem().map(|stem| stem.to_os_string()) else {
        return Err(CliError::BadParameter(
            "Invalid program location".to_string(),
        ));
    };
    filename.push("-keypair");
    keypair_file.set_file_name(filename);
    keypair_file.set_extension("json");

    read_keypair_file(&keypair_file).map_err(|err| {
        CliError::BadParameter(format!(
            "Program id keypair not found at {}: {err}. Use either one of --program-id <ADDRESS>, \
             --program-id <KEYPAIR_JSON>, or --generate-ephemeral-program-id",
            keypair_file.display()
        ))
    })
}

/// Deploy program using upgradeable loader. It also can process program upgrades
#[allow(clippy::too_many_arguments)]
async fn process_program_deploy(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_location: &Option<String>,
    fee_payer_signer_index: SignerIndex,
    program_signer_index: Option<SignerIndex>,
    program_pubkey: Option<Pubkey>,
    buffer_signer_index: Option<SignerIndex>,
    buffer_pubkey: Option<Pubkey>,
    upgrade_authority_signer_index: SignerIndex,
    is_final: bool,
    max_len: Option<usize>,
    skip_fee_check: bool,
    compute_unit_price: Option<u64>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    auto_extend: bool,
    use_rpc: bool,
    generate_ephemeral_program_id: bool,
    skip_feature_verification: bool,
) -> ProcessResult {
    let fee_payer_signer = config.signers[fee_payer_signer_index];
    let upgrade_authority_signer = config.signers[upgrade_authority_signer_index];

    let (buffer_words, buffer_mnemonic, buffer_keypair) = create_ephemeral_keypair()?;
    let (buffer_provided, buffer_signer, buffer_pubkey) = if let Some(i) = buffer_signer_index {
        (true, Some(config.signers[i]), config.signers[i].pubkey())
    } else if let Some(pubkey) = buffer_pubkey {
        (true, None, pubkey)
    } else {
        (
            false,
            Some(&buffer_keypair as &dyn Signer),
            buffer_keypair.pubkey(),
        )
    };

    let default_program_keypair;
    let (program_signer, program_pubkey) = if let Some(i) = program_signer_index {
        (Some(config.signers[i]), config.signers[i].pubkey())
    } else if let Some(program_pubkey) = program_pubkey {
        (None, program_pubkey)
    } else {
        default_program_keypair = if generate_ephemeral_program_id {
            Keypair::new()
        } else {
            get_default_program_keypair(program_location)?
        };
        (
            Some(&default_program_keypair as &dyn Signer),
            default_program_keypair.pubkey(),
        )
    };

    let do_initial_deploy = if let Some(account) = rpc_client
        .get_account_with_commitment(&program_pubkey, config.commitment)
        .await?
        .value
    {
        if account.owner != bpf_loader_upgradeable::id() {
            return Err(format!(
                "Account {program_pubkey} is not an upgradeable program or already in use"
            )
            .into());
        }

        if !account.executable {
            // Continue an initial deploy
            true
        } else if let Ok(UpgradeableLoaderState::Program {
            programdata_address,
        }) = account.state()
        {
            if let Some(account) = rpc_client
                .get_account_with_commitment(&programdata_address, config.commitment)
                .await?
                .value
            {
                if let Ok(UpgradeableLoaderState::ProgramData {
                    slot: _,
                    upgrade_authority_address: program_authority_pubkey,
                }) = account.state()
                {
                    if program_authority_pubkey.is_none() {
                        return Err(
                            format!("Program {program_pubkey} is no longer upgradeable").into()
                        );
                    }
                    if program_authority_pubkey != Some(upgrade_authority_signer.pubkey()) {
                        return Err(format!(
                            "Program's authority {:?} does not match authority provided {:?}",
                            program_authority_pubkey,
                            upgrade_authority_signer.pubkey(),
                        )
                        .into());
                    }
                    // Do upgrade
                    false
                } else {
                    return Err(format!(
                        "Program {program_pubkey} has been closed, use a new Program Id"
                    )
                    .into());
                }
            } else {
                return Err(format!(
                    "Program {program_pubkey} has been closed, use a new Program Id"
                )
                .into());
            }
        } else {
            return Err(format!("{program_pubkey} is not an upgradeable program").into());
        }
    } else {
        // do new deploy
        true
    };

    let feature_set = if skip_feature_verification {
        FeatureSet::all_enabled()
    } else {
        fetch_feature_set(&rpc_client).await?
    };

    let (program_data, program_len, buffer_program_data) =
        if let Some(program_location) = program_location {
            let program_data = read_and_verify_elf(program_location, feature_set)?;
            let program_len = program_data.len();

            let buffer_program_data = if buffer_provided {
                fetch_buffer_program_data(
                    &rpc_client,
                    config,
                    Some(program_len),
                    buffer_pubkey,
                    upgrade_authority_signer.pubkey(),
                )
                .await?
            } else {
                None
            };

            (program_data, program_len, buffer_program_data)
        } else if buffer_provided {
            let buffer_program_data = fetch_verified_buffer_program_data(
                &rpc_client,
                config,
                buffer_pubkey,
                upgrade_authority_signer.pubkey(),
                feature_set,
            )
            .await?;

            (vec![], buffer_program_data.len(), Some(buffer_program_data))
        } else {
            return Err("Program location required if buffer not supplied".into());
        };

    let program_data_max_len = if let Some(len) = max_len {
        if program_len > len {
            return Err(
                "Max length specified not large enough to accommodate desired program".into(),
            );
        }
        len
    } else {
        program_len
    };

    let min_rent_exempt_program_data_balance = rpc_client
        .get_minimum_balance_for_rent_exemption(UpgradeableLoaderState::size_of_programdata(
            program_data_max_len,
        ))
        .await?;

    if do_initial_deploy && program_signer.is_none() {
        return Err("Initial deployments require a keypair be provided for the program id".into());
    }
    if !buffer_provided {
        // always report ephemeral mnemonic, so that users always have a way to resume in case of
        // process crash
        report_ephemeral_mnemonic(buffer_words, buffer_mnemonic, &buffer_pubkey);
    }
    let result = if do_initial_deploy {
        do_process_program_deploy(
            rpc_client.clone(),
            config,
            &program_data,
            program_len,
            program_data_max_len,
            min_rent_exempt_program_data_balance,
            fee_payer_signer,
            &[program_signer.unwrap(), upgrade_authority_signer],
            buffer_signer,
            &buffer_pubkey,
            buffer_program_data,
            upgrade_authority_signer,
            skip_fee_check,
            compute_unit_price,
            max_sign_attempts,
            send_interval,
            check_interval,
            use_rpc,
        )
        .await
    } else {
        do_process_program_upgrade(
            rpc_client.clone(),
            config,
            &program_data,
            program_len,
            min_rent_exempt_program_data_balance,
            fee_payer_signer,
            &program_pubkey,
            upgrade_authority_signer,
            &buffer_pubkey,
            buffer_signer,
            buffer_program_data,
            skip_fee_check,
            compute_unit_price,
            max_sign_attempts,
            send_interval,
            check_interval,
            auto_extend,
            use_rpc,
        )
        .await
    };
    if result.is_ok() && is_final {
        process_set_authority(
            &rpc_client,
            config,
            Some(program_pubkey),
            None,
            Some(upgrade_authority_signer_index),
            None,
            false,
            false,
            &BlockhashQuery::default(),
        )
        .await?;
    }
    result
}

async fn fetch_verified_buffer_program_data(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    buffer_pubkey: Pubkey,
    buffer_authority: Pubkey,
    feature_set: FeatureSet,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let Some(buffer_program_data) =
        fetch_buffer_program_data(rpc_client, config, None, buffer_pubkey, buffer_authority)
            .await?
    else {
        return Err(format!("Buffer account {buffer_pubkey} not found").into());
    };

    verify_elf(&buffer_program_data, feature_set).map_err(|err| {
        format!("Buffer account {buffer_pubkey} has invalid program data: {err:?}")
    })?;

    Ok(buffer_program_data)
}

async fn fetch_buffer_program_data(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    min_program_len: Option<usize>,
    buffer_pubkey: Pubkey,
    buffer_authority: Pubkey,
) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
    let Some(mut account) = rpc_client
        .get_account_with_commitment(&buffer_pubkey, config.commitment)
        .await?
        .value
    else {
        return Ok(None);
    };

    if !bpf_loader_upgradeable::check_id(&account.owner) {
        return Err(format!(
            "Buffer account {buffer_pubkey} is not owned by the BPF Upgradeable Loader",
        )
        .into());
    }

    if let Ok(UpgradeableLoaderState::Buffer { authority_address }) = account.state() {
        if authority_address.is_none() {
            return Err(format!("Buffer {buffer_pubkey} is immutable").into());
        }
        if authority_address != Some(buffer_authority) {
            return Err(format!(
                "Buffer's authority {authority_address:?} does not match authority provided \
                 {buffer_authority}"
            )
            .into());
        }
    } else {
        return Err(format!("{buffer_pubkey} is not an upgradeable loader buffer account").into());
    }

    if let Some(min_program_len) = min_program_len {
        let min_buffer_data_len = UpgradeableLoaderState::size_of_buffer(min_program_len);
        if account.data.len() < min_buffer_data_len {
            return Err(format!(
                "Buffer account data size ({}) is smaller than the minimum size ({})",
                account.data.len(),
                min_buffer_data_len
            )
            .into());
        }
    }

    let buffer_program_data = account
        .data
        .split_off(UpgradeableLoaderState::size_of_buffer_metadata());

    Ok(Some(buffer_program_data))
}

/// Upgrade existing program using upgradeable loader
#[allow(clippy::too_many_arguments)]
async fn process_program_upgrade(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    fee_payer_signer_index: SignerIndex,
    program_id: Pubkey,
    buffer_pubkey: Pubkey,
    upgrade_authority_signer_index: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    skip_feature_verification: bool,
) -> ProcessResult {
    let fee_payer_signer = config.signers[fee_payer_signer_index];
    let upgrade_authority_signer = config.signers[upgrade_authority_signer_index];

    let blockhash = blockhash_query
        .get_blockhash(&rpc_client, config.commitment)
        .await?;
    let message = MessageBuilder::new(vec![loader_v3_instruction::upgrade(
        &program_id,
        &buffer_pubkey,
        &upgrade_authority_signer.pubkey(),
        &fee_payer_signer.pubkey(),
    )])
    .with_blockhash(blockhash)
    .build(&fee_payer_signer.pubkey());

    let signers = &[fee_payer_signer, upgrade_authority_signer];
    let tx = message_into_signed_transaction(message, signers, blockhash, sign_only)?;
    if sign_only {
        return_signers_with_config(
            &tx,
            &config.output_format,
            &ReturnSignersConfig {
                dump_transaction_message,
            },
        )
    } else {
        let feature_set = if skip_feature_verification {
            FeatureSet::all_enabled()
        } else {
            fetch_feature_set(&rpc_client).await?
        };

        fetch_verified_buffer_program_data(
            &rpc_client,
            config,
            buffer_pubkey,
            upgrade_authority_signer.pubkey(),
            feature_set,
        )
        .await?;

        let fee = rpc_client
            .get_fee_for_versioned_message(&tx.message)
            .await?;
        check_account_for_spend_and_fee_with_commitment(
            &rpc_client,
            &fee_payer_signer.pubkey(),
            0,
            fee,
            config.commitment,
        )
        .await?;
        let final_tx_sig = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await
            .map_err(|e| format!("Upgrading program failed: {e}"))?;
        let program_id = CliProgramId {
            program_id: program_id.to_string(),
            signature: Some(final_tx_sig.to_string()),
        };
        Ok(config.output_format.formatted_string(&program_id))
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_write_buffer(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_location: &str,
    fee_payer_signer_index: SignerIndex,
    buffer_signer_index: Option<SignerIndex>,
    buffer_pubkey: Option<Pubkey>,
    buffer_authority_signer_index: SignerIndex,
    max_len: Option<usize>,
    skip_fee_check: bool,
    compute_unit_price: Option<u64>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    use_rpc: bool,
    skip_feature_verification: bool,
) -> ProcessResult {
    let fee_payer_signer = config.signers[fee_payer_signer_index];
    let buffer_authority = config.signers[buffer_authority_signer_index];

    let feature_set = if skip_feature_verification {
        FeatureSet::all_enabled()
    } else {
        fetch_feature_set(&rpc_client).await?
    };

    let program_data = read_and_verify_elf(program_location, feature_set)?;
    let program_len = program_data.len();

    // Create ephemeral keypair to use for Buffer account, if not provided
    let (words, mnemonic, buffer_keypair) = create_ephemeral_keypair()?;
    let (buffer_signer, buffer_pubkey) = if let Some(i) = buffer_signer_index {
        (Some(config.signers[i]), config.signers[i].pubkey())
    } else if let Some(pubkey) = buffer_pubkey {
        (None, pubkey)
    } else {
        (
            Some(&buffer_keypair as &dyn Signer),
            buffer_keypair.pubkey(),
        )
    };

    let buffer_program_data = fetch_buffer_program_data(
        &rpc_client,
        config,
        Some(program_len),
        buffer_pubkey,
        buffer_authority.pubkey(),
    )
    .await?;

    let buffer_data_max_len = if let Some(len) = max_len {
        len
    } else {
        program_data.len()
    };
    let min_rent_exempt_program_buffer_balance = rpc_client
        .get_minimum_balance_for_rent_exemption(UpgradeableLoaderState::size_of_buffer(
            buffer_data_max_len,
        ))
        .await?;

    let result = do_process_write_buffer(
        rpc_client,
        config,
        &program_data,
        program_data.len(),
        min_rent_exempt_program_buffer_balance,
        fee_payer_signer,
        buffer_signer,
        &buffer_pubkey,
        buffer_program_data,
        buffer_authority,
        skip_fee_check,
        compute_unit_price,
        max_sign_attempts,
        send_interval,
        check_interval,
        use_rpc,
    )
    .await;
    if result.is_err() && buffer_signer_index.is_none() && buffer_signer.is_some() {
        report_ephemeral_mnemonic(words, mnemonic, &buffer_pubkey);
    }
    result
}

async fn process_set_authority(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    program_pubkey: Option<Pubkey>,
    buffer_pubkey: Option<Pubkey>,
    authority: Option<SignerIndex>,
    new_authority: Option<Pubkey>,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
) -> ProcessResult {
    let authority_signer = if let Some(index) = authority {
        config.signers[index]
    } else {
        return Err("Set authority requires the current authority".into());
    };

    trace!("Set a new authority");
    let blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    let message = if let Some(ref pubkey) = program_pubkey {
        MessageBuilder::new(vec![loader_v3_instruction::set_upgrade_authority(
            pubkey,
            &authority_signer.pubkey(),
            new_authority.as_ref(),
        )])
        .build(&config.signers[0].pubkey())
    } else if let Some(pubkey) = buffer_pubkey {
        if let Some(ref new_authority) = new_authority {
            MessageBuilder::new(vec![loader_v3_instruction::set_buffer_authority(
                &pubkey,
                &authority_signer.pubkey(),
                new_authority,
            )])
            .build(&config.signers[0].pubkey())
        } else {
            return Err("Buffer authority cannot be None".into());
        }
    } else {
        return Err("Program or Buffer not provided".into());
    };

    let signers = &[config.signers[0], authority_signer];

    let tx = message_into_signed_transaction(message, signers, blockhash, sign_only)?;
    if sign_only {
        return_signers_with_config(
            &tx,
            &config.output_format,
            &ReturnSignersConfig {
                dump_transaction_message,
            },
        )
    } else {
        rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await
            .map_err(|e| format!("Setting authority failed: {e}"))?;

        let authority = CliProgramAuthority {
            authority: new_authority
                .map(|pubkey| pubkey.to_string())
                .unwrap_or_else(|| "none".to_string()),
            account_type: if program_pubkey.is_some() {
                CliProgramAccountType::Program
            } else {
                CliProgramAccountType::Buffer
            },
        };
        Ok(config.output_format.formatted_string(&authority))
    }
}

async fn process_set_authority_checked(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    program_pubkey: Pubkey,
    authority_index: SignerIndex,
    new_authority_index: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
) -> ProcessResult {
    let authority_signer = config.signers[authority_index];
    let new_authority_signer = config.signers[new_authority_index];

    trace!("Set a new (checked) authority");
    let blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    let message = MessageBuilder::new(vec![loader_v3_instruction::set_upgrade_authority_checked(
        &program_pubkey,
        &authority_signer.pubkey(),
        &new_authority_signer.pubkey(),
    )])
    .build(&config.signers[0].pubkey());

    let signers = &[config.signers[0], authority_signer, new_authority_signer];
    let tx = message_into_signed_transaction(message, signers, blockhash, sign_only)?;
    if sign_only {
        return_signers_with_config(
            &tx,
            &config.output_format,
            &ReturnSignersConfig {
                dump_transaction_message,
            },
        )
    } else {
        rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await
            .map_err(|e| format!("Setting authority failed: {e}"))?;

        let authority = CliProgramAuthority {
            authority: new_authority_signer.pubkey().to_string(),
            account_type: CliProgramAccountType::Program,
        };
        Ok(config.output_format.formatted_string(&authority))
    }
}

const ACCOUNT_TYPE_SIZE: usize = 4;
const SLOT_SIZE: usize = size_of::<u64>();
const OPTION_SIZE: usize = 1;
const PUBKEY_LEN: usize = 32;

fn ui_account_payload_len(ui_account: &UiAccount, metadata_len: usize) -> usize {
    ui_account
        .space
        .and_then(|space| usize::try_from(space).ok())
        .unwrap_or_default()
        .saturating_sub(metadata_len)
}

async fn get_buffers(
    rpc_client: &RpcClient,
    authority_pubkey: Option<Pubkey>,
    use_lamports_unit: bool,
) -> Result<CliUpgradeableBuffers, Box<dyn std::error::Error>> {
    let mut filters = vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
        0,
        &[1, 0, 0, 0],
    ))];
    if let Some(authority_pubkey) = authority_pubkey {
        filters.push(RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
            ACCOUNT_TYPE_SIZE,
            &[1],
        )));
        filters.push(RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
            ACCOUNT_TYPE_SIZE + OPTION_SIZE,
            authority_pubkey.as_ref(),
        )));
    }

    let results = get_accounts_with_filter(
        rpc_client,
        filters,
        ACCOUNT_TYPE_SIZE + OPTION_SIZE + PUBKEY_LEN,
    )
    .await?;

    let mut buffers = vec![];
    for (address, ui_account) in results.iter() {
        let account = ui_account.to_account().expect(
            "It should be impossible at this point for the account data not to be decodable. \
             Ensure that the account was fetched using a binary encoding.",
        );
        if let Ok(UpgradeableLoaderState::Buffer { authority_address }) = account.state() {
            buffers.push(CliUpgradeableBuffer {
                address: address.to_string(),
                authority: authority_address
                    .map(|pubkey| pubkey.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                data_len: ui_account_payload_len(
                    ui_account,
                    UpgradeableLoaderState::size_of_buffer_metadata(),
                ),
                lamports: account.lamports,
                use_lamports_unit,
            });
        } else {
            return Err(format!("Error parsing Buffer account {address}").into());
        }
    }
    Ok(CliUpgradeableBuffers {
        buffers,
        use_lamports_unit,
    })
}

async fn get_programs(
    rpc_client: &RpcClient,
    authority_pubkey: Option<Pubkey>,
    use_lamports_unit: bool,
) -> Result<CliUpgradeablePrograms, Box<dyn std::error::Error>> {
    let mut filters = vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
        0,
        &[3, 0, 0, 0],
    ))];
    if let Some(authority_pubkey) = authority_pubkey {
        filters.push(RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
            ACCOUNT_TYPE_SIZE + SLOT_SIZE,
            &[1],
        )));
        filters.push(RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
            ACCOUNT_TYPE_SIZE + SLOT_SIZE + OPTION_SIZE,
            authority_pubkey.as_ref(),
        )));
    }

    let results = get_accounts_with_filter(
        rpc_client,
        filters,
        ACCOUNT_TYPE_SIZE + SLOT_SIZE + OPTION_SIZE + PUBKEY_LEN,
    )
    .await?;

    let mut programs = vec![];
    for (programdata_address, programdata_ui_account) in results.iter() {
        let programdata_account = programdata_ui_account.to_account().expect(
            "It should be impossible at this point for the account data not to be decodable. \
             Ensure that the account was fetched using a binary encoding.",
        );
        if let Ok(UpgradeableLoaderState::ProgramData {
            slot,
            upgrade_authority_address,
        }) = programdata_account.state()
        {
            let mut bytes = vec![2, 0, 0, 0];
            bytes.extend_from_slice(programdata_address.as_ref());
            let filters = vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, &bytes))];

            let results = get_accounts_with_filter(rpc_client, filters, 0).await?;
            if results.len() != 1 {
                return Err(format!(
                    "Error: More than one Program associated with ProgramData account \
                     {programdata_address}"
                )
                .into());
            }
            programs.push(CliUpgradeableProgram {
                program_id: results[0].0.to_string(),
                owner: programdata_account.owner.to_string(),
                programdata_address: programdata_address.to_string(),
                authority: upgrade_authority_address
                    .map(|pubkey| pubkey.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                last_deploy_slot: slot,
                data_len: ui_account_payload_len(
                    programdata_ui_account,
                    UpgradeableLoaderState::size_of_programdata_metadata(),
                ),
                lamports: programdata_account.lamports,
                use_lamports_unit,
            });
        } else {
            return Err(format!("Error parsing ProgramData account {programdata_address}").into());
        }
    }
    Ok(CliUpgradeablePrograms {
        programs,
        use_lamports_unit,
    })
}

async fn get_accounts_with_filter(
    rpc_client: &RpcClient,
    filters: Vec<RpcFilterType>,
    length: usize,
) -> Result<Vec<(Pubkey, UiAccount)>, Box<dyn std::error::Error>> {
    let results = rpc_client
        .get_program_ui_accounts_with_config(
            &bpf_loader_upgradeable::id(),
            RpcProgramAccountsConfig {
                filters: Some(filters),
                account_config: RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64),
                    data_slice: Some(UiDataSliceConfig { offset: 0, length }),
                    ..RpcAccountInfoConfig::default()
                },
                ..RpcProgramAccountsConfig::default()
            },
        )
        .await?;
    Ok(results)
}

async fn process_show(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    account_pubkey: Option<Pubkey>,
    authority_pubkey: Pubkey,
    programs: bool,
    buffers: bool,
    all: bool,
    use_lamports_unit: bool,
) -> ProcessResult {
    if let Some(account_pubkey) = account_pubkey {
        if let Some(account) = rpc_client
            .get_account_with_commitment(&account_pubkey, config.commitment)
            .await?
            .value
        {
            if account.owner == bpf_loader::id() || account.owner == bpf_loader_deprecated::id() {
                Ok(config.output_format.formatted_string(&CliProgram {
                    program_id: account_pubkey.to_string(),
                    owner: account.owner.to_string(),
                    data_len: account.data.len(),
                }))
            } else if account.owner == bpf_loader_upgradeable::id() {
                if let Ok(UpgradeableLoaderState::Program {
                    programdata_address,
                }) = account.state()
                {
                    if let Some(programdata_account) = rpc_client
                        .get_account_with_commitment(&programdata_address, config.commitment)
                        .await?
                        .value
                    {
                        if let Ok(UpgradeableLoaderState::ProgramData {
                            upgrade_authority_address,
                            slot,
                        }) = programdata_account.state()
                        {
                            Ok(config
                                .output_format
                                .formatted_string(&CliUpgradeableProgram {
                                    program_id: account_pubkey.to_string(),
                                    owner: account.owner.to_string(),
                                    programdata_address: programdata_address.to_string(),
                                    authority: upgrade_authority_address
                                        .map(|pubkey| pubkey.to_string())
                                        .unwrap_or_else(|| "none".to_string()),
                                    last_deploy_slot: slot,
                                    data_len: programdata_account.data.len().saturating_sub(
                                        UpgradeableLoaderState::size_of_programdata_metadata(),
                                    ),
                                    lamports: programdata_account.lamports,
                                    use_lamports_unit,
                                }))
                        } else {
                            Err(format!("Program {account_pubkey} has been closed").into())
                        }
                    } else {
                        Err(format!("Program {account_pubkey} has been closed").into())
                    }
                } else if let Ok(UpgradeableLoaderState::Buffer { authority_address }) =
                    account.state()
                {
                    Ok(config
                        .output_format
                        .formatted_string(&CliUpgradeableBuffer {
                            address: account_pubkey.to_string(),
                            authority: authority_address
                                .map(|pubkey| pubkey.to_string())
                                .unwrap_or_else(|| "none".to_string()),
                            data_len: account
                                .data
                                .len()
                                .saturating_sub(UpgradeableLoaderState::size_of_buffer_metadata()),
                            lamports: account.lamports,
                            use_lamports_unit,
                        }))
                } else {
                    Err(format!(
                        "{account_pubkey} is not an upgradeable loader Buffer or Program account"
                    )
                    .into())
                }
            } else {
                Err(format!("{account_pubkey} is not an SBF program").into())
            }
        } else {
            Err(format!("Unable to find the account {account_pubkey}").into())
        }
    } else if programs {
        let authority_pubkey = if all { None } else { Some(authority_pubkey) };
        let programs = get_programs(rpc_client, authority_pubkey, use_lamports_unit).await?;
        Ok(config.output_format.formatted_string(&programs))
    } else if buffers {
        let authority_pubkey = if all { None } else { Some(authority_pubkey) };
        let buffers = get_buffers(rpc_client, authority_pubkey, use_lamports_unit).await?;
        Ok(config.output_format.formatted_string(&buffers))
    } else {
        Err("Invalid parameters".to_string().into())
    }
}

async fn process_dump(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    account_pubkey: Option<Pubkey>,
    output_location: &str,
) -> ProcessResult {
    if let Some(account_pubkey) = account_pubkey {
        if let Some(account) = rpc_client
            .get_account_with_commitment(&account_pubkey, config.commitment)
            .await?
            .value
        {
            if account.owner == bpf_loader::id() || account.owner == bpf_loader_deprecated::id() {
                let mut f = File::create(output_location)?;
                f.write_all(&account.data)?;
                Ok(format!("Wrote program to {output_location}"))
            } else if account.owner == bpf_loader_upgradeable::id() {
                if let Ok(UpgradeableLoaderState::Program {
                    programdata_address,
                }) = account.state()
                {
                    if let Some(programdata_account) = rpc_client
                        .get_account_with_commitment(&programdata_address, config.commitment)
                        .await?
                        .value
                    {
                        if let Ok(UpgradeableLoaderState::ProgramData { .. }) =
                            programdata_account.state()
                        {
                            let offset = UpgradeableLoaderState::size_of_programdata_metadata();
                            let program_data = &programdata_account.data[offset..];
                            let mut f = File::create(output_location)?;
                            f.write_all(program_data)?;
                            Ok(format!("Wrote program to {output_location}"))
                        } else {
                            Err(format!("Program {account_pubkey} has been closed").into())
                        }
                    } else {
                        Err(format!("Program {account_pubkey} has been closed").into())
                    }
                } else if let Ok(UpgradeableLoaderState::Buffer { .. }) = account.state() {
                    let offset = UpgradeableLoaderState::size_of_buffer_metadata();
                    let program_data = &account.data[offset..];
                    let mut f = File::create(output_location)?;
                    f.write_all(program_data)?;
                    Ok(format!("Wrote program to {output_location}"))
                } else {
                    Err(format!(
                        "{account_pubkey} is not an upgradeable loader buffer or program account"
                    )
                    .into())
                }
            } else {
                Err(format!("{account_pubkey} is not an SBF program").into())
            }
        } else {
            Err(format!("Unable to find the account {account_pubkey}").into())
        }
    } else {
        Err("No account specified".into())
    }
}

async fn close(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    account_pubkey: &Pubkey,
    recipient_pubkey: &Pubkey,
    authority_signer: &dyn Signer,
    program_pubkey: Option<&Pubkey>,
) -> Result<(), Box<dyn std::error::Error>> {
    let blockhash = rpc_client.get_latest_blockhash().await?;

    let message = MessageBuilder::new(vec![loader_v3_instruction::close_any(
        account_pubkey,
        recipient_pubkey,
        Some(&authority_signer.pubkey()),
        program_pubkey,
    )])
    .build(&config.signers[0].pubkey());

    let tx = message_into_signed_transaction(
        message,
        &[config.signers[0], authority_signer],
        blockhash,
        false,
    )?;
    let result = rpc_client
        .send_and_confirm_transaction_with_spinner_and_config(
            &tx,
            config.commitment,
            config.send_transaction_config,
        )
        .await;
    if let Err(err) = result {
        if let ClientErrorKind::TransactionError(TransactionError::InstructionError(
            _,
            InstructionError::InvalidInstructionData,
        )) = err.kind()
        {
            return Err("Closing a buffer account is not supported by the cluster".into());
        } else if let ClientErrorKind::TransactionError(TransactionError::InstructionError(
            _,
            InstructionError::InvalidArgument,
        )) = err.kind()
        {
            return Err("Closing a program account is not supported by the cluster".into());
        } else {
            return Err(format!("Close failed: {err}").into());
        }
    }
    Ok(())
}

async fn process_close(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    account_pubkey: Option<Pubkey>,
    recipient_pubkey: Pubkey,
    authority_index: SignerIndex,
    use_lamports_unit: bool,
    bypass_warning: bool,
) -> ProcessResult {
    let authority_signer = config.signers[authority_index];

    if let Some(account_pubkey) = account_pubkey {
        if let Some(account) = rpc_client
            .get_account_with_commitment(&account_pubkey, config.commitment)
            .await?
            .value
        {
            match account.state() {
                Ok(UpgradeableLoaderState::Buffer { authority_address }) => {
                    if authority_address != Some(authority_signer.pubkey()) {
                        return Err(format!(
                            "Buffer account authority {:?} does not match {:?}",
                            authority_address,
                            Some(authority_signer.pubkey())
                        )
                        .into());
                    } else {
                        close(
                            rpc_client,
                            config,
                            &account_pubkey,
                            &recipient_pubkey,
                            authority_signer,
                            None,
                        )
                        .await?;
                    }
                    Ok(config
                        .output_format
                        .formatted_string(&CliUpgradeableBuffers {
                            buffers: vec![CliUpgradeableBuffer {
                                address: account_pubkey.to_string(),
                                authority: authority_address
                                    .map(|pubkey| pubkey.to_string())
                                    .unwrap_or_else(|| "none".to_string()),
                                data_len: 0,
                                lamports: account.lamports,
                                use_lamports_unit,
                            }],
                            use_lamports_unit,
                        }))
                }
                Ok(UpgradeableLoaderState::Program {
                    programdata_address: programdata_pubkey,
                }) => {
                    if let Some(account) = rpc_client
                        .get_account_with_commitment(&programdata_pubkey, config.commitment)
                        .await?
                        .value
                    {
                        if let Ok(UpgradeableLoaderState::ProgramData {
                            slot: _,
                            upgrade_authority_address: authority_pubkey,
                        }) = account.state()
                        {
                            if authority_pubkey != Some(authority_signer.pubkey()) {
                                Err(format!(
                                    "Program authority {:?} does not match {:?}",
                                    authority_pubkey,
                                    Some(authority_signer.pubkey())
                                )
                                .into())
                            } else {
                                if !bypass_warning {
                                    return Err(String::from(CLOSE_PROGRAM_WARNING).into());
                                }
                                close(
                                    rpc_client,
                                    config,
                                    &programdata_pubkey,
                                    &recipient_pubkey,
                                    authority_signer,
                                    Some(&account_pubkey),
                                )
                                .await?;
                                Ok(config.output_format.formatted_string(
                                    &CliUpgradeableProgramClosed {
                                        program_id: account_pubkey.to_string(),
                                        lamports: account.lamports,
                                        use_lamports_unit,
                                    },
                                ))
                            }
                        } else {
                            Err(format!("Program {account_pubkey} has been closed").into())
                        }
                    } else {
                        Err(format!("Program {account_pubkey} has been closed").into())
                    }
                }
                _ => Err(format!("{account_pubkey} is not a Program or Buffer account").into()),
            }
        } else {
            Err(format!("Unable to find the account {account_pubkey}").into())
        }
    } else {
        let buffers = get_buffers(
            rpc_client,
            Some(authority_signer.pubkey()),
            use_lamports_unit,
        )
        .await?;

        let mut closed = vec![];
        for buffer in buffers.buffers.iter() {
            match close(
                rpc_client,
                config,
                &Pubkey::from_str(&buffer.address)?,
                &recipient_pubkey,
                authority_signer,
                None,
            )
            .await
            {
                Ok(()) => {
                    closed.push(buffer.clone());
                }
                Err(err) => {
                    eprintln!("Failed to close buffer {}: {}", buffer.address, err);
                }
            }
        }

        Ok(config
            .output_format
            .formatted_string(&CliUpgradeableBuffers {
                buffers: closed,
                use_lamports_unit,
            }))
    }
}

async fn process_extend_program(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    program_pubkey: Pubkey,
    payer_signer_index: SignerIndex,
    additional_bytes: u32,
) -> ProcessResult {
    let fee_payer_pubkey = config.signers[0].pubkey();
    let payer_signer = config.signers[payer_signer_index];
    let payer_pubkey = payer_signer.pubkey();

    if additional_bytes == 0 {
        return Err("Additional bytes must be greater than zero".into());
    }

    if fetch_feature_set(rpc_client)
        .await?
        .snapshot()
        .loader_v3_remove_extend_program
    {
        return Err(
            "ExtendProgram has been disabled by SIMD-0685. Use `solana program upgrade`, which \
             resizes the program data account automatically"
                .into(),
        );
    }

    let program_account = match rpc_client
        .get_account_with_commitment(&program_pubkey, config.commitment)
        .await?
        .value
    {
        Some(program_account) => Ok(program_account),
        None => Err(format!("Unable to find program {program_pubkey}")),
    }?;

    if !bpf_loader_upgradeable::check_id(&program_account.owner) {
        return Err(format!("Account {program_pubkey} is not an upgradeable program").into());
    }

    let programdata_pubkey = match program_account.state() {
        Ok(UpgradeableLoaderState::Program {
            programdata_address: programdata_pubkey,
        }) => Ok(programdata_pubkey),
        _ => Err(format!(
            "Account {program_pubkey} is not an upgradeable program"
        )),
    }?;

    let programdata_account = match rpc_client
        .get_account_with_commitment(&programdata_pubkey, config.commitment)
        .await?
        .value
    {
        Some(programdata_account) => Ok(programdata_account),
        None => Err(format!("Program {program_pubkey} is closed")),
    }?;

    let upgrade_authority_address = match programdata_account.state() {
        Ok(UpgradeableLoaderState::ProgramData {
            slot: _,
            upgrade_authority_address,
        }) => Ok(upgrade_authority_address),
        _ => Err(format!("Program {program_pubkey} is closed")),
    }?;

    upgrade_authority_address
        .ok_or_else(|| format!("Program {program_pubkey} is not upgradeable"))?;

    let blockhash = rpc_client.get_latest_blockhash().await?;

    // SIMD-0431: Minimum Extend Program Size
    //
    // All extensions must be >= 10 KiB in additional_bytes, unless
    // MAX_PERMITTED_DATA_LENGTH - current_len < 10 KiB. In that case,
    // additional_bytes must be equal to the remaining free space.
    let current_len = programdata_account.data.len();
    let headroom = (MAX_PERMITTED_DATA_LENGTH as usize).saturating_sub(current_len);
    if additional_bytes < MINIMUM_EXTEND_PROGRAM_BYTES && (additional_bytes as usize) != headroom {
        let err_msg = if (headroom as u32) < MINIMUM_EXTEND_PROGRAM_BYTES {
            format!(
                "Program is {headroom} bytes from maximum size, but {additional_bytes} were \
                 requested. Please re-run the command with {headroom} additional bytes."
            )
        } else {
            format!(
                "ExtendProgram requires a minimum of {MINIMUM_EXTEND_PROGRAM_BYTES} additional \
                 bytes or to extend to maximum size, but only {additional_bytes} were requested"
            )
        };
        return Err(err_msg.into());
    }

    let instruction = loader_v3_instruction::extend_program(
        &program_pubkey,
        Some(&payer_pubkey),
        additional_bytes,
    );
    let message = MessageBuilder::new(vec![instruction]).build(&fee_payer_pubkey);

    let tx = message_into_signed_transaction(
        message,
        &[config.signers[0], payer_signer],
        blockhash,
        false,
    )?;
    let result = rpc_client
        .send_and_confirm_transaction_with_spinner_and_config(
            &tx,
            config.commitment,
            config.send_transaction_config,
        )
        .await;
    if let Err(err) = result {
        if let ClientErrorKind::TransactionError(TransactionError::InstructionError(
            _,
            InstructionError::InvalidInstructionData,
        )) = err.kind()
        {
            return Err("Extending a program is not supported by the cluster".into());
        } else {
            return Err(format!("Extend program failed: {err}").into());
        }
    }

    Ok(config
        .output_format
        .formatted_string(&CliUpgradeableProgramExtended {
            program_id: program_pubkey.to_string(),
            additional_bytes,
        }))
}

/// Write data bytes the loader accepts per instruction without SIMD-0648:
/// PACKET_DATA_SIZE minus the tag, offset and length prefix.
const MAX_WRITE_BYTES: usize = PACKET_DATA_SIZE - 16;

/// Builds write messages for the parts of `program_data` that differ from the buffer.
#[allow(clippy::too_many_arguments)]
fn build_write_messages(
    unbound_loader_v3_instruction_data: bool,
    program_data: &[u8],
    buffer_program_data: &[u8],
    buffer_pubkey: &Pubkey,
    buffer_authority: &Pubkey,
    fee_payer: &Pubkey,
    blockhash: Hash,
    compute_unit_config: &ComputeUnitConfig,
) -> Vec<VersionedMessage> {
    let create_msg = |writes: &[(u32, &[u8])]| {
        let instructions = writes
            .iter()
            .map(|(offset, bytes)| {
                loader_v3_instruction::write(
                    buffer_pubkey,
                    buffer_authority,
                    *offset,
                    bytes.to_vec(),
                )
            })
            .collect();
        MessageBuilder::new(instructions)
            .with_compute_unit_config(compute_unit_config)
            .with_blockhash(blockhash)
            .build(fee_payer)
    };

    // Without SIMD-0648 each write is capped, so pack as many as fit and split the room evenly.
    let writes_per_message = if unbound_loader_v3_instruction_data {
        1
    } else {
        calculate_max_chunk_size(create_msg(&[(0, &[])])).div_ceil(MAX_WRITE_BYTES)
    };
    let chunk_size = calculate_max_chunk_size(create_msg(&vec![(0, &[][..]); writes_per_message]))
        .checked_div(writes_per_message)
        .unwrap();

    let writes = program_data
        .chunks(chunk_size)
        .zip(0usize..)
        .filter_map(|(chunk, i)| {
            let offset = i.saturating_mul(chunk_size);
            (buffer_program_data.get(offset..offset.saturating_add(chunk.len())) != Some(chunk))
                .then_some((offset as u32, chunk))
        })
        .collect::<Vec<_>>();
    writes.chunks(writes_per_message).map(create_msg).collect()
}

/// Falls back to bounded writes if the feature account can't be fetched, which is
/// valid whether or not the feature is active.
async fn is_unbound_loader_v3_instruction_data_active(rpc_client: &RpcClient) -> bool {
    get_feature_is_active(
        rpc_client,
        &agave_feature_set::unbound_loader_v3_instruction_data::id(),
    )
    .await
    .unwrap_or(false)
}

pub fn calculate_max_chunk_size(baseline_msg: VersionedMessage) -> usize {
    // Reserve one byte for growth of the instruction data length encoding.
    let size_limit = MAX_V1_TRANSACTION_SIZE - 1;
    let tx_size = wincode::serialized_size(&VersionedTransaction {
        signatures: vec![
            Signature::default();
            baseline_msg.header().num_required_signatures as usize
        ],
        message: baseline_msg,
    })
    .unwrap() as usize;
    size_limit.saturating_sub(tx_size)
}

#[allow(clippy::too_many_arguments)]
async fn do_process_program_deploy(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_data: &[u8], // can be empty, hence we have program_len
    program_len: usize,
    program_data_max_len: usize,
    min_rent_exempt_program_data_balance: u64,
    fee_payer_signer: &dyn Signer,
    program_signers: &[&dyn Signer],
    buffer_signer: Option<&dyn Signer>,
    buffer_pubkey: &Pubkey,
    buffer_program_data: Option<Vec<u8>>,
    buffer_authority_signer: &dyn Signer,
    skip_fee_check: bool,
    compute_unit_price: Option<u64>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    use_rpc: bool,
) -> ProcessResult {
    let blockhash = rpc_client.get_latest_blockhash().await?;
    let compute_unit_limit = ComputeUnitLimit::Simulated;

    let (initial_instructions, balance_needed, buffer_program_data) =
        if let Some(buffer_program_data) = buffer_program_data {
            (vec![], 0, buffer_program_data)
        } else {
            (
                loader_v3_instruction::create_buffer(
                    &fee_payer_signer.pubkey(),
                    buffer_pubkey,
                    &buffer_authority_signer.pubkey(),
                    min_rent_exempt_program_data_balance,
                    program_len,
                )?,
                min_rent_exempt_program_data_balance,
                vec![0; program_len],
            )
        };

    let initial_message = if !initial_instructions.is_empty() {
        Some(
            MessageBuilder::new(initial_instructions)
                .with_compute_unit_config(&ComputeUnitConfig {
                    compute_unit_price,
                    compute_unit_limit,
                })
                .with_blockhash(blockhash)
                .build(&fee_payer_signer.pubkey()),
        )
    } else {
        None
    };

    let write_messages = build_write_messages(
        is_unbound_loader_v3_instruction_data_active(&rpc_client).await,
        program_data,
        &buffer_program_data,
        buffer_pubkey,
        &buffer_authority_signer.pubkey(),
        &fee_payer_signer.pubkey(),
        blockhash,
        &ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        },
    );

    // Create and add final message
    let final_message = {
        #[allow(deprecated)]
        let instructions = MessageBuilder::new(loader_v3_instruction::deploy_with_max_program_len(
            &fee_payer_signer.pubkey(),
            &program_signers[0].pubkey(),
            buffer_pubkey,
            &program_signers[1].pubkey(),
            rpc_client
                .get_minimum_balance_for_rent_exemption(UpgradeableLoaderState::size_of_program())
                .await?,
            program_data_max_len,
        )?)
        .with_compute_unit_config(&ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        });

        Some(
            instructions
                .with_blockhash(blockhash)
                .build(&fee_payer_signer.pubkey()),
        )
    };

    if !skip_fee_check {
        check_payer(
            &rpc_client,
            config,
            fee_payer_signer.pubkey(),
            balance_needed,
            &initial_message,
            &write_messages,
            &final_message,
        )
        .await?;
    }

    let final_tx_sig = send_deploy_messages(
        rpc_client,
        config,
        initial_message,
        write_messages,
        final_message,
        fee_payer_signer,
        buffer_signer,
        Some(buffer_authority_signer),
        Some(program_signers),
        max_sign_attempts,
        send_interval,
        check_interval,
        use_rpc,
        &compute_unit_limit,
        compute_unit_price,
    )
    .await?;

    let program_id = CliProgramId {
        program_id: program_signers[0].pubkey().to_string(),
        signature: final_tx_sig.as_ref().map(ToString::to_string),
    };
    Ok(config.output_format.formatted_string(&program_id))
}

#[allow(clippy::too_many_arguments)]
async fn do_process_write_buffer(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_data: &[u8], // can be empty, hence we have program_len
    program_len: usize,
    min_rent_exempt_program_buffer_balance: u64,
    fee_payer_signer: &dyn Signer,
    buffer_signer: Option<&dyn Signer>,
    buffer_pubkey: &Pubkey,
    buffer_program_data: Option<Vec<u8>>,
    buffer_authority_signer: &dyn Signer,
    skip_fee_check: bool,
    compute_unit_price: Option<u64>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    use_rpc: bool,
) -> ProcessResult {
    let blockhash = rpc_client.get_latest_blockhash().await?;
    let compute_unit_limit = ComputeUnitLimit::Simulated;

    let (initial_instructions, balance_needed, buffer_program_data) =
        if let Some(buffer_program_data) = buffer_program_data {
            (vec![], 0, buffer_program_data)
        } else {
            (
                loader_v3_instruction::create_buffer(
                    &fee_payer_signer.pubkey(),
                    buffer_pubkey,
                    &buffer_authority_signer.pubkey(),
                    min_rent_exempt_program_buffer_balance,
                    program_len,
                )?,
                min_rent_exempt_program_buffer_balance,
                vec![0; program_len],
            )
        };

    let initial_message = if !initial_instructions.is_empty() {
        Some(
            MessageBuilder::new(initial_instructions)
                .with_compute_unit_config(&ComputeUnitConfig {
                    compute_unit_price,
                    compute_unit_limit,
                })
                .with_blockhash(blockhash)
                .build(&fee_payer_signer.pubkey()),
        )
    } else {
        None
    };

    let write_messages = build_write_messages(
        is_unbound_loader_v3_instruction_data_active(&rpc_client).await,
        program_data,
        &buffer_program_data,
        buffer_pubkey,
        &buffer_authority_signer.pubkey(),
        &fee_payer_signer.pubkey(),
        blockhash,
        &ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        },
    );

    if !skip_fee_check {
        check_payer(
            &rpc_client,
            config,
            fee_payer_signer.pubkey(),
            balance_needed,
            &initial_message,
            &write_messages,
            &None,
        )
        .await?;
    }

    let _final_tx_sig = send_deploy_messages(
        rpc_client,
        config,
        initial_message,
        write_messages,
        None,
        fee_payer_signer,
        buffer_signer,
        Some(buffer_authority_signer),
        None,
        max_sign_attempts,
        send_interval,
        check_interval,
        use_rpc,
        &compute_unit_limit,
        compute_unit_price,
    )
    .await?;

    let buffer = CliProgramBuffer {
        buffer: buffer_pubkey.to_string(),
    };
    Ok(config.output_format.formatted_string(&buffer))
}

#[allow(clippy::too_many_arguments)]
async fn do_process_program_upgrade(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    program_data: &[u8], // can be empty, hence we have program_len
    program_len: usize,
    min_rent_exempt_program_data_balance: u64,
    fee_payer_signer: &dyn Signer,
    program_id: &Pubkey,
    upgrade_authority: &dyn Signer,
    buffer_pubkey: &Pubkey,
    buffer_signer: Option<&dyn Signer>,
    buffer_program_data: Option<Vec<u8>>,
    skip_fee_check: bool,
    compute_unit_price: Option<u64>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    auto_extend: bool,
    use_rpc: bool,
) -> ProcessResult {
    let blockhash = rpc_client.get_latest_blockhash().await?;
    let compute_unit_limit = ComputeUnitLimit::Simulated;

    let (initial_message, write_messages, balance_needed) =
        if let Some(buffer_signer) = buffer_signer {
            let (mut initial_instructions, balance_needed, buffer_program_data) =
                if let Some(buffer_program_data) = buffer_program_data {
                    (vec![], 0, buffer_program_data)
                } else {
                    (
                        loader_v3_instruction::create_buffer(
                            &fee_payer_signer.pubkey(),
                            &buffer_signer.pubkey(),
                            &upgrade_authority.pubkey(),
                            min_rent_exempt_program_data_balance,
                            program_len,
                        )?,
                        min_rent_exempt_program_data_balance,
                        vec![0; program_len],
                    )
                };

            if auto_extend {
                extend_program_data_if_needed(
                    &mut initial_instructions,
                    &rpc_client,
                    config.commitment,
                    &fee_payer_signer.pubkey(),
                    program_id,
                    program_len,
                )
                .await?;
            }

            let initial_message = if !initial_instructions.is_empty() {
                Some(
                    MessageBuilder::new(initial_instructions)
                        .with_compute_unit_config(&ComputeUnitConfig {
                            compute_unit_price,
                            compute_unit_limit: ComputeUnitLimit::Simulated,
                        })
                        .with_blockhash(blockhash)
                        .build(&fee_payer_signer.pubkey()),
                )
            } else {
                None
            };

            let write_messages = build_write_messages(
                is_unbound_loader_v3_instruction_data_active(&rpc_client).await,
                program_data,
                &buffer_program_data,
                &buffer_signer.pubkey(),
                &upgrade_authority.pubkey(),
                &fee_payer_signer.pubkey(),
                blockhash,
                &ComputeUnitConfig {
                    compute_unit_price,
                    compute_unit_limit,
                },
            );

            (initial_message, write_messages, balance_needed)
        } else if !program_data.is_empty() {
            // Only the buffer's address was provided. Write whatever the buffer is missing, so that
            // the program is never upgraded from a partially written buffer.
            let buffer_program_data = buffer_program_data
                .ok_or("Buffer account not created yet, must provide a key pair")?;
            let write_messages = build_write_messages(
                is_unbound_loader_v3_instruction_data_active(&rpc_client).await,
                program_data,
                &buffer_program_data,
                buffer_pubkey,
                &upgrade_authority.pubkey(),
                &fee_payer_signer.pubkey(),
                blockhash,
                &ComputeUnitConfig {
                    compute_unit_price,
                    compute_unit_limit,
                },
            );

            (None, write_messages, 0)
        } else {
            (None, vec![], 0)
        };

    // Create and add final message
    let final_instructions = MessageBuilder::new(vec![loader_v3_instruction::upgrade(
        program_id,
        buffer_pubkey,
        &upgrade_authority.pubkey(),
        &fee_payer_signer.pubkey(),
    )])
    .with_compute_unit_config(&ComputeUnitConfig {
        compute_unit_price,
        compute_unit_limit,
    });
    let final_message = final_instructions
        .with_blockhash(blockhash)
        .build(&fee_payer_signer.pubkey());
    let final_message = Some(final_message);

    if !skip_fee_check {
        check_payer(
            &rpc_client,
            config,
            fee_payer_signer.pubkey(),
            balance_needed,
            &initial_message,
            &write_messages,
            &final_message,
        )
        .await?;
    }

    let final_tx_sig = send_deploy_messages(
        rpc_client,
        config,
        initial_message,
        write_messages,
        final_message,
        fee_payer_signer,
        buffer_signer,
        Some(upgrade_authority),
        Some(&[upgrade_authority]),
        max_sign_attempts,
        send_interval,
        check_interval,
        use_rpc,
        &compute_unit_limit,
        compute_unit_price,
    )
    .await?;

    let program_id = CliProgramId {
        program_id: program_id.to_string(),
        signature: final_tx_sig.as_ref().map(ToString::to_string),
    };
    Ok(config.output_format.formatted_string(&program_id))
}

// Attempts to look up the program data account, and adds an extend program data instruction if the
// program data account is too small.
async fn extend_program_data_if_needed(
    initial_instructions: &mut Vec<Instruction>,
    rpc_client: &RpcClient,
    commitment: CommitmentConfig,
    fee_payer: &Pubkey,
    program_id: &Pubkey,
    program_len: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let feature_set = fetch_feature_set(rpc_client).await?;
    let feature_snapshot = feature_set.snapshot();

    if feature_snapshot.loader_v3_set_program_data_to_elf_length {
        // SIMD-0433: Upgrade resizes the program data account to the new ELF.
        return Ok(());
    }

    let program_data_address = get_program_data_address(program_id);

    let Some(program_data_account) = rpc_client
        .get_account_with_commitment(&program_data_address, commitment)
        .await?
        .value
    else {
        // Program data has not been allocated yet.
        return Ok(());
    };

    let upgrade_authority_address = match program_data_account.state() {
        Ok(UpgradeableLoaderState::ProgramData {
            slot: _,
            upgrade_authority_address,
        }) => Ok(upgrade_authority_address),
        _ => Err(format!("Program {program_id} is closed")),
    }?;

    upgrade_authority_address.ok_or_else(|| format!("Program {program_id} is not upgradeable"))?;

    let required_len = UpgradeableLoaderState::size_of_programdata(program_len);
    let max_permitted_data_length = usize::try_from(MAX_PERMITTED_DATA_LENGTH).unwrap();
    if required_len > max_permitted_data_length {
        let max_program_len = max_permitted_data_length
            .saturating_sub(UpgradeableLoaderState::size_of_programdata(0));
        return Err(format!(
            "New program ({program_id}) data account is too big: {required_len}.\nMaximum program \
             size: {max_program_len}.",
        )
        .into());
    }

    let current_len = program_data_account.data.len();
    let additional_bytes = required_len.saturating_sub(current_len);
    if additional_bytes == 0 {
        // Current allocation is sufficient.
        return Ok(());
    }

    let mut additional_bytes =
        u32::try_from(additional_bytes).expect("`u32` is big enough to hold an account size");

    // SIMD-0431: Have to bump `additional_bytes` to satisfy either the
    // minimum size requirement or the remaining headroom to
    // MAX_PERMITTED_DATA_SIZE.
    let headroom = u32::try_from(max_permitted_data_length.saturating_sub(current_len)).unwrap();
    additional_bytes = additional_bytes.max(MINIMUM_EXTEND_PROGRAM_BYTES.min(headroom));

    let instruction =
        loader_v3_instruction::extend_program(program_id, Some(fee_payer), additional_bytes);
    initial_instructions.push(instruction);

    Ok(())
}

fn read_and_verify_elf(
    program_location: &str,
    feature_set: FeatureSet,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut file = File::open(program_location)
        .map_err(|err| format!("Unable to open program file: {err}"))?;
    let mut program_data = Vec::new();
    file.read_to_end(&mut program_data)
        .map_err(|err| format!("Unable to read program file: {err}"))?;

    verify_elf(&program_data, feature_set)?;

    Ok(program_data)
}

fn verify_elf(
    program_data: &[u8],
    feature_set: FeatureSet,
) -> Result<(), Box<dyn std::error::Error>> {
    // Verify the program
    let runtime_features = feature_set.runtime_features();
    let program_runtime_environment = create_program_runtime_environment(
        &runtime_features,
        &SVMTransactionExecutionBudget::new_with_defaults(
            feature_set.snapshot().raise_cpi_nesting_limit_to_8,
        ),
        true,
        false,
    )
    .unwrap();
    let deployment_program_runtime_environment = Arc::new(morph_into_deployment_environment(
        program_runtime_environment,
        runtime_features.disable_sbpf_v0_v1_v2_deployment,
        runtime_features.reject_unregistered_static_syscalls,
    )?);
    let config = deployment_program_runtime_environment.get_config();
    let executable = Executable::<InvokeContext>::from_elf(
        program_data,
        Arc::clone(&deployment_program_runtime_environment),
    )
    .map_err(|err| explain_elf_error(&err, program_data, config))?;

    executable
        .verify::<RequisiteVerifier>()
        .map_err(|err| explain_elf_error(&err, program_data, config))?;

    // A local verifier to catch SBPFv3 errors
    executable
        .verify::<LocalVerifier>()
        .map_err(|err| explain_elf_error(&err, program_data, config).into())
}

/// Turns an `EbpfError` from local ELF verification into a concise error
/// message and a remediation hint.
fn explain_elf_error(err: &EbpfError, program_data: &[u8], config: &Config) -> String {
    // `UnsupportedSBPFVersion` is special-cased here. Richer, per-field
    // diagnostics for malformed headers require changes to `sbpf::ElfError`;
    // tracked by https://github.com/anza-xyz/sbpf/issues/204.
    let EbpfError::ElfError(ElfError::UnsupportedSBPFVersion) = err else {
        return format!("{err} (local pre-flight)");
    };

    fn sbpf_version_label(version: SBPFVersion) -> &'static str {
        match version {
            SBPFVersion::V0 => "v0",
            SBPFVersion::V1 => "v1",
            SBPFVersion::V2 => "v2",
            SBPFVersion::V3 => "v3",
            SBPFVersion::V4 => "v4",
            SBPFVersion::Reserved => "reserved",
        }
    }

    let min = sbpf_version_label(*config.enabled_sbpf_versions.start());
    let max = sbpf_version_label(*config.enabled_sbpf_versions.end());
    match get_sbpf_version(program_data) {
        Ok(version) => {
            let detected = sbpf_version_label(version);
            format!(
                "program targets SBPF {detected}, which this CLI does not have enabled (enabled: \
                 {min}–{max}). Rebuild the program targeting {max}."
            )
        }
        Err(error) => format!("could not read SBPF version: {error} (local pre-flight)"),
    }
}

async fn check_payer(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    fee_payer_pubkey: Pubkey,
    balance_needed: u64,
    initial_message: &Option<VersionedMessage>,
    write_messages: &[VersionedMessage],
    final_message: &Option<VersionedMessage>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fee = Saturating(0);
    if let Some(message) = initial_message {
        fee += rpc_client.get_fee_for_versioned_message(message).await?;
    }
    // Assume all write messages cost the same
    if let Some(message) = write_messages.first() {
        fee += rpc_client
            .get_fee_for_versioned_message(message)
            .await?
            .saturating_mul(write_messages.len() as u64);
    }
    if let Some(message) = final_message {
        fee += rpc_client.get_fee_for_versioned_message(message).await?;
    }
    check_account_for_spend_and_fee_with_commitment(
        rpc_client,
        &fee_payer_pubkey,
        balance_needed,
        fee.0,
        config.commitment,
    )
    .await?;
    Ok(())
}

fn dedup_signers<'a>(signers: &[&'a dyn Signer]) -> Vec<&'a dyn Signer> {
    let mut seen = Vec::with_capacity(signers.len());
    signers
        .iter()
        .filter(|signer| {
            let pubkey = signer.pubkey();
            let is_new = !seen.contains(&pubkey);
            if is_new {
                seen.push(pubkey);
            }
            is_new
        })
        .copied()
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn send_deploy_messages(
    rpc_client: Arc<RpcClient>,
    config: &CliConfig<'_>,
    initial_message: Option<VersionedMessage>,
    mut write_messages: Vec<VersionedMessage>,
    final_message: Option<VersionedMessage>,
    fee_payer_signer: &dyn Signer,
    initial_signer: Option<&dyn Signer>,
    write_signer: Option<&dyn Signer>,
    final_signers: Option<&[&dyn Signer]>,
    max_sign_attempts: usize,
    send_interval: Duration,
    check_interval: Duration,
    use_rpc: bool,
    compute_unit_limit: &ComputeUnitLimit,
    compute_unit_price: Option<u64>,
) -> Result<Option<Signature>, Box<dyn std::error::Error>> {
    if let Some(mut message) = initial_message {
        if let Some(initial_signer) = initial_signer {
            trace!("Preparing the required accounts");
            simulate_and_update_compute_unit_limit(
                compute_unit_limit,
                compute_unit_price,
                &rpc_client,
                &mut message,
            )
            .await?;

            // Most of the initial_transaction combinations require both the fee-payer and new program
            // account to sign the transaction. One (transfer) only requires the fee-payer signature.
            // This check is to ensure signing does not fail on a KeypairPubkeyMismatch error from an
            // extraneous signature.
            let num_required_signatures = message.header().num_required_signatures;
            let signers = match num_required_signatures {
                3 => vec![fee_payer_signer, initial_signer, write_signer.unwrap()],
                2 => vec![fee_payer_signer, initial_signer],
                1 => vec![fee_payer_signer],
                _ => unreachable!("Initial message must require between one and three signatures"),
            };
            let blockhash = rpc_client.get_latest_blockhash().await?;
            message.set_recent_blockhash(blockhash);
            let initial_transaction = VersionedTransaction::try_new(message, &signers)?;
            let result = rpc_client
                .send_and_confirm_transaction_with_spinner_and_config(
                    &initial_transaction,
                    config.commitment,
                    config.send_transaction_config,
                )
                .await;
            log_instruction_custom_error::<SystemError>(result, config)
                .map_err(|err| format!("Account allocation failed: {err}"))?;
        } else {
            return Err("Buffer account not created yet, must provide a key pair".into());
        }
    }

    if !write_messages.is_empty()
        && let Some(write_signer) = write_signer
    {
        trace!("Writing program data");

        // Simulate the first write message to get the number of compute units
        // consumed and then reuse that value as the compute unit limit for all
        // write messages.
        {
            if let Some(limit) = simulate_and_update_compute_unit_limit(
                compute_unit_limit,
                compute_unit_price,
                &rpc_client,
                &mut write_messages[0],
            )
            .await?
            {
                for message in &mut write_messages[1..] {
                    set_compute_unit_limit(message, limit, compute_unit_price);
                }
            }

            // Keep background TPU client tasks alive for the duration of the send.
            let (transport, tpu_client) = if use_rpc {
                (SendTransport::Rpc(config.send_transaction_config), None)
            } else {
                let tpu_client = TpuClient::new(
                    rpc_client.clone(),
                    config.websocket_url.clone(),
                    TpuClientConfig::default(),
                )
                .await?;
                (
                    SendTransport::Tpu(tpu_client.transaction_sender()),
                    Some(tpu_client),
                )
            };

            let transaction_errors_result = send_and_confirm_transactions_in_parallel_v3(
                rpc_client.clone(),
                transport,
                write_messages,
                &dedup_signers(&[fee_payer_signer, write_signer]),
                SendAndConfirmConfigV3 {
                    with_spinner: true,
                    max_sign_attempts: NonZeroUsize::new(max_sign_attempts)
                        .ok_or("--max-sign-attempts must be at least 1")?,
                    check_interval,
                    send_interval,
                },
            )
            .await
            .map_err(|err| format!("Data writes to account failed: {err}"));

            if let Some(tpu_client) = tpu_client
                && let Err(err) = tpu_client.shutdown().await
            {
                error!("Failed to shut down TPU client: {err}");
            }

            let transaction_errors = transaction_errors_result?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();

            if !transaction_errors.is_empty() {
                for transaction_error in &transaction_errors {
                    error!("{transaction_error:?}");
                }
                return Err(
                    format!("{} write transactions failed", transaction_errors.len()).into(),
                );
            }
        }
    }

    if let Some(mut message) = final_message
        && let Some(final_signers) = final_signers
    {
        trace!("Deploying program");

        simulate_and_update_compute_unit_limit(
            compute_unit_limit,
            compute_unit_price,
            &rpc_client,
            &mut message,
        )
        .await?;
        let blockhash = rpc_client.get_latest_blockhash().await?;
        message.set_recent_blockhash(blockhash);
        let mut signers = final_signers.to_vec();
        signers.push(fee_payer_signer);
        // Deduplicate shared payer/authority keys to avoid TooManySigners with
        // VersionedTransaction::try_new, including V1 transactions.
        let signers = dedup_signers(&signers);
        let final_tx = VersionedTransaction::try_new(message, &signers)?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &final_tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await
            .map_err(|e| format!("Deploying program failed: {e}"))?;
        return Ok(Some(result));
    }

    Ok(None)
}

fn create_ephemeral_keypair()
-> Result<(usize, bip39::Mnemonic, Keypair), Box<dyn std::error::Error>> {
    const WORDS: usize = 12;
    let mut entropy = [0u8; WORDS / 3 * 4];
    rand::rng().fill_bytes(&mut entropy);
    let mnemonic = Mnemonic::from_entropy_in(Language::English, &entropy)?;
    let seed = mnemonic.to_seed("");
    let new_keypair = keypair_from_seed(&seed)?;

    Ok((WORDS, mnemonic, new_keypair))
}

fn report_ephemeral_mnemonic(words: usize, mnemonic: bip39::Mnemonic, ephemeral_pubkey: &Pubkey) {
    let phrase = mnemonic.to_string();
    let divider = String::from_utf8(vec![b'='; phrase.len()]).unwrap();
    eprintln!("{divider}\nRecover the intermediate account's ephemeral keypair file with");
    eprintln!("`solana-keygen recover` and the following {words}-word seed phrase:");
    eprintln!("{divider}\n{phrase}\n{divider}");
    eprintln!("To resume a deploy, pass the recovered keypair as the");
    eprintln!("[BUFFER_SIGNER] to `solana program deploy` or `solana program write-buffer'.");
    eprintln!("Or to recover the account's lamports, use:");
    eprintln!("{divider}\nsolana program close {ephemeral_pubkey}\n{divider}");
}

async fn fetch_feature_set(
    rpc_client: &RpcClient,
) -> Result<FeatureSet, Box<dyn std::error::Error>> {
    let mut feature_set = FeatureSet::default();
    for feature_ids in FEATURE_NAMES
        .keys()
        .cloned()
        .collect::<Vec<Pubkey>>()
        .chunks(MAX_MULTIPLE_ACCOUNTS)
    {
        rpc_client
            .get_multiple_accounts(feature_ids)
            .await?
            .into_iter()
            .zip(feature_ids)
            .for_each(|(account, feature_id)| {
                let activation_slot = account.and_then(status_from_account);

                if let Some(CliFeatureStatus::Active(slot)) = activation_slot {
                    feature_set.activate(feature_id, slot);
                }
            });
    }

    Ok(feature_set)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clap_app::get_clap_app,
            cli::{parse_command, process_command},
        },
        serde_json::Value,
        solana_cli_output::OutputFormat,
        solana_keypair::write_keypair_file,
        test_case::test_case,
    };

    #[test_case(false, 4, PACKET_DATA_SIZE; "capped")]
    #[test_case(true, 1, MAX_V1_TRANSACTION_SIZE; "SIMD-0648")]
    fn test_build_write_messages(
        unbound_loader_v3_instruction_data: bool,
        writes_per_message: usize,
        max_instruction_data_len: usize,
    ) {
        let program_data = (0..100_000).map(|i| i as u8).collect::<Vec<_>>();
        let build = |buffer: &[u8]| {
            build_write_messages(
                unbound_loader_v3_instruction_data,
                &program_data,
                buffer,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                Hash::default(),
                &ComputeUnitConfig {
                    compute_unit_price: Some(1),
                    compute_unit_limit: ComputeUnitLimit::Simulated,
                },
            )
        };

        let mut buffer = vec![0; program_data.len()];
        let messages = build(&buffer);
        for message in &messages {
            assert!(message.instructions().len() <= writes_per_message);
            let transaction = VersionedTransaction {
                signatures: vec![
                    Signature::default();
                    message.header().num_required_signatures as usize
                ],
                message: message.clone(),
            };
            assert!(
                wincode::serialized_size(&transaction).unwrap() as usize <= MAX_V1_TRANSACTION_SIZE
            );
            for instruction in message.instructions() {
                assert!(instruction.data.len() <= max_instruction_data_len);
                let offset =
                    u32::from_le_bytes(instruction.data[4..8].try_into().unwrap()) as usize;
                let bytes = &instruction.data[16..];
                buffer[offset..offset.saturating_add(bytes.len())].copy_from_slice(bytes);
            }
        }
        assert_eq!(messages[0].instructions().len(), writes_per_message);
        assert_eq!(buffer, program_data);

        // Data already in the buffer is not rewritten.
        assert!(build(&buffer).is_empty());
    }

    fn make_tmp_path(name: &str) -> String {
        let out_dir = std::env::var("FARF_DIR").unwrap_or_else(|_| "farf".to_string());
        let keypair = Keypair::new();

        let path = format!("{}/tmp/{}-{}", out_dir, name, keypair.pubkey());

        // whack any possible collision
        let _ignored = std::fs::remove_dir_all(&path);
        // whack any possible collision
        let _ignored = std::fs::remove_file(&path);

        path
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_deploy() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--max-len",
            "42",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: Some(42),
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let buffer_keypair = Keypair::new();
        let buffer_keypair_file = make_tmp_path("buffer_keypair_file");
        write_keypair_file(&buffer_keypair, &buffer_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "--buffer",
            &buffer_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: None,
                    fee_payer_signer_index: 0,
                    buffer_signer_index: Some(1),
                    buffer_pubkey: Some(buffer_keypair.pubkey()),
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&buffer_keypair_file).unwrap()),
                ],
            }
        );

        let program_pubkey = Pubkey::new_unique();
        let test = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--program-id",
            &program_pubkey.to_string(),
        ]);
        assert_eq!(
            parse_command(&test, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: Some(program_pubkey),
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let program_keypair = Keypair::new();
        let program_keypair_file = make_tmp_path("program_keypair_file");
        write_keypair_file(&program_keypair, &program_keypair_file).unwrap();
        let test = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--program-id",
            &program_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: Some(1),
                    program_pubkey: Some(program_keypair.pubkey()),
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&program_keypair_file).unwrap()),
                ],
            }
        );

        let authority_keypair = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--upgrade-authority",
            &authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 1,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authority_keypair_file).unwrap()),
                ],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--final",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: true,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--max-sign-attempts",
            "1",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 1,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--use-rpc",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: true,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--skip-feature-verify",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Deploy {
                    program_location: Some("/Users/test/program.so".to_string()),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    program_signer_index: None,
                    program_pubkey: None,
                    upgrade_authority_signer_index: 0,
                    is_final: false,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    auto_extend: true,
                    use_rpc: false,
                    generate_ephemeral_program_id: false,
                    skip_feature_verification: true,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "deploy",
            "/Users/test/program.so",
            "--generate-ephemeral-program-id",
        ]);
        let command_info = parse_command(&test_command, &default_signer, &mut None).unwrap();
        assert!(matches!(
            command_info.command,
            CliCommand::Program(ProgramCliCommand::Deploy {
                generate_ephemeral_program_id: true,
                program_pubkey: None,
                program_signer_index: None,
                ..
            })
        ));

        assert!(
            test_commands
                .get_matches_from_safe(vec![
                    "test",
                    "program",
                    "deploy",
                    "/Users/test/program.so",
                    "--generate-ephemeral-program-id",
                    "--program-id",
                    &Pubkey::new_unique().to_string(),
                ])
                .is_err()
        );
    }

    #[test]
    fn test_cli_parse_upgrade() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        let program_key = Pubkey::new_unique();
        let buffer_key = Pubkey::new_unique();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "upgrade",
            format!("{buffer_key}").as_str(),
            format!("{program_key}").as_str(),
            "--skip-feature-verify",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Upgrade {
                    fee_payer_signer_index: 0,
                    program_pubkey: program_key,
                    buffer_pubkey: buffer_key,
                    upgrade_authority_signer_index: 0,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::default(),
                    skip_feature_verification: true,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_write_buffer() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        // defaults
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // specify max len
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--max-len",
            "42",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: Some(42),
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // specify buffer
        let buffer_keypair = Keypair::new();
        let buffer_keypair_file = make_tmp_path("buffer_keypair_file");
        write_keypair_file(&buffer_keypair, &buffer_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--buffer",
            &buffer_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: Some(1),
                    buffer_pubkey: Some(buffer_keypair.pubkey()),
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&buffer_keypair_file).unwrap()),
                ],
            }
        );

        // specify authority
        let authority_keypair = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--buffer-authority",
            &authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 1,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authority_keypair_file).unwrap()),
                ],
            }
        );

        // specify both buffer and authority
        let buffer_keypair = Keypair::new();
        let buffer_keypair_file = make_tmp_path("buffer_keypair_file");
        write_keypair_file(&buffer_keypair, &buffer_keypair_file).unwrap();
        let authority_keypair = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--buffer",
            &buffer_keypair_file,
            "--buffer-authority",
            &authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: Some(1),
                    buffer_pubkey: Some(buffer_keypair.pubkey()),
                    buffer_authority_signer_index: 2,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&buffer_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authority_keypair_file).unwrap()),
                ],
            }
        );

        // specify max sign attempts
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--max-sign-attempts",
            "10",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 10,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--send-interval-ms",
            "50",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(50),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--check-interval-ms",
            "400",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(400),
                    use_rpc: false,
                    skip_feature_verification: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // skip feature verification
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "write-buffer",
            "/Users/test/program.so",
            "--skip-feature-verify",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::WriteBuffer {
                    program_location: "/Users/test/program.so".to_string(),
                    fee_payer_signer_index: 0,
                    buffer_signer_index: None,
                    buffer_pubkey: None,
                    buffer_authority_signer_index: 0,
                    max_len: None,
                    skip_fee_check: false,
                    compute_unit_price: None,
                    max_sign_attempts: 5,
                    send_interval: Duration::from_millis(5),
                    check_interval: Duration::from_millis(1000),
                    use_rpc: false,
                    skip_feature_verification: true,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_set_upgrade_authority() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        let program_pubkey = Pubkey::new_unique();
        let new_authority_pubkey = Pubkey::new_unique();
        let blockhash = Hash::new_unique();

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-upgrade-authority",
            &program_pubkey.to_string(),
            "--new-upgrade-authority",
            &new_authority_pubkey.to_string(),
            "--skip-new-upgrade-authority-signer-check",
            "--sign-only",
            "--dump-transaction-message",
            "--blockhash",
            blockhash.to_string().as_str(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthority {
                    program_pubkey,
                    upgrade_authority_index: Some(0),
                    new_upgrade_authority: Some(new_authority_pubkey),
                    sign_only: true,
                    dump_transaction_message: true,
                    blockhash_query: BlockhashQuery::new(Some(blockhash), true, None),
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let program_pubkey = Pubkey::new_unique();
        let new_authority_pubkey = Keypair::new();
        let new_authority_pubkey_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&new_authority_pubkey, &new_authority_pubkey_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-upgrade-authority",
            &program_pubkey.to_string(),
            "--new-upgrade-authority",
            &new_authority_pubkey_file,
            "--skip-new-upgrade-authority-signer-check",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthority {
                    program_pubkey,
                    upgrade_authority_index: Some(0),
                    new_upgrade_authority: Some(new_authority_pubkey.pubkey()),
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::default(),
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let blockhash = Hash::new_unique();
        let program_pubkey = Pubkey::new_unique();
        let new_authority_pubkey = Keypair::new();
        let new_authority_pubkey_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&new_authority_pubkey, &new_authority_pubkey_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-upgrade-authority",
            &program_pubkey.to_string(),
            "--new-upgrade-authority",
            &new_authority_pubkey_file,
            "--sign-only",
            "--dump-transaction-message",
            "--blockhash",
            blockhash.to_string().as_str(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthorityChecked {
                    program_pubkey,
                    upgrade_authority_index: 0,
                    new_upgrade_authority_index: 1,
                    sign_only: true,
                    dump_transaction_message: true,
                    blockhash_query: BlockhashQuery::new(Some(blockhash), true, None),
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&new_authority_pubkey_file).unwrap()),
                ],
            }
        );

        let program_pubkey = Pubkey::new_unique();
        let new_authority_pubkey = Keypair::new();
        let new_authority_pubkey_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&new_authority_pubkey, new_authority_pubkey_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-upgrade-authority",
            &program_pubkey.to_string(),
            "--final",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthority {
                    program_pubkey,
                    upgrade_authority_index: Some(0),
                    new_upgrade_authority: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::default(),
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let program_pubkey = Pubkey::new_unique();
        let authority = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&authority, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-upgrade-authority",
            &program_pubkey.to_string(),
            "--upgrade-authority",
            &authority_keypair_file,
            "--final",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetUpgradeAuthority {
                    program_pubkey,
                    upgrade_authority_index: Some(1),
                    new_upgrade_authority: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::default(),
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authority_keypair_file).unwrap()),
                ],
            }
        );
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_set_buffer_authority() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        let buffer_pubkey = Pubkey::new_unique();
        let new_authority_pubkey = Pubkey::new_unique();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-buffer-authority",
            &buffer_pubkey.to_string(),
            "--new-buffer-authority",
            &new_authority_pubkey.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetBufferAuthority {
                    buffer_pubkey,
                    buffer_authority_index: Some(0),
                    new_buffer_authority: new_authority_pubkey,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        let buffer_pubkey = Pubkey::new_unique();
        let new_authority_keypair = Keypair::new();
        let new_authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&new_authority_keypair, &new_authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "set-buffer-authority",
            &buffer_pubkey.to_string(),
            "--new-buffer-authority",
            &new_authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::SetBufferAuthority {
                    buffer_pubkey,
                    buffer_authority_index: Some(0),
                    new_buffer_authority: new_authority_keypair.pubkey(),
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_show() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        // defaults
        let buffer_pubkey = Pubkey::new_unique();
        let authority_keypair = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "show",
            &buffer_pubkey.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: Some(buffer_pubkey),
                authority_pubkey: default_keypair.pubkey(),
                get_programs: false,
                get_buffers: false,
                all: false,
                use_lamports_unit: false,
            }))
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "show",
            "--programs",
            "--all",
            "--lamports",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: None,
                authority_pubkey: default_keypair.pubkey(),
                get_programs: true,
                get_buffers: false,
                all: true,
                use_lamports_unit: true,
            }))
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "show",
            "--buffers",
            "--all",
            "--lamports",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: None,
                authority_pubkey: default_keypair.pubkey(),
                get_programs: false,
                get_buffers: true,
                all: true,
                use_lamports_unit: true,
            }))
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "show",
            "--buffers",
            "--buffer-authority",
            &authority_keypair.pubkey().to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: None,
                authority_pubkey: authority_keypair.pubkey(),
                get_programs: false,
                get_buffers: true,
                all: false,
                use_lamports_unit: false,
            }))
        );

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "show",
            "--buffers",
            "--buffer-authority",
            &authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo::without_signers(CliCommand::Program(ProgramCliCommand::Show {
                account_pubkey: None,
                authority_pubkey: authority_keypair.pubkey(),
                get_programs: false,
                get_buffers: true,
                all: false,
                use_lamports_unit: false,
            }))
        );
    }

    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_cli_parse_close() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        // defaults
        let buffer_pubkey = Pubkey::new_unique();
        let recipient_pubkey = Pubkey::new_unique();
        let authority_keypair = Keypair::new();
        let authority_keypair_file = make_tmp_path("authority_keypair_file");

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "close",
            &buffer_pubkey.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey: Some(buffer_pubkey),
                    recipient_pubkey: default_keypair.pubkey(),
                    authority_index: 0,
                    use_lamports_unit: false,
                    bypass_warning: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // An address that does not parse is rejected. It must not turn into
        // `account_pubkey: None`, which closes every buffer of the authority.
        for invalid_address in ["AbCd…WxYz", "not-a-pubkey", "/nonexistent/keypair.json"] {
            let result = test_commands.clone().get_matches_from_safe(vec![
                "test",
                "program",
                "close",
                invalid_address,
            ]);
            assert!(result.is_err(), "accepted {invalid_address}");
        }

        // with bypass-warning
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "close",
            &buffer_pubkey.to_string(),
            "--bypass-warning",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey: Some(buffer_pubkey),
                    recipient_pubkey: default_keypair.pubkey(),
                    authority_index: 0,
                    use_lamports_unit: false,
                    bypass_warning: true,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // with authority
        write_keypair_file(&authority_keypair, &authority_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "close",
            &buffer_pubkey.to_string(),
            "--buffer-authority",
            &authority_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey: Some(buffer_pubkey),
                    recipient_pubkey: default_keypair.pubkey(),
                    authority_index: 1,
                    use_lamports_unit: false,
                    bypass_warning: false,
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authority_keypair_file).unwrap()),
                ],
            }
        );

        // with recipient
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "close",
            &buffer_pubkey.to_string(),
            "--recipient",
            &recipient_pubkey.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey: Some(buffer_pubkey),
                    recipient_pubkey,
                    authority_index: 0,
                    use_lamports_unit: false,
                    bypass_warning: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap()),],
            }
        );

        // --buffers and lamports
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "close",
            "--buffers",
            "--lamports",
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::Close {
                    account_pubkey: None,
                    recipient_pubkey: default_keypair.pubkey(),
                    authority_index: 0,
                    use_lamports_unit: true,
                    bypass_warning: false,
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap()),],
            }
        );
    }

    #[test]
    fn test_cli_parse_extend_program() {
        let test_commands = get_clap_app("test", "desc", "version");

        let default_keypair = Keypair::new();
        let keypair_file = make_tmp_path("keypair_file");
        write_keypair_file(&default_keypair, &keypair_file).unwrap();
        let default_signer = DefaultSigner::new("", &keypair_file);

        // defaults
        let program_pubkey = Pubkey::new_unique();
        let additional_bytes = 100;

        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "extend",
            &program_pubkey.to_string(),
            &additional_bytes.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::ExtendProgram {
                    program_pubkey,
                    payer_signer_index: 0,
                    additional_bytes
                }),
                signers: vec![Box::new(read_keypair_file(&keypair_file).unwrap())],
            }
        );

        // with payer
        let payer_keypair = Keypair::new();
        let payer_keypair_file = make_tmp_path("payer_keypair_file");
        write_keypair_file(&payer_keypair, &payer_keypair_file).unwrap();
        let test_command = test_commands.clone().get_matches_from(vec![
            "test",
            "program",
            "extend",
            &program_pubkey.to_string(),
            &additional_bytes.to_string(),
            "--payer",
            &payer_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_command, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::Program(ProgramCliCommand::ExtendProgram {
                    program_pubkey,
                    payer_signer_index: 1,
                    additional_bytes
                }),
                signers: vec![
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&payer_keypair_file).unwrap()),
                ],
            }
        );
    }

    #[tokio::test]
    async fn test_cli_keypair_file() {
        agave_logger::setup();

        let default_keypair = Keypair::new();
        let program_pubkey = Keypair::new();
        let deploy_path = make_tmp_path("deploy");
        let mut program_location = PathBuf::from(deploy_path.clone());
        program_location.push("noop");
        program_location.set_extension("so");
        let mut pathbuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        pathbuf.push("tests");
        pathbuf.push("fixtures");
        pathbuf.push("noop");
        pathbuf.set_extension("so");
        let program_keypair_location = program_location.with_file_name("noop-keypair.json");
        std::fs::create_dir_all(deploy_path).unwrap();
        std::fs::copy(pathbuf, program_location.as_os_str()).unwrap();
        write_keypair_file(&program_pubkey, program_keypair_location).unwrap();

        let mut config = CliConfig {
            rpc_client: Some(Arc::new(RpcClient::new_mock("".to_string()))),
            command: CliCommand::Program(ProgramCliCommand::Deploy {
                program_location: Some(program_location.to_str().unwrap().to_string()),
                fee_payer_signer_index: 0,
                buffer_signer_index: None,
                buffer_pubkey: None,
                program_signer_index: None,
                program_pubkey: None,
                upgrade_authority_signer_index: 0,
                is_final: false,
                max_len: None,
                skip_fee_check: false,
                compute_unit_price: None,
                max_sign_attempts: 5,
                send_interval: Duration::from_millis(5),
                check_interval: Duration::from_millis(1000),
                auto_extend: true,
                use_rpc: false,
                generate_ephemeral_program_id: false,
                skip_feature_verification: true,
            }),
            signers: vec![&default_keypair],
            output_format: OutputFormat::JsonCompact,
            ..CliConfig::default()
        };

        let result = process_command(&config).await;
        let json: Value = serde_json::from_str(&result.unwrap()).unwrap();
        let program_id = json
            .as_object()
            .unwrap()
            .get("programId")
            .unwrap()
            .as_str()
            .unwrap();

        assert_eq!(
            program_id.parse::<Pubkey>().unwrap(),
            program_pubkey.pubkey()
        );

        let CliCommand::Program(ProgramCliCommand::Deploy {
            generate_ephemeral_program_id,
            ..
        }) = &mut config.command
        else {
            unreachable!();
        };
        *generate_ephemeral_program_id = true;

        let result = process_command(&config).await;
        let json: Value = serde_json::from_str(&result.unwrap()).unwrap();
        let ephemeral_program_id = json
            .as_object()
            .unwrap()
            .get("programId")
            .unwrap()
            .as_str()
            .unwrap()
            .parse::<Pubkey>()
            .unwrap();
        assert_ne!(ephemeral_program_id, program_pubkey.pubkey());
    }

    #[tokio::test]
    async fn test_cli_missing_default_program_keypair() {
        let default_keypair = Keypair::new();
        let program_location = format!("{}.so", make_tmp_path("missing-program-keypair"));
        let config = CliConfig {
            rpc_client: Some(Arc::new(RpcClient::new_mock("".to_string()))),
            command: CliCommand::Program(ProgramCliCommand::Deploy {
                program_location: Some(program_location),
                fee_payer_signer_index: 0,
                buffer_signer_index: None,
                buffer_pubkey: None,
                program_signer_index: None,
                program_pubkey: None,
                upgrade_authority_signer_index: 0,
                is_final: false,
                max_len: None,
                skip_fee_check: false,
                compute_unit_price: None,
                max_sign_attempts: 5,
                send_interval: Duration::from_millis(5),
                check_interval: Duration::from_millis(1000),
                auto_extend: true,
                use_rpc: false,
                generate_ephemeral_program_id: false,
                skip_feature_verification: true,
            }),
            signers: vec![&default_keypair],
            ..CliConfig::default()
        };

        let err = process_command(&config).await.unwrap_err().to_string();
        assert!(err.contains("Program id keypair not found"), "{err}");
        assert!(err.contains("--generate-ephemeral-program-id"), "{err}");
    }

    #[test]
    fn test_verify_elf_sbpf_v0_deployment() {
        let elf = std::fs::read("../programs/bpf_loader/test_elfs/out/noop_aligned.so").unwrap();
        assert_eq!(get_sbpf_version(&elf).unwrap(), SBPFVersion::V0);
        let feature_id = agave_feature_set::disable_sbpf_v0_v1_v2_deployment::id();
        let mut feature_set = FeatureSet::default();

        // Fail - SIMD-0500: SBPFv0 deployment disabled.
        feature_set.activate(&feature_id, 0);
        assert_eq!(
            verify_elf(&elf, feature_set.clone())
                .unwrap_err()
                .to_string(),
            "program targets SBPF v0, which this CLI does not have enabled (enabled: v3–v3). \
             Rebuild the program targeting v3.",
        );

        // Success - SBPFv0 deployment enabled.
        feature_set.deactivate(&feature_id);
        verify_elf(&elf, feature_set).unwrap();
    }
}
