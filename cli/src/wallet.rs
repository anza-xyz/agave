use {
    crate::{
        cli::{
            CliCommand, CliCommandInfo, CliConfig, CliError, ProcessResult,
            log_instruction_custom_error, message_into_signed_transaction,
            request_and_confirm_airdrop,
        },
        compute_budget::ComputeUnitConfig,
        json::json_encode_transaction,
        message_builder::MessageBuilder,
        nonce::check_nonce_account,
        spend_utils::{SpendAmount, resolve_spend_tx_and_check_account_balances},
    },
    clap::{App, Arg, ArgMatches, SubCommand, value_t_or_exit},
    hex::FromHex,
    solana_clap_utils::{
        compute_budget::{COMPUTE_UNIT_PRICE_ARG, ComputeUnitLimit, compute_unit_price_arg},
        fee_payer::*,
        hidden_unless_forced,
        input_parsers::*,
        input_validators::*,
        keypair::{DefaultSigner, SignerIndex},
        memo::*,
        nonce::*,
        offline::*,
    },
    solana_cli_output::{
        CliAccount, CliBalance, CliFindProgramDerivedAddress, CliSignatureVerificationStatus,
        CliTransaction, CliTransactionConfirmation, OutputFormat, ReturnSignersConfig,
        display::{BuildBalanceMessageConfig, build_balance_message},
        return_signers_with_config,
        stdout::writeln_stdout,
    },
    solana_commitment_config::CommitmentConfig,
    solana_offchain_message::OffchainMessage,
    solana_pubkey::Pubkey,
    solana_remote_wallet::remote_wallet::RemoteWalletManager,
    solana_rpc_client::nonblocking::rpc_client::RpcClient,
    solana_rpc_client_api::config::RpcTransactionConfig,
    solana_rpc_client_nonce_utils::nonblocking::blockhash_query::BlockhashQuery,
    solana_sdk_ids::{stake, system_program, vote},
    solana_signature::Signature,
    solana_system_interface::{error::SystemError, instruction as system_instruction},
    solana_transaction::versioned::VersionedTransaction,
    solana_transaction_status_client_types::{
        EncodedConfirmedTransactionWithStatusMeta, EncodedTransaction, TransactionBinaryEncoding,
        UiTransactionEncoding,
    },
    std::{fmt::Write as FmtWrite, fs::File, io::Write, rc::Rc, str::FromStr},
};

// Formatted specifically for the manually-indented heredoc string
#[rustfmt::skip]
const CONFIRM_AFTER_HELP_MESSAGE: &str =
    "Note: This will show more detailed information for finalized \
     transactions with verbose mode (-v/--verbose).\
     \n\
     \nAccount modes:\
     \n  |srwx|\
     \n    s: signed\
     \n    r: readable (always true)\
     \n    w: writable\
     \n    x: program account (inner instructions excluded)";

#[rustfmt::skip]
const SEEDS_ARG_HELP_MESSAGE: &str =
    "The seeds. \n\
     Each one must match the pattern PREFIX:VALUE. \n\
     PREFIX can be one of [string, pubkey, hex, u8] \n\
     or matches the pattern [u,i][16,32,64,128][le,be] \
     (for example u64le) for number values \n\
     [u,i] - represents whether the number is unsigned or signed, \n\
     [16,32,64,128] - represents the bit length, and \n\
     [le,be] - represents the byte order - little endian or big endian";

pub trait WalletSubCommands {
    fn wallet_subcommands(self) -> Self;
}

impl WalletSubCommands for App<'_, '_> {
    fn wallet_subcommands(self) -> Self {
        self.subcommand(
            SubCommand::with_name("account")
                .about("Show the contents of an account")
                .alias("account")
                .arg(pubkey!(
                    Arg::with_name("account_pubkey")
                        .index(1)
                        .value_name("ACCOUNT_ADDRESS")
                        .required(true),
                    "Account contents to show."
                ))
                .arg(
                    Arg::with_name("output_file")
                        .long("output-file")
                        .short("o")
                        .value_name("FILEPATH")
                        .takes_value(true)
                        .help("Write the account data to this file"),
                )
                .arg(
                    Arg::with_name("lamports")
                        .long("lamports")
                        .takes_value(false)
                        .help("Display balance in lamports instead of SOL"),
                ),
        )
        .subcommand(
            SubCommand::with_name("address")
                .about("Get your public key")
                .arg(
                    Arg::with_name("confirm_key")
                        .long("confirm-key")
                        .takes_value(false)
                        .help("Confirm key on device; only relevant if using remote wallet"),
                ),
        )
        .subcommand(
            SubCommand::with_name("airdrop")
                .about("Request SOL from a faucet")
                .arg(
                    Arg::with_name("amount")
                        .index(1)
                        .value_name("AMOUNT")
                        .takes_value(true)
                        .validator(is_amount)
                        .required(true)
                        .help("The airdrop amount to request, in SOL"),
                )
                .arg(pubkey!(
                    Arg::with_name("to")
                        .index(2)
                        .value_name("RECIPIENT_ADDRESS"),
                    "Account of airdrop recipient."
                )),
        )
        .subcommand(
            SubCommand::with_name("balance")
                .about("Get your balance")
                .arg(pubkey!(
                    Arg::with_name("pubkey")
                        .index(1)
                        .value_name("ACCOUNT_ADDRESS"),
                    "Account balance to check."
                ))
                .arg(
                    Arg::with_name("lamports")
                        .long("lamports")
                        .takes_value(false)
                        .help("Display balance in lamports instead of SOL"),
                ),
        )
        .subcommand(
            SubCommand::with_name("confirm")
                .about("Confirm transaction by signature")
                .arg(
                    Arg::with_name("signature")
                        .index(1)
                        .value_name("TRANSACTION_SIGNATURE")
                        .takes_value(true)
                        .required(true)
                        .help("The transaction signature to confirm"),
                )
                .after_help(CONFIRM_AFTER_HELP_MESSAGE),
        )
        .subcommand(
            SubCommand::with_name("create-address-with-seed")
                .about(
                    "Generate a derived account address with a seed. For program derived \
                     addresses (PDAs), use the find-program-derived-address command instead",
                )
                .arg(
                    Arg::with_name("seed")
                        .index(1)
                        .value_name("SEED_STRING")
                        .takes_value(true)
                        .required(true)
                        .validator(is_derived_address_seed)
                        .help("The seed.  Must not take more than 32 bytes to encode as utf-8"),
                )
                .arg(
                    Arg::with_name("program_id")
                        .index(2)
                        .value_name("PROGRAM_ID")
                        .takes_value(true)
                        .required(true)
                        .help(
                            "The program_id that the address will ultimately be used for, or one \
                             of NONCE, STAKE, and VOTE keywords",
                        ),
                )
                .arg(pubkey!(
                    Arg::with_name("from")
                        .long("from")
                        .value_name("FROM_PUBKEY")
                        .required(false),
                    "From (base) key, [default: cli config keypair]."
                )),
        )
        .subcommand(
            SubCommand::with_name("find-program-derived-address")
                .about("Generate a program derived account address with a seed")
                .arg(
                    Arg::with_name("program_id")
                        .index(1)
                        .value_name("PROGRAM_ID")
                        .takes_value(true)
                        .required(true)
                        .help(
                            "The program_id that the address will ultimately be used for, or one \
                             of NONCE, STAKE, and VOTE keywords",
                        ),
                )
                .arg(
                    Arg::with_name("seeds")
                        .min_values(0)
                        .value_name("SEED")
                        .takes_value(true)
                        .validator(is_structured_seed)
                        .help(SEEDS_ARG_HELP_MESSAGE),
                ),
        )
        .subcommand(
            SubCommand::with_name("decode-transaction")
                .about("Decode a serialized transaction")
                .arg(
                    Arg::with_name("transaction")
                        .index(1)
                        .value_name("TRANSACTION")
                        .takes_value(true)
                        .required(true)
                        .help("transaction to decode"),
                )
                .arg(
                    Arg::with_name("encoding")
                        .index(2)
                        .value_name("ENCODING")
                        .possible_values(&["base58", "base64"]) // Variants of `TransactionBinaryEncoding` enum
                        .default_value("base58")
                        .takes_value(true)
                        .required(true)
                        .help("transaction encoding"),
                ),
        )
        .subcommand(
            SubCommand::with_name("resolve-signer")
                .about(
                    "Checks that a signer is valid, and returns its specific path; useful for \
                     signers that may be specified generally, eg. usb://ledger",
                )
                .arg(
                    Arg::with_name("signer")
                        .index(1)
                        .value_name("SIGNER_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("The signer path to resolve"),
                ),
        )
        .subcommand(
            SubCommand::with_name("transfer")
                .about("Transfer funds between system accounts")
                .alias("pay")
                .arg(pubkey!(
                    Arg::with_name("to")
                        .index(1)
                        .value_name("RECIPIENT_ADDRESS")
                        .required(true),
                    "Account of recipient."
                ))
                .arg(
                    Arg::with_name("amount")
                        .index(2)
                        .value_name("AMOUNT")
                        .takes_value(true)
                        .validator(is_amount_or_all)
                        .required(true)
                        .help("The amount to send, in SOL; accepts keyword ALL"),
                )
                .arg(pubkey!(
                    Arg::with_name("from")
                        .long("from")
                        .value_name("FROM_ADDRESS"),
                    "Source account of funds [default: cli config keypair]."
                ))
                .arg(
                    Arg::with_name("no_wait")
                        .long("no-wait")
                        .takes_value(false)
                        .help(
                            "Return signature immediately after submitting the transaction, \
                             instead of waiting for confirmations",
                        ),
                )
                .arg(
                    Arg::with_name("derived_address_seed")
                        .long("derived-address-seed")
                        .takes_value(true)
                        .value_name("SEED_STRING")
                        .requires("derived_address_program_id")
                        .validator(is_derived_address_seed)
                        .hidden(hidden_unless_forced()),
                )
                .arg(
                    Arg::with_name("derived_address_program_id")
                        .long("derived-address-program-id")
                        .takes_value(true)
                        .value_name("PROGRAM_ID")
                        .requires("derived_address_seed")
                        .hidden(hidden_unless_forced()),
                )
                .arg(
                    Arg::with_name("allow_unfunded_recipient")
                        .long("allow-unfunded-recipient")
                        .takes_value(false)
                        .help("Complete the transfer even if the recipient address is not funded"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(memo_arg())
                .arg(fee_payer_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("sign-offchain-message")
                .about("Sign off-chain message")
                .arg(
                    Arg::with_name("message")
                        .index(1)
                        .takes_value(true)
                        .value_name("STRING")
                        .required(true)
                        .help("The message text to be signed"),
                )
                .arg(
                    Arg::with_name("version")
                        .long("version")
                        .takes_value(true)
                        .value_name("VERSION")
                        .required(false)
                        .default_value("0")
                        .validator(|p| match p.parse::<u8>() {
                            Err(_) => Err(String::from("Must be unsigned integer")),
                            Ok(_) => Ok(()),
                        })
                        .help("The off-chain message version"),
                ),
        )
        .subcommand(
            SubCommand::with_name("verify-offchain-signature")
                .about("Verify off-chain message signature")
                .arg(
                    Arg::with_name("message")
                        .index(1)
                        .takes_value(true)
                        .value_name("STRING")
                        .required(true)
                        .help("The text of the original message"),
                )
                .arg(
                    Arg::with_name("signature")
                        .index(2)
                        .value_name("SIGNATURE")
                        .takes_value(true)
                        .required(true)
                        .help("The message signature to verify"),
                )
                .arg(
                    Arg::with_name("version")
                        .long("version")
                        .takes_value(true)
                        .value_name("VERSION")
                        .required(false)
                        .default_value("0")
                        .validator(|p| match p.parse::<u8>() {
                            Err(_) => Err(String::from("Must be unsigned integer")),
                            Ok(_) => Ok(()),
                        })
                        .help("The off-chain message version"),
                )
                .arg(pubkey!(
                    Arg::with_name("signer")
                        .long("signer")
                        .value_name("PUBKEY")
                        .required(false),
                    "Message signer [default: cli config keypair]."
                )),
        )
    }
}

fn resolve_derived_address_program_id(matches: &ArgMatches<'_>, arg_name: &str) -> Option<Pubkey> {
    matches.value_of(arg_name).and_then(|v| {
        let upper = v.to_ascii_uppercase();
        match upper.as_str() {
            "NONCE" | "SYSTEM" => Some(system_program::id()),
            "STAKE" => Some(stake::id()),
            "VOTE" => Some(vote::id()),
            _ => pubkey_of(matches, arg_name),
        }
    })
}

pub fn parse_account(
    matches: &ArgMatches<'_>,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let account_pubkey = pubkey_of_signer(matches, "account_pubkey", wallet_manager)?.unwrap();
    let output_file = matches.value_of("output_file");
    let use_lamports_unit = matches.is_present("lamports");
    Ok(CliCommandInfo::without_signers(CliCommand::ShowAccount {
        pubkey: account_pubkey,
        output_file: output_file.map(ToString::to_string),
        use_lamports_unit,
    }))
}

pub fn parse_airdrop(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let pubkey = pubkey_of_signer(matches, "to", wallet_manager)?;
    let signers = if pubkey.is_some() {
        vec![]
    } else {
        vec![default_signer.signer_from_path(matches, wallet_manager)?]
    };
    let lamports = lamports_of_sol(matches, "amount").unwrap();
    Ok(CliCommandInfo {
        command: CliCommand::Airdrop { pubkey, lamports },
        signers,
    })
}

pub fn parse_balance(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let pubkey = pubkey_of_signer(matches, "pubkey", wallet_manager)?;
    let signers = if pubkey.is_some() {
        vec![]
    } else {
        vec![default_signer.signer_from_path(matches, wallet_manager)?]
    };
    Ok(CliCommandInfo {
        command: CliCommand::Balance {
            pubkey,
            use_lamports_unit: matches.is_present("lamports"),
        },
        signers,
    })
}

pub fn parse_decode_transaction(matches: &ArgMatches<'_>) -> Result<CliCommandInfo, CliError> {
    let blob = value_t_or_exit!(matches, "transaction", String);
    let binary_encoding = match matches.value_of("encoding").unwrap() {
        "base58" => TransactionBinaryEncoding::Base58,
        "base64" => TransactionBinaryEncoding::Base64,
        _ => unreachable!(),
    };

    let encoded_transaction = EncodedTransaction::Binary(blob, binary_encoding);
    if let Some(transaction) = encoded_transaction.decode() {
        Ok(CliCommandInfo::without_signers(
            CliCommand::DecodeTransaction(transaction),
        ))
    } else {
        Err(CliError::BadParameter(
            "Unable to decode transaction".to_string(),
        ))
    }
}

pub fn parse_create_address_with_seed(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let from_pubkey = pubkey_of_signer(matches, "from", wallet_manager)?;
    let signers = if from_pubkey.is_some() {
        vec![]
    } else {
        vec![default_signer.signer_from_path(matches, wallet_manager)?]
    };

    let program_id = resolve_derived_address_program_id(matches, "program_id").unwrap();

    let seed = matches.value_of("seed").unwrap().to_string();

    Ok(CliCommandInfo {
        command: CliCommand::CreateAddressWithSeed {
            from_pubkey,
            seed,
            program_id,
        },
        signers,
    })
}

fn parse_structured_seed(value: &str) -> Result<Vec<u8>, CliError> {
    let (prefix, value) = value
        .split_once(':')
        .ok_or_else(|| CliError::BadParameter("SEED".to_string()))?;

    let invalid_seed =
        |err: String| CliError::BadParameter(format!("Invalid seed {prefix}:{value}: {err}"));

    match prefix {
        "pubkey" => Ok(Pubkey::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_bytes()
            .to_vec()),
        "string" => Ok(value.as_bytes().to_vec()),
        "hex" => Ok(Vec::<u8>::from_hex(value).map_err(|err| invalid_seed(err.to_string()))?),
        "u8" => Ok(u8::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "u16le" => Ok(u16::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "u32le" => Ok(u32::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "u64le" => Ok(u64::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "u128le" => Ok(u128::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "i16le" => Ok(i16::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "i32le" => Ok(i32::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "i64le" => Ok(i64::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "i128le" => Ok(i128::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_le_bytes()
            .to_vec()),
        "u16be" => Ok(u16::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "u32be" => Ok(u32::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "u64be" => Ok(u64::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "u128be" => Ok(u128::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "i16be" => Ok(i16::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "i32be" => Ok(i32::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "i64be" => Ok(i64::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        "i128be" => Ok(i128::from_str(value)
            .map_err(|err| invalid_seed(err.to_string()))?
            .to_be_bytes()
            .to_vec()),
        _ => Err(CliError::BadParameter(format!(
            "Invalid seed prefix: {prefix}"
        ))),
    }
}

pub fn parse_find_program_derived_address(
    matches: &ArgMatches<'_>,
) -> Result<CliCommandInfo, CliError> {
    let program_id = resolve_derived_address_program_id(matches, "program_id")
        .ok_or_else(|| CliError::BadParameter("PROGRAM_ID".to_string()))?;
    let seeds = matches
        .values_of("seeds")
        .map(|seeds| {
            seeds
                .map(parse_structured_seed)
                .collect::<Result<Vec<_>, CliError>>()
        })
        .transpose()?
        .unwrap_or_default();

    Ok(CliCommandInfo::without_signers(
        CliCommand::FindProgramDerivedAddress { seeds, program_id },
    ))
}

pub fn parse_transfer(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let amount = SpendAmount::new_from_matches(matches, "amount")?;
    let to = pubkey_of_signer(matches, "to", wallet_manager)?.unwrap();
    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let no_wait = matches.is_present("no_wait");
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of_signer(matches, NONCE_ARG.name, wallet_manager)?;
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let (from, from_pubkey) = signer_of(matches, "from", wallet_manager)?;
    let allow_unfunded_recipient = matches.is_present("allow_unfunded_recipient");

    let mut bulk_signers = vec![fee_payer, from];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }

    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let derived_address_seed = matches
        .value_of("derived_address_seed")
        .map(|s| s.to_string());
    let derived_address_program_id =
        resolve_derived_address_program_id(matches, "derived_address_program_id");

    Ok(CliCommandInfo {
        command: CliCommand::Transfer {
            amount,
            to,
            sign_only,
            dump_transaction_message,
            allow_unfunded_recipient,
            no_wait,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            from: signer_info.index_of(from_pubkey).unwrap(),
            derived_address_seed,
            derived_address_program_id,
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_sign_offchain_message(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let version: u8 = value_of(matches, "version").unwrap();
    let message_text: String = value_of(matches, "message")
        .ok_or_else(|| CliError::BadParameter("MESSAGE".to_string()))?;
    let message = OffchainMessage::new(version, message_text.as_bytes())
        .map_err(|_| CliError::BadParameter("VERSION or MESSAGE".to_string()))?;

    Ok(CliCommandInfo {
        command: CliCommand::SignOffchainMessage { message },
        signers: vec![default_signer.signer_from_path(matches, wallet_manager)?],
    })
}

pub fn parse_verify_offchain_signature(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let version: u8 = value_of(matches, "version").unwrap();
    let message_text: String = value_of(matches, "message")
        .ok_or_else(|| CliError::BadParameter("MESSAGE".to_string()))?;
    let message = OffchainMessage::new(version, message_text.as_bytes())
        .map_err(|_| CliError::BadParameter("VERSION or MESSAGE".to_string()))?;

    let signer_pubkey = pubkey_of_signer(matches, "signer", wallet_manager)?;
    let signers = if signer_pubkey.is_some() {
        vec![]
    } else {
        vec![default_signer.signer_from_path(matches, wallet_manager)?]
    };

    let signature = value_of(matches, "signature")
        .ok_or_else(|| CliError::BadParameter("SIGNATURE".to_string()))?;

    Ok(CliCommandInfo {
        command: CliCommand::VerifyOffchainSignature {
            signer_pubkey,
            signature,
            message,
        },
        signers,
    })
}

pub async fn process_show_account(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    account_pubkey: &Pubkey,
    output_file: &Option<String>,
    use_lamports_unit: bool,
) -> ProcessResult {
    let account = rpc_client.get_account(account_pubkey).await?;
    let data = &account.data;
    let cli_account = CliAccount::new(account_pubkey, &account, use_lamports_unit);

    let mut account_string = config.output_format.formatted_string(&cli_account);

    match config.output_format {
        OutputFormat::Json | OutputFormat::JsonCompact => {
            if let Some(output_file) = output_file {
                let mut f = File::create(output_file)?;
                f.write_all(account_string.as_bytes())?;
                eprintln!("Wrote account to {output_file}");
            }
        }
        OutputFormat::Display | OutputFormat::DisplayVerbose => {
            if let Some(output_file) = output_file {
                let mut f = File::create(output_file)?;
                f.write_all(data)?;
                writeln!(&mut account_string)?;
                writeln!(&mut account_string, "Wrote account data to {output_file}")?;
            } else if !data.is_empty() {
                use pretty_hex::*;
                writeln!(&mut account_string, "{:?}", data.hex_dump())?;
            }
        }
        OutputFormat::DisplayQuiet => (),
    }

    Ok(account_string)
}

pub async fn process_airdrop(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    pubkey: &Option<Pubkey>,
    lamports: u64,
) -> ProcessResult {
    let pubkey = if let Some(pubkey) = pubkey {
        *pubkey
    } else {
        config.pubkey()?
    };
    writeln_stdout(format_args!(
        "Requesting airdrop of {}",
        build_balance_message(lamports, false, true),
    ))?;

    let pre_balance = rpc_client.get_balance(&pubkey).await?;

    match request_and_confirm_airdrop(rpc_client, config, &pubkey, lamports).await {
        Ok(signature) => {
            let signature_cli_message =
                log_instruction_custom_error::<SystemError>(Ok(signature), config)?;
            writeln_stdout(format_args!("{signature_cli_message}"))?;

            let current_balance = rpc_client.get_balance(&pubkey).await?;

            if current_balance < pre_balance.saturating_add(lamports) {
                writeln_stdout(format_args!("Balance unchanged"))?;
                writeln_stdout(format_args!(
                    "Run `solana confirm -v {signature:?}` for more info"
                ))?;
                Ok("".to_string())
            } else {
                Ok(build_balance_message(current_balance, false, true))
            }
        }
        Err(err) => log_instruction_custom_error::<SystemError>(Err(err), config).map_err(|err| {
            match web_faucet_url(&config.json_rpc_url, &pubkey) {
                Some(url) => format!(
                    "{err}\n\nThe CLI faucet is closed on this cluster. Request an airdrop \
                     at:\n{url}"
                )
                .into(),
                None => err,
            }
        }),
    }
}

fn web_faucet_url(json_rpc_url: &str, pubkey: &Pubkey) -> Option<String> {
    let cluster = if json_rpc_url.contains("testnet") {
        "testnet"
    } else if json_rpc_url.contains("devnet") {
        "devnet"
    } else {
        return None;
    };
    Some(format!(
        "https://faucet.solana.com/?walletAddress={pubkey}&cluster={cluster}"
    ))
}

pub async fn process_balance(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    pubkey: &Option<Pubkey>,
    use_lamports_unit: bool,
) -> ProcessResult {
    let pubkey = if let Some(pubkey) = pubkey {
        *pubkey
    } else {
        config.pubkey()?
    };
    let balance = rpc_client.get_balance(&pubkey).await?;
    let balance_output = CliBalance {
        lamports: balance,
        config: BuildBalanceMessageConfig {
            use_lamports_unit,
            show_unit: true,
            trim_trailing_zeros: true,
        },
    };

    Ok(config.output_format.formatted_string(&balance_output))
}

pub async fn process_confirm(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    signature: &Signature,
) -> ProcessResult {
    match rpc_client
        .get_signature_statuses_with_history(&[*signature])
        .await
    {
        Ok(status) => {
            let cli_transaction = if let Some(transaction_status) = &status.value[0] {
                let mut transaction = None;
                let mut get_transaction_error = None;
                if config.verbose {
                    match rpc_client
                        .get_transaction_with_config(
                            signature,
                            RpcTransactionConfig {
                                encoding: Some(UiTransactionEncoding::Base64),
                                commitment: Some(CommitmentConfig::confirmed()),
                                max_supported_transaction_version: Some(1),
                                min_context_slot: None,
                            },
                        )
                        .await
                    {
                        Ok(confirmed_transaction) => {
                            let EncodedConfirmedTransactionWithStatusMeta {
                                block_time,
                                slot,
                                transaction: transaction_with_meta,
                                ..
                            } = confirmed_transaction;

                            let decoded_transaction =
                                transaction_with_meta.transaction.decode().unwrap();
                            let json_transaction = json_encode_transaction(&decoded_transaction);

                            transaction = Some(CliTransaction {
                                transaction: json_transaction,
                                meta: transaction_with_meta.meta,
                                block_time,
                                slot: Some(slot),
                                decoded_transaction,
                                prefix: "  ".to_string(),
                                sigverify_status: vec![],
                            });
                        }
                        Err(err) => {
                            get_transaction_error = Some(format!("{err:?}"));
                        }
                    }
                }
                CliTransactionConfirmation {
                    confirmation_status: Some(transaction_status.confirmation_status()),
                    transaction,
                    get_transaction_error,
                    err: transaction_status.err.clone().map(Into::into),
                }
            } else {
                CliTransactionConfirmation {
                    confirmation_status: None,
                    transaction: None,
                    get_transaction_error: None,
                    err: None,
                }
            };
            Ok(config.output_format.formatted_string(&cli_transaction))
        }
        Err(err) => Err(CliError::RpcRequestError(format!("Unable to confirm: {err}")).into()),
    }
}

pub fn process_decode_transaction(
    config: &CliConfig<'_>,
    transaction: &VersionedTransaction,
) -> ProcessResult {
    let sigverify_status = CliSignatureVerificationStatus::verify_transaction(transaction);
    let decode_transaction = CliTransaction {
        decoded_transaction: transaction.clone(),
        transaction: json_encode_transaction(transaction),
        meta: None,
        block_time: None,
        slot: None,
        prefix: "".to_string(),
        sigverify_status,
    };
    Ok(config.output_format.formatted_string(&decode_transaction))
}

pub fn process_create_address_with_seed(
    config: &CliConfig<'_>,
    from_pubkey: Option<&Pubkey>,
    seed: &str,
    program_id: &Pubkey,
) -> ProcessResult {
    let from_pubkey = if let Some(pubkey) = from_pubkey {
        *pubkey
    } else {
        config.pubkey()?
    };
    let address = Pubkey::create_with_seed(&from_pubkey, seed, program_id)?;
    Ok(address.to_string())
}

pub fn process_find_program_derived_address(
    config: &CliConfig<'_>,
    seeds: &[Vec<u8>],
    program_id: &Pubkey,
) -> ProcessResult {
    let seeds_slice = seeds.iter().map(|x| &x[..]).collect::<Vec<_>>();
    let (address, bump_seed) = Pubkey::find_program_address(&seeds_slice[..], program_id);
    let result = CliFindProgramDerivedAddress {
        address: address.to_string(),
        seeds: seeds.to_owned(),
        bump_seed,
    };
    Ok(config.output_format.formatted_string(&result))
}

#[allow(clippy::too_many_arguments)]
pub async fn process_transfer(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    amount: SpendAmount,
    to: &Pubkey,
    from: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    allow_unfunded_recipient: bool,
    no_wait: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<&Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    derived_address_seed: Option<String>,
    derived_address_program_id: Option<&Pubkey>,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let from = config.signers[from];
    let mut from_pubkey = from.pubkey();

    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    if !sign_only && !allow_unfunded_recipient {
        let recipient_balance = rpc_client
            .get_balance_with_commitment(to, config.commitment)
            .await?
            .value;
        if recipient_balance == 0 {
            return Err(format!(
                "The recipient address ({to}) is not funded. Add `--allow-unfunded-recipient` to \
                 complete the transfer "
            )
            .into());
        }
    }

    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let derived_parts = derived_address_seed.zip(derived_address_program_id);
    let with_seed = if let Some((seed, program_id)) = derived_parts {
        let base_pubkey = from_pubkey;
        from_pubkey = Pubkey::create_with_seed(&base_pubkey, &seed, program_id)?;
        Some((base_pubkey, seed, program_id, from_pubkey))
    } else {
        None
    };

    let compute_unit_limit = if nonce_account.is_some() {
        ComputeUnitLimit::Default
    } else {
        ComputeUnitLimit::Simulated
    };
    let build_message = |lamports| {
        let ixs = if let Some((base_pubkey, seed, program_id, from_pubkey)) = with_seed.as_ref() {
            MessageBuilder::new(vec![system_instruction::transfer_with_seed(
                from_pubkey,
                base_pubkey,
                seed.clone(),
                program_id,
                to,
                lamports,
            )])
            .with_memo(memo)
            .with_compute_unit_config(&ComputeUnitConfig {
                compute_unit_price,
                compute_unit_limit,
            })
        } else {
            MessageBuilder::new(vec![system_instruction::transfer(
                &from_pubkey,
                to,
                lamports,
            )])
            .with_memo(memo)
            .with_compute_unit_config(&ComputeUnitConfig {
                compute_unit_price,
                compute_unit_limit,
            })
        };

        if let Some(nonce_account) = &nonce_account {
            ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
                .build(&fee_payer.pubkey())
        } else {
            ixs.build(&fee_payer.pubkey())
        }
    };

    let (message, _) = resolve_spend_tx_and_check_account_balances(
        rpc_client,
        sign_only,
        amount,
        &recent_blockhash,
        &from_pubkey,
        &fee_payer.pubkey(),
        &ComputeUnitConfig {
            compute_unit_limit,
            compute_unit_price,
        },
        build_message,
        config.commitment,
    )
    .await?;

    if !sign_only && let Some(nonce_account) = &nonce_account {
        let nonce_account =
            solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                rpc_client,
                nonce_account,
                config.commitment,
            )
            .await?;
        check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
    }

    let tx =
        message_into_signed_transaction(message, &config.signers, recent_blockhash, sign_only)?;
    if sign_only {
        return_signers_with_config(
            &tx,
            &config.output_format,
            &ReturnSignersConfig {
                dump_transaction_message,
            },
        )
    } else {
        let result = if no_wait {
            rpc_client
                .send_transaction_with_config(&tx, config.send_transaction_config)
                .await
        } else {
            rpc_client
                .send_and_confirm_transaction_with_spinner_and_config(
                    &tx,
                    config.commitment,
                    config.send_transaction_config,
                )
                .await
        };
        log_instruction_custom_error::<SystemError>(result, config)
    }
}

pub fn process_sign_offchain_message(
    config: &CliConfig<'_>,
    message: &OffchainMessage,
) -> ProcessResult {
    Ok(message.sign(config.signers[0])?.to_string())
}

pub fn process_verify_offchain_signature(
    config: &CliConfig<'_>,
    signer_pubkey: &Option<Pubkey>,
    signature: &Signature,
    message: &OffchainMessage,
) -> ProcessResult {
    let signer = if let Some(pubkey) = signer_pubkey {
        *pubkey
    } else {
        config.signers[0].pubkey()
    };

    if message.verify(&signer, signature)? {
        Ok("Signature is valid".to_string())
    } else {
        Err(CliError::InvalidSignature.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_show_account_json_with_output_file() {
        use {serde_json::json, solana_rpc_client_api::request::RpcRequest};

        let pubkey = Pubkey::new_unique();
        let account = CliAccount::new(&pubkey, &solana_account::Account::default(), false);
        let response = json!({"context": {"slot": 1}, "value": account.keyed_account.account});
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = Some(file.path().to_str().unwrap().to_owned());
        for output_format in [OutputFormat::Json, OutputFormat::JsonCompact] {
            let rpc_client = RpcClient::new_mock_with_mocks(
                String::new(),
                std::collections::HashMap::from([(RpcRequest::GetAccountInfo, response.clone())]),
            );
            let config = CliConfig {
                output_format,
                ..CliConfig::default()
            };
            let output = process_show_account(&rpc_client, &config, &pubkey, &path, false)
                .await
                .unwrap();
            assert_eq!(output, std::fs::read_to_string(file.path()).unwrap());
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&output).unwrap(),
                json!(account)
            );
        }
    }

    #[test]
    fn test_web_faucet_url() {
        let pubkey = Pubkey::new_unique();
        let expected = |cluster: &str| {
            Some(format!(
                "https://faucet.solana.com/?walletAddress={pubkey}&cluster={cluster}"
            ))
        };

        assert_eq!(
            web_faucet_url("https://api.devnet.solana.com", &pubkey),
            expected("devnet")
        );
        assert_eq!(
            web_faucet_url("https://api.testnet.solana.com", &pubkey),
            expected("testnet")
        );
        assert_eq!(
            web_faucet_url("https://api.mainnet.solana.com", &pubkey),
            None
        );
        assert_eq!(web_faucet_url("http://localhost:8899", &pubkey), None);
    }
}
