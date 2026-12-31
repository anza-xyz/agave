use {
    crate::{
        checks::{check_account_for_fee_with_commitment, check_unique_pubkeys},
        cli::{
            CliCommand, CliCommandInfo, CliConfig, CliError, ProcessResult,
            log_instruction_custom_error, message_into_signed_transaction,
        },
        compute_budget::{ComputeUnitConfig, simulate_and_update_compute_unit_limit},
        feature::get_feature_is_active,
        message_builder::MessageBuilder,
        nonce::check_nonce_account,
        spend_utils::{
            SpendAmount, resolve_spend_tx_and_check_account_balances,
            resolve_spend_tx_and_check_account_balances_with_reserve,
        },
        stake::check_current_authority,
    },
    agave_feature_set::{
        alpenglow, bls_pubkey_management_in_vote_account, enable_pq_finalization_key_registration,
        vote_account_initialize_v2,
    },
    agave_votor_messages::consensus_message::BLS_KEYPAIR_DERIVE_SEED,
    clap::{App, Arg, ArgMatches, SubCommand, value_t_or_exit},
    ml_dsa::{Keypair as _, MlDsa44, SigningKey},
    solana_account::Account,
    solana_bls_signatures::keypair::Keypair as BLSKeypair,
    solana_clap_utils::{
        compute_budget::{COMPUTE_UNIT_PRICE_ARG, ComputeUnitLimit, compute_unit_price_arg},
        fee_payer::{FEE_PAYER_ARG, fee_payer_arg},
        input_parsers::*,
        input_validators::*,
        keypair::{DefaultSigner, SignerIndex},
        memo::{MEMO_ARG, memo_arg},
        nonce::*,
        offline::*,
    },
    solana_cli_output::{
        CliVoteAccount, ReturnSignersConfig, VotesObserved, display::build_balance_message,
        get_epoch_history, return_signers_with_config,
    },
    solana_commitment_config::CommitmentConfig,
    solana_feature_gate_interface::from_account,
    solana_instruction::Instruction,
    solana_pubkey::Pubkey,
    solana_remote_wallet::remote_wallet::RemoteWalletManager,
    solana_rpc_client::nonblocking::rpc_client::RpcClient,
    solana_rpc_client_api::config::RpcGetVoteAccountsConfig,
    solana_rpc_client_nonce_utils::nonblocking::blockhash_query::BlockhashQuery,
    solana_runtime_transaction::transaction_limits::MAX_V1_TRANSACTION_SIZE,
    solana_system_interface::error::SystemError,
    solana_transaction::versioned::VersionedTransaction,
    solana_vote_interface::{
        error::VoteError,
        instruction::{
            self as vote_instruction, CommissionKind, CreateVoteAccountConfig, withdraw,
        },
        state::{
            BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE,
            ML_DSA_44_POP_CONTEXT, RegisterMlDsa44PubkeyArgs, VoteAuthorize, VoteInit, VoteInitV2,
            VoteStateV4, VoterWithBLSArgs, generate_bls_pop_message,
            generate_ml_dsa_44_pop_message,
        },
    },
    std::{fs::File, rc::Rc},
    zeroize::Zeroize,
};

// The following is inlined from solana-vote-program
fn create_bls_proof_of_possession(
    vote_account_pubkey: &Pubkey,
    bls_keypair: &BLSKeypair,
) -> (
    [u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
    [u8; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
) {
    let bls_pubkey_bytes = bls_keypair.public.to_bytes_compressed();
    let message = generate_bls_pop_message(vote_account_pubkey);

    let proof_of_possession = bls_keypair.proof_of_possession(Some(&message));
    let proof_of_possession_bytes = proof_of_possession.to_bytes_compressed();

    (bls_pubkey_bytes, proof_of_possession_bytes)
}

fn ml_dsa_44_registration_args(
    vote_account: &Pubkey,
    keypair_path: &str,
) -> Result<RegisterMlDsa44PubkeyArgs, CliError> {
    let file = File::open(keypair_path).map_err(|err| {
        CliError::BadParameter(format!(
            "Cannot open ML-DSA-44 key file {keypair_path}: {err}"
        ))
    })?;
    let mut seed: [u8; 32] = serde_json::from_reader(file).map_err(|_| {
        CliError::BadParameter(format!(
            "Invalid ML-DSA-44 key file {keypair_path}. Expected a 32-byte JSON seed from \
             solana-keygen ml-dsa-44"
        ))
    })?;
    let key = SigningKey::<MlDsa44>::from_seed((&seed).into());
    seed.zeroize();
    let public_key = key.verifying_key().encode().into();
    let message = generate_ml_dsa_44_pop_message(vote_account, &public_key);
    // Offline signers must be able to reproduce exactly the same transaction.
    let signature = key
        .expanded_key()
        .sign_deterministic(&message, ML_DSA_44_POP_CONTEXT)
        .map_err(|_| CliError::InvalidSignature)?;
    Ok(RegisterMlDsa44PubkeyArgs {
        public_key,
        proof_of_possession: signature.encode().into(),
    })
}

pub trait VoteSubCommands {
    fn vote_subcommands(self) -> Self;
}

fn ml_dsa_44_subcommand(name: &'static str) -> App<'static, 'static> {
    SubCommand::with_name(name)
        .arg(pubkey!(
            Arg::with_name("vote_account_pubkey")
                .index(1)
                .value_name("VOTE_ACCOUNT_ADDRESS")
                .required(true),
            "Vote account to update."
        ))
        .arg(
            Arg::with_name("authorized_withdrawer")
                .long("authorized-withdrawer")
                .value_name("AUTHORIZED_KEYPAIR")
                .takes_value(true)
                .validator(is_valid_signer)
                .help("Authorized withdrawer [default: cli config keypair]"),
        )
        .offline_args()
        .nonce_args(false)
        .arg(memo_arg())
        .arg(compute_unit_price_arg())
}

// All public clusters use 200ms slots and have Alpenglow activated.
const VAT_TO_BURN_PER_EPOCH: u64 = 800_000_000;

impl VoteSubCommands for App<'_, '_> {
    fn vote_subcommands(self) -> Self {
        self.subcommand(
            SubCommand::with_name("create-vote-account")
                .about("Create a vote account")
                .arg(
                    Arg::with_name("vote_account")
                        .index(1)
                        .value_name("ACCOUNT_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Vote account keypair to create"),
                )
                .arg(
                    Arg::with_name("identity_account")
                        .index(2)
                        .value_name("IDENTITY_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Keypair of validator that will vote with this account"),
                )
                .arg(pubkey!(
                    Arg::with_name("authorized_withdrawer")
                        .index(3)
                        .value_name("WITHDRAWER_PUBKEY")
                        .takes_value(true)
                        .required(true)
                        .long("authorized-withdrawer"),
                    "Authorized withdrawer."
                ))
                .arg(
                    Arg::with_name("commission")
                        .long("commission")
                        .value_name("PERCENTAGE")
                        .takes_value(true)
                        .help(
                            "The commission taken on reward redemption (0-100). Only valid for \
                             VoteInit (v1). Cannot be used with --use-v2-instruction. [default: \
                             100]",
                        ),
                )
                .arg(pubkey!(
                    Arg::with_name("authorized_voter")
                        .long("authorized-voter")
                        .value_name("VOTER_PUBKEY"),
                    "Authorized voter [default: validator identity pubkey]."
                ))
                // SIMD-0464 VoteInitV2 arguments.
                .arg(
                    Arg::with_name("use_v2_instruction")
                        .long("use-v2-instruction")
                        .takes_value(false)
                        .help(
                            "Force use of VoteInitV2 (SIMD-0464). Required in sign-only mode \
                             after feature activation. In normal mode, instruction version is \
                             auto-detected based on feature status.",
                        ),
                )
                .arg(
                    Arg::with_name("inflation_rewards_commission_bps")
                        .long("inflation-rewards-commission-bps")
                        .value_name("BASIS_POINTS")
                        .takes_value(true)
                        .validator(is_valid_basis_points)
                        .help(
                            "Commission rate in basis points (0-10000) for inflation rewards. 100 \
                             basis points = 1%. Only valid with VoteInitV2 (--use-v2-instruction \
                             or when SIMD-0464 feature is active). [default: 10000 (100%)]",
                        ),
                )
                .arg(pubkey!(
                    Arg::with_name("inflation_rewards_collector")
                        .long("inflation-rewards-collector")
                        .value_name("COLLECTOR_PUBKEY")
                        .takes_value(true),
                    "Account to collect inflation rewards commission. Only valid with VoteInitV2 \
                     (--use-v2-instruction or when SIMD-0464 feature is active). [default: vote \
                     account address]"
                ))
                .arg(
                    Arg::with_name("block_revenue_commission_bps")
                        .long("block-revenue-commission-bps")
                        .value_name("BASIS_POINTS")
                        .takes_value(true)
                        .validator(is_valid_basis_points)
                        .help(
                            "Commission rate in basis points (0-10000) for block revenue. 100 \
                             basis points = 1%. Only valid with VoteInitV2 (--use-v2-instruction \
                             or when SIMD-0464 feature is active). [default: 10000 (100%)]",
                        ),
                )
                .arg(pubkey!(
                    Arg::with_name("block_revenue_collector")
                        .long("block-revenue-collector")
                        .value_name("COLLECTOR_PUBKEY")
                        .takes_value(true),
                    "Account to collect block revenue commission. Only valid with VoteInitV2 \
                     (--use-v2-instruction or when SIMD-0464 feature is active). [default: \
                     identity account address]"
                ))
                .arg(
                    Arg::with_name("allow_unsafe_authorized_withdrawer")
                        .long("allow-unsafe-authorized-withdrawer")
                        .takes_value(false)
                        .help(
                            "Allow an authorized withdrawer pubkey to be identical to the \
                             validator identity account pubkey or vote account pubkey, which is \
                             normally an unsafe configuration and should be avoided.",
                        ),
                )
                .arg(
                    Arg::with_name("seed")
                        .long("seed")
                        .value_name("STRING")
                        .takes_value(true)
                        .help(
                            "Seed for address generation; if specified, the resulting account \
                             will be at a derived address of the VOTE ACCOUNT pubkey",
                        ),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-authorize-voter")
                .about("Authorize a new vote signing keypair for the given vote account")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account in which to set the authorized voter."
                ))
                .arg(
                    Arg::with_name("authorized")
                        .index(2)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Current authorized vote signer."),
                )
                .arg(pubkey!(
                    Arg::with_name("new_authorized_pubkey")
                        .index(3)
                        .value_name("NEW_AUTHORIZED_PUBKEY")
                        .required(true),
                    "New authorized vote signer."
                ))
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-authorize-withdrawer")
                .about("Authorize a new withdraw signing keypair for the given vote account")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account in which to set the authorized withdrawer."
                ))
                .arg(
                    Arg::with_name("authorized")
                        .index(2)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Current authorized withdrawer."),
                )
                .arg(pubkey!(
                    Arg::with_name("new_authorized_pubkey")
                        .index(3)
                        .value_name("AUTHORIZED_PUBKEY")
                        .required(true),
                    "New authorized withdrawer."
                ))
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-authorize-voter-checked")
                .about(
                    "Authorize a new vote signing keypair for the given vote account, checking \
                     the new authority as a signer",
                )
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account in which to set the authorized voter."
                ))
                .arg(
                    Arg::with_name("authorized")
                        .index(2)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Current authorized vote signer."),
                )
                .arg(
                    Arg::with_name("new_authorized")
                        .index(3)
                        .value_name("NEW_AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("New authorized vote signer."),
                )
                .arg(
                    Arg::with_name("use_v2_instruction")
                        .long("use-v2-instruction")
                        .takes_value(false)
                        .help(
                            "Force BLS key derivation (SIMD-0387). Required in sign-only mode \
                             after feature activation. In normal mode, BLS usage is auto-detected \
                             based on feature status.",
                        ),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-authorize-withdrawer-checked")
                .about(
                    "Authorize a new withdraw signing keypair for the given vote account, \
                     checking the new authority as a signer",
                )
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account in which to set the authorized withdrawer."
                ))
                .arg(
                    Arg::with_name("authorized")
                        .index(2)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Current authorized withdrawer."),
                )
                .arg(
                    Arg::with_name("new_authorized")
                        .index(3)
                        .value_name("NEW_AUTHORIZED_KEYPAIR")
                        .required(true)
                        .validator(is_valid_signer)
                        .help("New authorized withdrawer."),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-update-validator")
                .about("Update the vote account's validator identity")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account to update."
                ))
                .arg(
                    Arg::with_name("new_identity_account")
                        .index(2)
                        .value_name("IDENTITY_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Keypair of new validator that will vote with this account"),
                )
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .index(3)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer keypair"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-update-commission")
                .about("Update the vote account's commission")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account to update."
                ))
                .arg(
                    Arg::with_name("commission")
                        .index(2)
                        .value_name("PERCENTAGE")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_percentage)
                        .help("The new commission"),
                )
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .index(3)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer keypair"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-update-commission-bps")
                .about("Update the vote account's commission in basis points")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account to update."
                ))
                .arg(
                    Arg::with_name("commission_kind")
                        .index(2)
                        .value_name("COMMISSION_KIND")
                        .takes_value(true)
                        .required(true)
                        .possible_values(&["inflation-rewards", "block-revenue"])
                        .help("Which commission kind to update"),
                )
                .arg(
                    Arg::with_name("commission_bps")
                        .index(3)
                        .value_name("BASIS_POINTS")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_basis_points)
                        .help("The new commission in basis points (0-10000)"),
                )
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .index(4)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer keypair"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-update-commission-collector")
                .about(
                    "Update the vote account's commission collector for inflation rewards or \
                     block revenue",
                )
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account to update."
                ))
                .arg(
                    Arg::with_name("commission_kind")
                        .index(2)
                        .value_name("COMMISSION_KIND")
                        .takes_value(true)
                        .required(true)
                        .possible_values(&["inflation-rewards", "block-revenue"])
                        .help("Which commission collector to update"),
                )
                .arg(pubkey!(
                    Arg::with_name("new_collector")
                        .index(3)
                        .value_name("COLLECTOR_PUBKEY")
                        .required(true),
                    "Account that will collect the commission."
                ))
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .index(4)
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer keypair"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            ml_dsa_44_subcommand("vote-register-ml-dsa-44")
                .about(
                    "Register or replace the vote account's ML-DSA-44 finalization key \
                     (SIMD-0772). The authorized withdrawer pays the transaction fee and \
                     registration rent. Only one signer fits in the transaction",
                )
                .arg(
                    Arg::with_name("ml_dsa_44_keypair")
                        .index(2)
                        .value_name("ML_DSA_44_KEYPAIR")
                        .required(true)
                        .help("Path to the secret seed file from solana-keygen ml-dsa-44"),
                ),
        )
        .subcommand(
            ml_dsa_44_subcommand("vote-unregister-ml-dsa-44")
                .about(
                    "Unregister the vote account's ML-DSA-44 finalization key and refund the \
                     registration account balance (SIMD-0772)",
                )
                .arg(pubkey!(
                    Arg::with_name("recipient")
                        .index(2)
                        .value_name("RECIPIENT_ADDRESS")
                        .required(true),
                    "Recipient of the registration account balance."
                ))
                .arg(fee_payer_arg()),
        )
        .subcommand(
            SubCommand::with_name("vote-account")
                .about("Show the contents of a vote account")
                .alias("show-vote-account")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account."
                ))
                .arg(
                    Arg::with_name("lamports")
                        .long("lamports")
                        .takes_value(false)
                        .help("Display balance in lamports instead of SOL"),
                )
                .arg(
                    Arg::with_name("with_rewards")
                        .long("with-rewards")
                        .takes_value(false)
                        .help("Display inflation rewards"),
                )
                .arg(
                    Arg::with_name("csv")
                        .long("csv")
                        .takes_value(false)
                        .help("Format rewards in a CSV table"),
                )
                .arg(
                    Arg::with_name("starting_epoch")
                        .long("starting-epoch")
                        .takes_value(true)
                        .value_name("NUM")
                        .requires("with_rewards")
                        .help("Start displaying from epoch NUM"),
                )
                .arg(
                    Arg::with_name("num_rewards_epochs")
                        .long("num-rewards-epochs")
                        .takes_value(true)
                        .value_name("NUM")
                        .validator(|s| is_within_range(s, 1..=50))
                        .default_value_if("with_rewards", None, "1")
                        .requires("with_rewards")
                        .help(
                            "Display rewards for NUM recent epochs, max 10 [default: latest epoch \
                             only]",
                        ),
                ),
        )
        .subcommand(
            SubCommand::with_name("withdraw-from-vote-account")
                .about("Withdraw lamports from a vote account into a specified account")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account from which to withdraw."
                ))
                .arg(pubkey!(
                    Arg::with_name("destination_account_pubkey")
                        .index(2)
                        .value_name("RECIPIENT_ADDRESS")
                        .required(true),
                    "The recipient of withdrawn SOL."
                ))
                .arg(
                    Arg::with_name("amount")
                        .index(3)
                        .value_name("AMOUNT")
                        .takes_value(true)
                        .required(true)
                        .validator(is_amount_or_all)
                        .help(
                            "The amount to withdraw, in SOL; accepts keyword ALL, which for this \
                             command leaves the rent-exempt minimum, any rewards pending \
                             distribution to delegators, and enough SOL for the next Validator \
                             Admission Ticket (VAT) burn, unless --allow-vat-withdrawal is set",
                        ),
                )
                .arg(
                    Arg::with_name("allow_vat_withdrawal")
                        .long("allow-vat-withdrawal")
                        .takes_value(false)
                        .help(
                            "Bypass the CLI's Validator Admission Ticket (VAT) reserve check, \
                             allowing the requested amount to include the VAT reserve. This may \
                             make the vote account ineligible for validator admission, or an \
                             exact full-balance withdrawal may close it. This flag is required \
                             with --sign-only because the balance cannot be checked offline",
                        ),
                )
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .long("authorized-withdrawer")
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer [default: cli config keypair]"),
                )
                .offline_args()
                .nonce_args(false)
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
        .subcommand(
            SubCommand::with_name("close-vote-account")
                .about("Close a vote account and withdraw all funds remaining")
                .arg(pubkey!(
                    Arg::with_name("vote_account_pubkey")
                        .index(1)
                        .value_name("VOTE_ACCOUNT_ADDRESS")
                        .required(true),
                    "Vote account to be closed."
                ))
                .arg(pubkey!(
                    Arg::with_name("destination_account_pubkey")
                        .index(2)
                        .value_name("RECIPIENT_ADDRESS")
                        .required(true),
                    "The recipient of all withdrawn SOL."
                ))
                .arg(
                    Arg::with_name("authorized_withdrawer")
                        .long("authorized-withdrawer")
                        .value_name("AUTHORIZED_KEYPAIR")
                        .takes_value(true)
                        .validator(is_valid_signer)
                        .help("Authorized withdrawer [default: cli config keypair]"),
                )
                .arg(fee_payer_arg())
                .arg(memo_arg())
                .arg(compute_unit_price_arg()),
        )
    }
}

pub fn parse_create_vote_account(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let (vote_account, vote_account_pubkey) = signer_of(matches, "vote_account", wallet_manager)?;
    let seed = matches.value_of("seed").map(|s| s.to_string());
    let (identity_account, identity_pubkey) =
        signer_of(matches, "identity_account", wallet_manager)?;
    let authorized_voter = pubkey_of_signer(matches, "authorized_voter", wallet_manager)?;
    let authorized_withdrawer =
        pubkey_of_signer(matches, "authorized_withdrawer", wallet_manager)?.unwrap();
    let allow_unsafe = matches.is_present("allow_unsafe_authorized_withdrawer");
    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of_signer(matches, NONCE_ARG.name, wallet_manager)?;
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    // VoteInit (v1) args.
    let commission: Option<u8> = value_of(matches, "commission");

    // VoteInitV2 args (SIMD-0464).
    let use_v2_instruction = matches.is_present("use_v2_instruction");
    let inflation_rewards_commission_bps: Option<u16> =
        value_of(matches, "inflation_rewards_commission_bps");
    let inflation_rewards_collector =
        pubkey_of_signer(matches, "inflation_rewards_collector", wallet_manager)?;
    let block_revenue_commission_bps: Option<u16> =
        value_of(matches, "block_revenue_commission_bps");
    let block_revenue_collector =
        pubkey_of_signer(matches, "block_revenue_collector", wallet_manager)?;

    // Check for argument conflicts.
    // --commission is only allowed with VoteInitV2 when no VoteInitV2-specific
    // arguments have been provided, including --use-v2-instruction.
    let has_v2_args = use_v2_instruction
        || inflation_rewards_commission_bps.is_some()
        || inflation_rewards_collector.is_some()
        || block_revenue_commission_bps.is_some()
        || block_revenue_collector.is_some();

    if commission.is_some() && has_v2_args {
        return Err(CliError::BadParameter(
            "--commission cannot be used with --use-v2-instruction or VoteInitV2 arguments \
             (--inflation-rewards-commission-bps, --inflation-rewards-collector, \
             --block-revenue-commission-bps, --block-revenue-collector). For VoteInitV2, use \
             --inflation-rewards-commission-bps instead."
                .to_owned(),
        ));
    }

    if !allow_unsafe {
        if authorized_withdrawer == vote_account_pubkey.unwrap() {
            return Err(CliError::BadParameter(
                "Authorized withdrawer pubkey is identical to vote account pubkey, an unsafe \
                 configuration"
                    .to_owned(),
            ));
        }
        if authorized_withdrawer == identity_pubkey.unwrap() {
            return Err(CliError::BadParameter(
                "Authorized withdrawer pubkey is identical to identity account pubkey, an unsafe \
                 configuration"
                    .to_owned(),
            ));
        }
    }

    let mut bulk_signers = vec![fee_payer, vote_account, identity_account];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::CreateVoteAccount {
            vote_account: signer_info.index_of(vote_account_pubkey).unwrap(),
            seed,
            identity_account: signer_info.index_of(identity_pubkey).unwrap(),
            authorized_voter,
            authorized_withdrawer,
            commission,
            use_v2_instruction,
            inflation_rewards_commission_bps,
            inflation_rewards_collector,
            block_revenue_commission_bps,
            block_revenue_collector,
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_vote_authorize(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
    vote_authorize: VoteAuthorize,
    checked: bool,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let (authorized, authorized_pubkey) = signer_of(matches, "authorized", wallet_manager)?;

    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let use_v2_instruction = matches.is_present("use_v2_instruction");
    if use_v2_instruction && vote_authorize != VoteAuthorize::Voter {
        return Err(CliError::BadParameter(
            "--use-v2-instruction is only supported for voter authorization".to_owned(),
        ));
    }

    let mut bulk_signers = vec![fee_payer, authorized];

    let new_authorized_pubkey = if checked {
        let (new_authorized_signer, new_authorized_pubkey) =
            signer_of(matches, "new_authorized", wallet_manager)?;
        bulk_signers.push(new_authorized_signer);
        new_authorized_pubkey.unwrap()
    } else {
        pubkey_of_signer(matches, "new_authorized_pubkey", wallet_manager)?.unwrap()
    };
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::VoteAuthorize {
            vote_account_pubkey,
            new_authorized_pubkey,
            vote_authorize,
            use_v2_instruction,
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            authorized: signer_info.index_of(authorized_pubkey).unwrap(),
            new_authorized: if checked {
                signer_info.index_of(Some(new_authorized_pubkey))
            } else {
                None
            },
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_vote_update_validator(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let (new_identity_account, new_identity_pubkey) =
        signer_of(matches, "new_identity_account", wallet_manager)?;
    let (authorized_withdrawer, authorized_withdrawer_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;

    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let mut bulk_signers = vec![fee_payer, authorized_withdrawer, new_identity_account];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::VoteUpdateValidator {
            vote_account_pubkey,
            new_identity_account: signer_info.index_of(new_identity_pubkey).unwrap(),
            withdraw_authority: signer_info.index_of(authorized_withdrawer_pubkey).unwrap(),
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_vote_update_commission(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let (authorized_withdrawer, authorized_withdrawer_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;
    let commission = value_t_or_exit!(matches, "commission", u8);

    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let mut bulk_signers = vec![fee_payer, authorized_withdrawer];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::VoteUpdateCommission {
            vote_account_pubkey,
            commission,
            withdraw_authority: signer_info.index_of(authorized_withdrawer_pubkey).unwrap(),
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_vote_update_commission_bps(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let commission_kind = match matches.value_of("commission_kind").unwrap() {
        "inflation-rewards" => CommissionKind::InflationRewards,
        "block-revenue" => CommissionKind::BlockRevenue,
        kind => unreachable!("unexpected commission kind: {kind}"),
    };
    let commission_bps = value_t_or_exit!(matches, "commission_bps", u16);
    let (authorized_withdrawer, authorized_withdrawer_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;

    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let mut bulk_signers = vec![fee_payer, authorized_withdrawer];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::VoteUpdateCommissionBps {
            vote_account_pubkey,
            commission_kind,
            commission_bps,
            withdraw_authority: signer_info.index_of(authorized_withdrawer_pubkey).unwrap(),
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_vote_update_commission_collector(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let commission_kind = match matches.value_of("commission_kind").unwrap() {
        "inflation-rewards" => CommissionKind::InflationRewards,
        "block-revenue" => CommissionKind::BlockRevenue,
        kind => unreachable!("unexpected commission kind: {kind}"),
    };
    let new_collector = pubkey_of_signer(matches, "new_collector", wallet_manager)?.unwrap();
    let (authorized_withdrawer, authorized_withdrawer_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;

    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let mut bulk_signers = vec![fee_payer, authorized_withdrawer];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::VoteUpdateCommissionCollector {
            vote_account_pubkey,
            commission_kind,
            new_collector,
            withdraw_authority: signer_info.index_of(authorized_withdrawer_pubkey).unwrap(),
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

#[derive(Debug, PartialEq)]
enum MlDsa44Action {
    Register { keypair_path: String },
    Unregister { recipient: Pubkey },
}

#[derive(Debug, PartialEq)]
pub struct VoteMlDsa44Command {
    vote_account_pubkey: Pubkey,
    action: MlDsa44Action,
    withdraw_authority: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
}

pub(crate) fn parse_vote_ml_dsa_44(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let (withdraw_authority, withdraw_authority_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;
    let mut signers = vec![withdraw_authority];
    let (action, fee_payer_pubkey) = if let Some(path) = matches.value_of("ml_dsa_44_keypair") {
        // The registration instruction alone is 3736 bytes. A separate payer's
        // address and signature would exceed the V1 transaction size limit.
        (
            MlDsa44Action::Register {
                keypair_path: path.to_owned(),
            },
            withdraw_authority_pubkey,
        )
    } else {
        let recipient = pubkey_of_signer(matches, "recipient", wallet_manager)?.unwrap();
        let (registration, _) =
            vote_instruction::derive_ml_dsa_44_pubkey_address(&vote_account_pubkey);
        check_unique_pubkeys(
            (&registration, "registration account".to_string()),
            (&recipient, "recipient".to_string()),
        )?;
        let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
        signers.push(fee_payer);
        (MlDsa44Action::Unregister { recipient }, fee_payer_pubkey)
    };
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    if nonce_account.is_some() {
        signers.push(nonce_authority);
    }
    let signer_info = default_signer.generate_unique_signers(signers, matches, wallet_manager)?;
    Ok(CliCommandInfo {
        command: CliCommand::VoteMlDsa44(VoteMlDsa44Command {
            vote_account_pubkey,
            action,
            withdraw_authority: signer_info.index_of(withdraw_authority_pubkey).unwrap(),
            sign_only: matches.is_present(SIGN_ONLY_ARG.name),
            dump_transaction_message: matches.is_present(DUMP_TRANSACTION_MESSAGE.name),
            blockhash_query: BlockhashQuery::new_from_matches(matches),
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo: matches.value_of(MEMO_ARG.name).map(String::from),
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price: value_of(matches, COMPUTE_UNIT_PRICE_ARG.name),
        }),
        signers: signer_info.signers,
    })
}

pub fn parse_vote_get_account_command(
    matches: &ArgMatches<'_>,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let use_lamports_unit = matches.is_present("lamports");
    let use_csv = matches.is_present("csv");
    let with_rewards = if matches.is_present("with_rewards") {
        Some(value_of(matches, "num_rewards_epochs").unwrap())
    } else {
        None
    };
    let starting_epoch = value_of(matches, "starting_epoch");
    Ok(CliCommandInfo::without_signers(
        CliCommand::ShowVoteAccount {
            pubkey: vote_account_pubkey,
            use_lamports_unit,
            use_csv,
            with_rewards,
            starting_epoch,
        },
    ))
}

pub fn parse_withdraw_from_vote_account(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let sign_only = matches.is_present(SIGN_ONLY_ARG.name);
    let allow_vat_withdrawal = matches.is_present("allow_vat_withdrawal");
    if sign_only && !allow_vat_withdrawal {
        return Err(CliError::BadParameter(
            "--allow-vat-withdrawal is required with --sign-only because the vote account balance \
             and VAT reserve cannot be checked offline"
                .to_string(),
        ));
    }

    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let destination_account_pubkey =
        pubkey_of_signer(matches, "destination_account_pubkey", wallet_manager)?.unwrap();
    let mut withdraw_amount = SpendAmount::new_from_matches(matches, "amount")?;
    // As a safeguard for running validators, `ALL` retains rent and pending delegator rewards.
    // The VAT reserve is added while resolving the amount unless the VAT withdrawal override is
    // present.
    if withdraw_amount == SpendAmount::All {
        withdraw_amount = SpendAmount::RentExempt;
    }

    let (withdraw_authority, withdraw_authority_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;

    let dump_transaction_message = matches.is_present(DUMP_TRANSACTION_MESSAGE.name);
    let blockhash_query = BlockhashQuery::new_from_matches(matches);
    let nonce_account = pubkey_of(matches, NONCE_ARG.name);
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let (nonce_authority, nonce_authority_pubkey) =
        signer_of(matches, NONCE_AUTHORITY_ARG.name, wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    let mut bulk_signers = vec![fee_payer, withdraw_authority];
    if nonce_account.is_some() {
        bulk_signers.push(nonce_authority);
    }
    let signer_info =
        default_signer.generate_unique_signers(bulk_signers, matches, wallet_manager)?;

    Ok(CliCommandInfo {
        command: CliCommand::WithdrawFromVoteAccount {
            vote_account_pubkey,
            destination_account_pubkey,
            withdraw_authority: signer_info.index_of(withdraw_authority_pubkey).unwrap(),
            withdraw_amount,
            allow_vat_withdrawal,
            sign_only,
            dump_transaction_message,
            blockhash_query,
            nonce_account,
            nonce_authority: signer_info.index_of(nonce_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

pub fn parse_close_vote_account(
    matches: &ArgMatches<'_>,
    default_signer: &DefaultSigner,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<CliCommandInfo, CliError> {
    let vote_account_pubkey =
        pubkey_of_signer(matches, "vote_account_pubkey", wallet_manager)?.unwrap();
    let destination_account_pubkey =
        pubkey_of_signer(matches, "destination_account_pubkey", wallet_manager)?.unwrap();

    let (withdraw_authority, withdraw_authority_pubkey) =
        signer_of(matches, "authorized_withdrawer", wallet_manager)?;
    let (fee_payer, fee_payer_pubkey) = signer_of(matches, FEE_PAYER_ARG.name, wallet_manager)?;

    let signer_info = default_signer.generate_unique_signers(
        vec![fee_payer, withdraw_authority],
        matches,
        wallet_manager,
    )?;
    let memo = matches.value_of(MEMO_ARG.name).map(String::from);
    let compute_unit_price = value_of(matches, COMPUTE_UNIT_PRICE_ARG.name);

    Ok(CliCommandInfo {
        command: CliCommand::CloseVoteAccount {
            vote_account_pubkey,
            destination_account_pubkey,
            withdraw_authority: signer_info.index_of(withdraw_authority_pubkey).unwrap(),
            memo,
            fee_payer: signer_info.index_of(fee_payer_pubkey).unwrap(),
            compute_unit_price,
        },
        signers: signer_info.signers,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn process_create_vote_account(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account: SignerIndex,
    seed: &Option<String>,
    identity_account: SignerIndex,
    authorized_voter: &Option<Pubkey>,
    authorized_withdrawer: Pubkey,
    // VoteInit (v1) args.
    commission: Option<u8>,
    // VoteInitV2 args (SIMD-0464).
    use_v2_instruction: bool,
    inflation_rewards_commission_bps: Option<u16>,
    inflation_rewards_collector: Option<&Pubkey>,
    block_revenue_commission_bps: Option<u16>,
    block_revenue_collector: Option<&Pubkey>,
    // Common args.
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<&Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let vote_account = config.signers[vote_account];
    let vote_account_pubkey = vote_account.pubkey();
    let vote_account_address = if let Some(seed) = seed {
        Pubkey::create_with_seed(
            &vote_account_pubkey,
            seed,
            &solana_vote_interface::program::id(),
        )?
    } else {
        vote_account_pubkey
    };
    check_unique_pubkeys(
        (&config.signers[0].pubkey(), "cli keypair".to_string()),
        (&vote_account_address, "vote_account".to_string()),
    )?;

    let identity_account = config.signers[identity_account];
    let identity_pubkey = identity_account.pubkey();
    check_unique_pubkeys(
        (&vote_account_address, "vote_account".to_string()),
        (&identity_pubkey, "identity_pubkey".to_string()),
    )?;

    // Determine whether to use VoteInit (v1) or VoteInitV2.
    // --use-v2-instruction trumps everything else; always uses VoteInitV2.
    // If the flag is not provided:
    // * If sign-only, default to VoteInit (v1).
    // * If !sign-only, check the feature status.
    let use_v2 = if use_v2_instruction {
        // --use-v2-instruction provided; use VoteInitV2.
        true
    } else if sign_only {
        // Sign-only without explicit flag, default to VoteInit (v1).
        false
    } else {
        // Check SIMD-0464 feature gate status.
        get_feature_is_active(rpc_client, &vote_account_initialize_v2::id())
            .await
            .unwrap_or(false)
    };

    // Validate that VoteInitV2-only args aren't provided when using
    // VoteInit (v1).
    let has_v2_args = inflation_rewards_commission_bps.is_some()
        || inflation_rewards_collector.is_some()
        || block_revenue_commission_bps.is_some()
        || block_revenue_collector.is_some();

    if !use_v2 && has_v2_args {
        return Err(CliError::BadParameter(
            "VoteInitV2 arguments (--inflation-rewards-commission-bps, \
             --inflation-rewards-collector, --block-revenue-commission-bps, \
             --block-revenue-collector) require --use-v2-instruction flag or SIMD-0464 feature to \
             be active."
                .to_owned(),
        )
        .into());
    }

    let required_balance = rpc_client
        .get_minimum_balance_for_rent_exemption(VoteStateV4::size_of())
        .await?
        .max(1);
    let amount = SpendAmount::Some(required_balance);

    let fee_payer = config.signers[fee_payer];
    let nonce_authority = config.signers[nonce_authority];
    let space = VoteStateV4::size_of() as u64;

    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };

    // Derive BLS keypair from the identity keypair and generate proof of
    // possession for VoteInitV2.
    let bls_data = if use_v2 {
        let derived_bls_keypair =
            BLSKeypair::derive_from_signer(identity_account, BLS_KEYPAIR_DERIVE_SEED).map_err(
                |e| CliError::BadParameter(format!("Failed to derive BLS keypair: {e}")),
            )?;
        let (bls_pubkey, bls_proof_of_possession) =
            create_bls_proof_of_possession(&vote_account_address, &derived_bls_keypair);
        Some((bls_pubkey, bls_proof_of_possession))
    } else {
        None
    };

    let build_message = |lamports| {
        let mut create_vote_account_config = CreateVoteAccountConfig {
            space,
            ..CreateVoteAccountConfig::default()
        };
        let to = if let Some(seed) = seed {
            create_vote_account_config.with_seed = Some((&vote_account_pubkey, seed));
            &vote_account_address
        } else {
            &vote_account_pubkey
        };

        let ixs = if use_v2 {
            let (bls_pubkey, bls_proof_of_possession) = bls_data.unwrap();
            let vote_init = VoteInitV2 {
                node_pubkey: identity_pubkey,
                authorized_voter: authorized_voter.unwrap_or(identity_pubkey),
                authorized_voter_bls_pubkey: bls_pubkey,
                authorized_voter_bls_proof_of_possession: bls_proof_of_possession,
                authorized_withdrawer,
                inflation_rewards_commission_bps: inflation_rewards_commission_bps
                    .or_else(|| commission.map(|c| (c as u16).saturating_mul(100))) // u16::MAX > u8::MAX * 100
                    .unwrap_or(10000),
                block_revenue_commission_bps: block_revenue_commission_bps.unwrap_or(10000),
            };
            let inflation_rewards_collector_key = inflation_rewards_collector
                .copied()
                .unwrap_or(vote_account_address);
            let block_revenue_collector_key =
                block_revenue_collector.copied().unwrap_or(identity_pubkey);
            vote_instruction::create_account_with_config_v2(
                &config.signers[0].pubkey(),
                to,
                &vote_init,
                &inflation_rewards_collector_key,
                &block_revenue_collector_key,
                lamports,
                create_vote_account_config,
            )
        } else {
            let vote_init = VoteInit {
                node_pubkey: identity_pubkey,
                authorized_voter: authorized_voter.unwrap_or(identity_pubkey),
                authorized_withdrawer,
                commission: commission.unwrap_or(100),
            };
            vote_instruction::create_account_with_config(
                &config.signers[0].pubkey(),
                to,
                &vote_init,
                lamports,
                create_vote_account_config,
            )
        };

        let ixs = MessageBuilder::new(ixs)
            .with_memo(memo)
            .with_compute_unit_config(&ComputeUnitConfig {
                compute_unit_price,
                compute_unit_limit,
            });

        if let Some(nonce_account) = &nonce_account {
            ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
                .build(&fee_payer.pubkey())
        } else {
            ixs.build(&fee_payer.pubkey())
        }
    };

    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    let (message, _) = resolve_spend_tx_and_check_account_balances(
        rpc_client,
        sign_only,
        amount,
        &recent_blockhash,
        &config.signers[0].pubkey(),
        &fee_payer.pubkey(),
        &ComputeUnitConfig {
            compute_unit_limit,
            compute_unit_price,
        },
        build_message,
        config.commitment,
    )
    .await?;

    if !sign_only {
        if let Ok(response) = rpc_client
            .get_account_with_commitment(&vote_account_address, config.commitment)
            .await
            && let Some(vote_account) = response.value
        {
            let err_msg = if vote_account.owner == solana_vote_interface::program::id() {
                format!("Vote account {vote_account_address} already exists")
            } else {
                format!("Account {vote_account_address} already exists and is not a vote account")
            };
            return Err(CliError::BadParameter(err_msg).into());
        }

        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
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
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<SystemError>(result, config)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_vote_authorize(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    new_authorized_pubkey: &Pubkey,
    vote_authorize: VoteAuthorize,
    use_v2_instruction: bool,
    authorized: SignerIndex,
    new_authorized: Option<SignerIndex>,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let authorized = config.signers[authorized];
    let new_authorized_signer = new_authorized.map(|index| config.signers[index]);
    let is_checked = new_authorized_signer.is_some();

    let vote_state = if !sign_only {
        Some(
            get_vote_account(rpc_client, vote_account_pubkey, config.commitment)
                .await?
                .1,
        )
    } else {
        None
    };

    // Determine whether to use Voter or VoterWithBLS for voter authorization.
    // 1. If not VoteAuthorize::Voter -> false (Withdrawer doesn't use BLS)
    // 2. If --use-v2-instruction provided: true (explicit request)
    // 3. If sign_only (no flag): false (default to v1)
    // 4. If vote account has BLS key: true (must use VoterWithBLS, Voter will fail)
    // 5. If feature active: true
    // 6. Otherwise: false
    let use_bls = if !matches!(vote_authorize, VoteAuthorize::Voter) {
        // Withdrawer authorization doesn't use BLS.
        false
    } else if use_v2_instruction {
        // Explicit request via flag.
        true
    } else if sign_only {
        // Sign-only without explicit flag, default to Voter (v1).
        false
    } else if vote_state
        .as_ref()
        .map(|vs| vs.bls_pubkey_compressed.is_some())
        .unwrap_or(false)
    {
        // Account has BLS key - must use VoterWithBLS (Voter will fail).
        true
    } else {
        // Check SIMD-0387 feature gate status.
        get_feature_is_active(rpc_client, &bls_pubkey_management_in_vote_account::id())
            .await
            .unwrap_or(false)
    };

    match vote_authorize {
        VoteAuthorize::Voter => {
            if let Some(vote_state) = vote_state {
                let current_epoch = rpc_client.get_epoch_info().await?.epoch;
                let current_authorized_voter = vote_state
                    .authorized_voters
                    .get_authorized_voter(current_epoch)
                    .ok_or_else(|| {
                        CliError::RpcRequestError(
                            "Invalid vote account state; no authorized voters found".to_string(),
                        )
                    })?;
                check_current_authority(
                    &[current_authorized_voter, vote_state.authorized_withdrawer],
                    &authorized.pubkey(),
                )?;
                if let Some(signer) = new_authorized_signer
                    && signer.is_interactive()
                {
                    return Err(CliError::BadParameter(format!(
                        "invalid new authorized vote signer {new_authorized_pubkey:?}. \
                         Interactive vote signers not supported"
                    ))
                    .into());
                }
            }
        }
        VoteAuthorize::Withdrawer => {
            check_unique_pubkeys(
                (&authorized.pubkey(), "authorized_account".to_string()),
                (new_authorized_pubkey, "new_authorized_pubkey".to_string()),
            )?;
            if let Some(vote_state) = vote_state {
                check_current_authority(&[vote_state.authorized_withdrawer], &authorized.pubkey())?
            }
        }
        VoteAuthorize::VoterWithBLS(_) => {
            // We should never reach here.
            // This variant is constructed below, not passed in.
            unreachable!("VoterWithBLS should not be passed as vote_authorize parameter");
        }
    }

    // Derive BLS keypair from the new authorized voter and generate proof of
    // possession for VoterWithBLS.
    let effective_vote_authorize = if use_bls {
        if !is_checked {
            return Err(CliError::BadParameter(
                "BLS key derivation requires the new voter to be a signer. Use \
                 `vote-authorize-voter-checked` instead."
                    .to_owned(),
            )
            .into());
        }
        let new_authorized_signer = new_authorized_signer.unwrap();
        let derived_bls_keypair =
            BLSKeypair::derive_from_signer(new_authorized_signer, BLS_KEYPAIR_DERIVE_SEED)
                .map_err(|e| {
                    CliError::BadParameter(format!("Failed to derive BLS keypair: {e}"))
                })?;
        let (bls_pubkey, bls_proof_of_possession) =
            create_bls_proof_of_possession(vote_account_pubkey, &derived_bls_keypair);
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        })
    } else {
        vote_authorize
    };

    let vote_ix = if is_checked {
        vote_instruction::authorize_checked(
            vote_account_pubkey,      // vote account to update
            &authorized.pubkey(),     // current authorized
            new_authorized_pubkey,    // new vote signer/withdrawer
            effective_vote_authorize, // vote or withdraw
        )
    } else {
        vote_instruction::authorize(
            vote_account_pubkey,      // vote account to update
            &authorized.pubkey(),     // current authorized
            new_authorized_pubkey,    // new vote signer/withdrawer
            effective_vote_authorize, // vote or withdraw
        )
    };

    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let ixs = MessageBuilder::new(vec![vote_ix])
        .with_memo(memo)
        .with_compute_unit_config(&ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        });

    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let mut message = if let Some(nonce_account) = &nonce_account {
        ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
            .build(&fee_payer.pubkey())
    } else {
        ixs.build(&fee_payer.pubkey())
    };
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;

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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &config.signers[0].pubkey(),
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_vote_update_validator(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    new_identity_account: SignerIndex,
    withdraw_authority: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let authorized_withdrawer = config.signers[withdraw_authority];
    let new_identity_account = config.signers[new_identity_account];
    let new_identity_pubkey = new_identity_account.pubkey();
    check_unique_pubkeys(
        (vote_account_pubkey, "vote_account_pubkey".to_string()),
        (&new_identity_pubkey, "new_identity_account".to_string()),
    )?;
    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;
    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let ixs = MessageBuilder::new(vec![vote_instruction::update_validator_identity(
        vote_account_pubkey,
        &authorized_withdrawer.pubkey(),
        &new_identity_pubkey,
    )])
    .with_memo(memo)
    .with_compute_unit_config(&ComputeUnitConfig {
        compute_unit_price,
        compute_unit_limit,
    });
    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let mut message = if let Some(nonce_account) = &nonce_account {
        ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
            .build(&fee_payer.pubkey())
    } else {
        ixs.build(&fee_payer.pubkey())
    };
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;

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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &config.signers[0].pubkey(),
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_vote_update_commission(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    commission: u8,
    withdraw_authority: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let authorized_withdrawer = config.signers[withdraw_authority];
    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;
    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let ixs = MessageBuilder::new(vec![vote_instruction::update_commission(
        vote_account_pubkey,
        &authorized_withdrawer.pubkey(),
        commission,
    )])
    .with_memo(memo)
    .with_compute_unit_config(&ComputeUnitConfig {
        compute_unit_price,
        compute_unit_limit,
    });
    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let mut message = if let Some(nonce_account) = &nonce_account {
        ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
            .build(&fee_payer.pubkey())
    } else {
        ixs.build(&fee_payer.pubkey())
    };
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;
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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &config.signers[0].pubkey(),
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_vote_update_commission_bps(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    commission_kind: CommissionKind,
    commission_bps: u16,
    withdraw_authority: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let authorized_withdrawer = config.signers[withdraw_authority];

    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;
    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let ixs = MessageBuilder::new(vec![vote_instruction::update_commission_bps(
        vote_account_pubkey,
        &authorized_withdrawer.pubkey(),
        commission_kind,
        commission_bps,
    )])
    .with_memo(memo)
    .with_compute_unit_config(&ComputeUnitConfig {
        compute_unit_price,
        compute_unit_limit,
    });
    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let mut message = if let Some(nonce_account) = &nonce_account {
        ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
            .build(&fee_payer.pubkey())
    } else {
        ixs.build(&fee_payer.pubkey())
    };
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;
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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &config.signers[0].pubkey(),
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn process_vote_update_commission_collector(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    commission_kind: CommissionKind,
    new_collector: &Pubkey,
    withdraw_authority: SignerIndex,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let authorized_withdrawer = config.signers[withdraw_authority];
    let instruction = vote_instruction::update_commission_collector(
        vote_account_pubkey,
        &authorized_withdrawer.pubkey(),
        new_collector,
        commission_kind,
    );
    process_vote_update(
        rpc_client,
        config,
        instruction,
        sign_only,
        dump_transaction_message,
        blockhash_query,
        nonce_account,
        nonce_authority,
        memo,
        fee_payer,
        compute_unit_price,
    )
    .await
}

impl VoteMlDsa44Command {
    pub(crate) async fn process(
        &self,
        rpc_client: &RpcClient,
        config: &CliConfig<'_>,
    ) -> ProcessResult {
        let withdrawer = config.signers[self.withdraw_authority].pubkey();
        let vote = &self.vote_account_pubkey;
        let instruction = match &self.action {
            MlDsa44Action::Register { keypair_path } => {
                vote_instruction::register_ml_dsa_44_pubkey(
                    vote,
                    &withdrawer,
                    &withdrawer,
                    ml_dsa_44_registration_args(vote, keypair_path)?,
                )
            }
            MlDsa44Action::Unregister { recipient } => {
                vote_instruction::unregister_ml_dsa_44_pubkey(vote, &withdrawer, recipient)
            }
        };
        if !self.sign_only {
            let feature = rpc_client
                .get_account_with_commitment(
                    &enable_pq_finalization_key_registration::id(),
                    config.commitment,
                )
                .await?
                .value
                .and_then(|account| from_account(&account));
            if feature.and_then(|feature| feature.activated_at).is_none() {
                return Err(CliError::RpcRequestError(
                    "ML-DSA-44 key registration (SIMD-0772) is not active on this cluster"
                        .to_string(),
                )
                .into());
            }
        }
        process_vote_update(
            rpc_client,
            config,
            instruction,
            self.sign_only,
            self.dump_transaction_message,
            &self.blockhash_query,
            self.nonce_account,
            self.nonce_authority,
            self.memo.as_ref(),
            self.fee_payer,
            self.compute_unit_price,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_vote_update(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    instruction: Instruction,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let ixs = MessageBuilder::new(vec![instruction])
        .with_memo(memo)
        .with_compute_unit_config(&ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        });
    let nonce_authority = config.signers[nonce_authority];
    let fee_payer = config.signers[fee_payer];

    let message = if let Some(nonce_account) = &nonce_account {
        ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
            .build(&fee_payer.pubkey())
    } else {
        ixs.build(&fee_payer.pubkey())
    };
    // Include space for all signatures, even in sign-only mode. A memo or
    // nonce can take a registration past the V1 limit.
    let unsigned = VersionedTransaction::new_unsigned(message);
    let size = wincode::serialized_size(&unsigned)?;
    if size > MAX_V1_TRANSACTION_SIZE as u64 {
        return Err(CliError::BadParameter(format!(
            "Transaction is {size} bytes (maximum {MAX_V1_TRANSACTION_SIZE}). Shorten the memo or \
             remove the nonce or priority fee"
        ))
        .into());
    }
    let mut message = unsigned.message;
    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;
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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &fee_payer.pubkey(),
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

pub(crate) async fn get_vote_account(
    rpc_client: &RpcClient,
    vote_account_pubkey: &Pubkey,
    commitment_config: CommitmentConfig,
) -> Result<(Account, VoteStateV4), Box<dyn std::error::Error>> {
    let vote_account = rpc_client
        .get_account_with_commitment(vote_account_pubkey, commitment_config)
        .await?
        .value
        .ok_or_else(|| {
            CliError::RpcRequestError(format!("{vote_account_pubkey:?} account does not exist"))
        })?;

    if vote_account.owner != solana_vote_interface::program::id() {
        return Err(CliError::RpcRequestError(format!(
            "{vote_account_pubkey:?} is not a vote account"
        ))
        .into());
    }
    let vote_state = deserialize_vote_state(&vote_account, vote_account_pubkey)?;

    Ok((vote_account, vote_state))
}

/// Rewards held by the vote account for distribution to its stake delegators.
///
/// The vote program reserves these lamports on top of the rent-exempt minimum,
/// so they are not withdrawable.
pub(crate) fn get_pending_delegator_rewards(
    vote_account: &Account,
    vote_account_pubkey: &Pubkey,
) -> Result<u64, CliError> {
    Ok(deserialize_vote_state(vote_account, vote_account_pubkey)?.pending_delegator_rewards)
}

pub async fn process_show_vote_account(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_address: &Pubkey,
    use_lamports_unit: bool,
    use_csv: bool,
    with_rewards: Option<usize>,
    starting_epoch: Option<u64>,
) -> ProcessResult {
    let (vote_account, vote_state) =
        get_vote_account(rpc_client, vote_account_address, config.commitment).await?;

    let epoch_schedule = rpc_client.get_epoch_schedule().await?;
    let tvc_activation_slot = rpc_client
        .get_account_with_commitment(
            &agave_feature_set::timely_vote_credits::id(),
            config.commitment,
        )
        .await
        .ok()
        .and_then(|response| response.value)
        .and_then(|account| from_account(&account))
        .and_then(|feature| feature.activated_at);
    let tvc_activation_epoch = tvc_activation_slot.map(|s| epoch_schedule.get_epoch(s));

    let ag_is_active = get_feature_is_active(rpc_client, &alpenglow::id())
        .await
        .unwrap_or(false);
    let ag_genesis_cert = if ag_is_active {
        rpc_client.get_ag_genesis_cert().await?
    } else {
        None
    };
    let votes_observed = VotesObserved::new(&vote_state, &ag_genesis_cert);
    let epoch_voting_history = get_epoch_history(
        &epoch_schedule,
        &vote_state,
        &ag_genesis_cert,
        tvc_activation_epoch,
    );

    let epoch_rewards = if let Some(num_epochs) = with_rewards {
        match crate::stake::fetch_epoch_rewards(
            rpc_client,
            vote_account_address,
            num_epochs,
            starting_epoch,
        )
        .await
        {
            Ok(rewards) => Some(rewards),
            Err(error) => {
                eprintln!("Failed to fetch epoch rewards: {error:?}");
                None
            }
        }
    } else {
        None
    };

    let vote_account_data = CliVoteAccount {
        account_balance: vote_account.lamports,
        validator_identity: vote_state.node_pubkey.to_string(),
        authorized_voters: (&vote_state.authorized_voters).into(),
        authorized_withdrawer: vote_state.authorized_withdrawer.to_string(),
        credits: vote_state.credits(),
        commission: vote_state
            .inflation_rewards_commission_bps
            .div_ceil(100)
            .min(u8::MAX as u16) as u8,
        root_slot: vote_state.root_slot,
        recent_timestamp: vote_state.last_timestamp.clone(),
        votes_observed,
        epoch_voting_history,
        use_lamports_unit,
        use_csv,
        epoch_rewards,
        inflation_rewards_commission_bps: vote_state.inflation_rewards_commission_bps,
        inflation_rewards_collector: vote_state.inflation_rewards_collector.to_string(),
        block_revenue_collector: vote_state.block_revenue_collector.to_string(),
        block_revenue_commission_bps: vote_state.block_revenue_commission_bps,
        pending_delegator_rewards: vote_state.pending_delegator_rewards,
        bls_pubkey_compressed: vote_state
            .bls_pubkey_compressed
            .map(|bytes| bs58::encode(bytes).into_string()),
    };

    Ok(config.output_format.formatted_string(&vote_account_data))
}

#[allow(clippy::too_many_arguments)]
pub async fn process_withdraw_from_vote_account(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    withdraw_authority: SignerIndex,
    withdraw_amount: SpendAmount,
    allow_vat_withdrawal: bool,
    destination_account_pubkey: &Pubkey,
    sign_only: bool,
    dump_transaction_message: bool,
    blockhash_query: &BlockhashQuery,
    nonce_account: Option<&Pubkey>,
    nonce_authority: SignerIndex,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    if sign_only && !allow_vat_withdrawal {
        return Err(CliError::BadParameter(
            "--allow-vat-withdrawal is required with --sign-only because the vote account balance \
             and VAT reserve cannot be checked offline"
                .to_string(),
        )
        .into());
    }

    let withdraw_authority = config.signers[withdraw_authority];
    let recent_blockhash = blockhash_query
        .get_blockhash(rpc_client, config.commitment)
        .await?;

    let fee_payer = config.signers[fee_payer];
    let nonce_authority = config.signers[nonce_authority];

    let compute_unit_limit = match blockhash_query {
        BlockhashQuery::Static(_) | BlockhashQuery::Validated(_, _) => ComputeUnitLimit::Default,
        BlockhashQuery::Rpc(_) => ComputeUnitLimit::Simulated,
    };
    let vat_to_reserve = if allow_vat_withdrawal {
        0
    } else {
        VAT_TO_BURN_PER_EPOCH
    };
    // VAT eligibility uses the rent-exempt minimum of the current vote-state layout, even for a
    // legacy vote account whose serialized data is smaller.
    let minimum_rent_exempt_balance_to_reserve = if vat_to_reserve > 0 {
        rpc_client
            .get_minimum_balance_for_rent_exemption(VoteStateV4::size_of())
            .await?
    } else {
        0
    };
    let withdraw_amount = match withdraw_amount {
        SpendAmount::All | SpendAmount::RentExempt => SpendAmount::RentExempt,
        withdraw_amount => withdraw_amount,
    };
    let build_message = |lamports| {
        let ixs = MessageBuilder::new(vec![withdraw(
            vote_account_pubkey,
            &withdraw_authority.pubkey(),
            lamports,
            destination_account_pubkey,
        )])
        .with_memo(memo)
        .with_compute_unit_config(&ComputeUnitConfig {
            compute_unit_price,
            compute_unit_limit,
        });

        if let Some(nonce_account) = &nonce_account {
            ixs.with_nonce(nonce_account, &nonce_authority.pubkey())
                .build(&fee_payer.pubkey())
        } else {
            ixs.build(&fee_payer.pubkey())
        }
    };

    let (message, resolved_withdraw_amount) =
        resolve_spend_tx_and_check_account_balances_with_reserve(
            rpc_client,
            sign_only,
            withdraw_amount,
            minimum_rent_exempt_balance_to_reserve,
            vat_to_reserve,
            &recent_blockhash,
            vote_account_pubkey,
            &fee_payer.pubkey(),
            &ComputeUnitConfig {
                compute_unit_limit,
                compute_unit_price,
            },
            build_message,
            config.commitment,
        )
        .await?;

    if !sign_only {
        let (vote_account, vote_state) =
            get_vote_account(rpc_client, vote_account_pubkey, config.commitment).await?;
        let account_rent_exempt_minimum = rpc_client
            .get_minimum_balance_for_rent_exemption(vote_account.data.len())
            .await?;
        let rent_exempt_minimum =
            account_rent_exempt_minimum.max(minimum_rent_exempt_balance_to_reserve);
        check_remaining_balance(
            vote_account.lamports,
            resolved_withdraw_amount,
            rent_exempt_minimum,
            vote_state.pending_delegator_rewards,
            vat_to_reserve,
        )?;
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
        if let Some(nonce_account) = &nonce_account {
            let nonce_account =
                solana_rpc_client_nonce_utils::nonblocking::get_account_with_commitment(
                    rpc_client,
                    nonce_account,
                    config.commitment,
                )
                .await?;
            check_nonce_account(&nonce_account, &nonce_authority.pubkey(), &recent_blockhash)?;
        }
        check_account_for_fee_with_commitment(
            rpc_client,
            &tx.message.static_account_keys()[0],
            &tx.message,
            config.commitment,
        )
        .await?;
        let result = rpc_client
            .send_and_confirm_transaction_with_spinner_and_config(
                &tx,
                config.commitment,
                config.send_transaction_config,
            )
            .await;
        log_instruction_custom_error::<VoteError>(result, config)
    }
}

pub async fn process_close_vote_account(
    rpc_client: &RpcClient,
    config: &CliConfig<'_>,
    vote_account_pubkey: &Pubkey,
    withdraw_authority: SignerIndex,
    destination_account_pubkey: &Pubkey,
    memo: Option<&String>,
    fee_payer: SignerIndex,
    compute_unit_price: Option<u64>,
) -> ProcessResult {
    let vote_account_status = rpc_client
        .get_vote_accounts_with_config(RpcGetVoteAccountsConfig {
            vote_pubkey: Some(vote_account_pubkey.to_string()),
            ..RpcGetVoteAccountsConfig::default()
        })
        .await?;

    if let Some(vote_account) = vote_account_status
        .current
        .into_iter()
        .chain(vote_account_status.delinquent)
        .next()
        && vote_account.activated_stake != 0
    {
        return Err(format!(
            "Cannot close a vote account with active stake: {vote_account_pubkey}"
        )
        .into());
    }

    let latest_blockhash = rpc_client.get_latest_blockhash().await?;
    let withdraw_authority = config.signers[withdraw_authority];
    let fee_payer = config.signers[fee_payer];

    let current_balance = rpc_client.get_balance(vote_account_pubkey).await?;

    let compute_unit_limit = ComputeUnitLimit::Simulated;
    let ixs = MessageBuilder::new(vec![withdraw(
        vote_account_pubkey,
        &withdraw_authority.pubkey(),
        current_balance,
        destination_account_pubkey,
    )])
    .with_memo(memo)
    .with_compute_unit_config(&ComputeUnitConfig {
        compute_unit_price,
        compute_unit_limit,
    });

    let mut message = ixs.build(&fee_payer.pubkey());
    simulate_and_update_compute_unit_limit(
        &compute_unit_limit,
        compute_unit_price,
        rpc_client,
        &mut message,
    )
    .await?;
    let tx = message_into_signed_transaction(message, &config.signers, latest_blockhash, false)?;
    check_account_for_fee_with_commitment(
        rpc_client,
        &tx.message.static_account_keys()[0],
        &tx.message,
        config.commitment,
    )
    .await?;
    let result = rpc_client
        .send_and_confirm_transaction_with_spinner_and_config(
            &tx,
            config.commitment,
            config.send_transaction_config,
        )
        .await;
    log_instruction_custom_error::<VoteError>(result, config)
}

fn deserialize_vote_state(
    vote_account: &Account,
    vote_account_pubkey: &Pubkey,
) -> Result<VoteStateV4, CliError> {
    VoteStateV4::deserialize(&vote_account.data, vote_account_pubkey).map_err(|_| {
        CliError::RpcRequestError(
            "Account data could not be deserialized to vote state".to_string(),
        )
    })
}

/// Applies the vote program's rent and pending-reward constraints, plus the
/// CLI's VAT reserve unless the user explicitly bypassed it.
fn check_remaining_balance(
    current_balance: u64,
    withdraw_amount: u64,
    rent_exempt_minimum: u64,
    pending_delegator_rewards: u64,
    vat_to_reserve: u64,
) -> Result<(), CliError> {
    let balance_remaining = current_balance.saturating_sub(withdraw_amount);
    if balance_remaining == 0 {
        if pending_delegator_rewards > 0 {
            return Err(CliError::BadParameter(format!(
                "Withdraw amount too large. The vote account cannot be closed while {} SOL of \
                 rewards are pending distribution to delegators",
                build_balance_message(pending_delegator_rewards, false, false)
            )));
        }
        if vat_to_reserve == 0 {
            return Ok(());
        }
    }

    let minimum_balance = rent_exempt_minimum
        .saturating_add(pending_delegator_rewards)
        .saturating_add(vat_to_reserve);
    if balance_remaining < minimum_balance {
        let mut requirements = vec![format!(
            "{} SOL to remain rent exempt",
            build_balance_message(rent_exempt_minimum, false, false)
        )];
        if vat_to_reserve > 0 {
            requirements.push(format!(
                "{} SOL for the Validator Admission Ticket (VAT)",
                build_balance_message(vat_to_reserve, false, false)
            ));
        }
        if pending_delegator_rewards > 0 {
            requirements.push(format!(
                "{} SOL of rewards pending distribution to delegators",
                build_balance_message(pending_delegator_rewards, false, false)
            ));
        }
        let requirement = requirements.join(", plus ");
        let vat_override_hint = if vat_to_reserve > 0 {
            "; use --allow-vat-withdrawal to bypass the VAT reserve check"
        } else {
            ""
        };
        return Err(CliError::BadParameter(format!(
            "Withdraw amount too large. The vote account balance must retain at least \
             {requirement}{vat_override_hint}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{clap_app::get_clap_app, cli::parse_command},
        solana_hash::Hash,
        solana_keypair::{Keypair, read_keypair_file, write_keypair},
        solana_presigner::Presigner,
        solana_rpc_client_nonce_utils::nonblocking::blockhash_query::Source,
        solana_signer::Signer,
        tempfile::NamedTempFile,
    };

    fn make_tmp_file() -> (String, NamedTempFile) {
        let tmp_file = NamedTempFile::new().unwrap();
        (String::from(tmp_file.path().to_str().unwrap()), tmp_file)
    }

    #[tokio::test]
    async fn test_ml_dsa_44_sign_only() {
        use {
            crate::cli::process_command,
            base64::prelude::{BASE64_STANDARD, Engine as _},
            solana_cli_output::{OutputFormat, parse_sign_only_reply_string},
        };
        let withdrawer = Keypair::new();
        let (withdrawer_path, mut withdrawer_file) = make_tmp_file();
        write_keypair(&withdrawer, withdrawer_file.as_file_mut()).unwrap();
        let (key_path, key_file) = make_tmp_file();
        serde_json::to_writer(key_file.as_file(), &[7u8; 32]).unwrap();
        let vote = Pubkey::new_unique();
        let blockhash = Hash::new_unique();
        let sign = async |memo: &str| {
            let matches = get_clap_app("solana", "test", "version")
                .get_matches_from_safe([
                    "solana",
                    "vote-register-ml-dsa-44",
                    &vote.to_string(),
                    &key_path,
                    "--sign-only",
                    "--dump-transaction-message",
                    "--blockhash",
                    &blockhash.to_string(),
                    "--with-memo",
                    memo,
                ])
                .unwrap();
            let default_signer = DefaultSigner::new("keypair", &withdrawer_path);
            let info = parse_command(&matches, &default_signer, &mut None).unwrap();
            process_command(&CliConfig {
                command: info.command,
                signers: info.signers.iter().map(|s| s.as_ref()).collect(),
                output_format: OutputFormat::JsonCompact,
                ..CliConfig::default()
            })
            .await
        };

        // With the memo program and instruction header, exactly 41 bytes remain.
        let memo = "x".repeat(41);
        let reply = sign(&memo).await.unwrap();
        assert_eq!(reply, sign(&memo).await.unwrap());
        let signed = parse_sign_only_reply_string(&reply);
        assert!(signed.has_all_signers());
        assert!(signed.presigner_of(&withdrawer.pubkey()).is_some());
        let message = BASE64_STANDARD.decode(signed.message.unwrap()).unwrap();
        assert_eq!(
            message.len(),
            MAX_V1_TRANSACTION_SIZE - solana_signature::SIGNATURE_BYTES
        );
        let error = sign(&"x".repeat(42)).await.unwrap_err();
        assert!(error.to_string().contains("4097 bytes"));
    }

    #[test]
    fn test_ml_dsa_44_rejects_ed25519_keypair() {
        let (path, mut file) = make_tmp_file();
        write_keypair(&Keypair::new(), file.as_file_mut()).unwrap();
        let err = ml_dsa_44_registration_args(&Pubkey::new_unique(), &path).unwrap_err();
        assert!(err.to_string().contains("32-byte JSON seed"));
    }

    #[test]
    fn test_parse_command() {
        let test_commands = get_clap_app("test", "desc", "version");
        let keypair = Keypair::new();
        let pubkey = keypair.pubkey();
        let pubkey_string = pubkey.to_string();
        let keypair2 = Keypair::new();
        let pubkey2 = keypair2.pubkey();
        let pubkey2_string = pubkey2.to_string();
        let sig2 = keypair2.sign_message(&[0u8]);
        let signer2 = format!("{}={}", keypair2.pubkey(), sig2);

        let default_keypair = Keypair::new();
        let (default_keypair_file, mut tmp_file) = make_tmp_file();
        write_keypair(&default_keypair, tmp_file.as_file_mut()).unwrap();
        let default_signer = DefaultSigner::new("", &default_keypair_file);

        let blockhash = Hash::default();
        let blockhash_string = format!("{blockhash}");
        let nonce_account = Pubkey::new_unique();

        // Test VoteAuthorize SubCommand
        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter",
            &pubkey_string,
            &default_keypair_file,
            &pubkey2_string,
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: pubkey2,
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 0,
                    new_authorized: None,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(read_keypair_file(&default_keypair_file).unwrap())],
            }
        );

        let authorized_keypair = Keypair::new();
        let (authorized_keypair_file, mut tmp_file) = make_tmp_file();
        write_keypair(&authorized_keypair, tmp_file.as_file_mut()).unwrap();

        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter",
            &pubkey_string,
            &authorized_keypair_file,
            &pubkey2_string,
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: pubkey2,
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 1,
                    new_authorized: None,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authorized_keypair_file).unwrap()),
                ],
            }
        );

        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter",
            &pubkey_string,
            &authorized_keypair_file,
            &pubkey2_string,
            "--blockhash",
            &blockhash_string,
            "--sign-only",
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: pubkey2,
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: true,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Static(blockhash),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 1,
                    new_authorized: None,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authorized_keypair_file).unwrap()),
                ],
            }
        );

        let authorized_sig = authorized_keypair.sign_message(&[0u8]);
        let authorized_signer = format!("{}={}", authorized_keypair.pubkey(), authorized_sig);
        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter",
            &pubkey_string,
            &authorized_keypair.pubkey().to_string(),
            &pubkey2_string,
            "--blockhash",
            &blockhash_string,
            "--signer",
            &authorized_signer,
            "--signer",
            &signer2,
            "--fee-payer",
            &pubkey2_string,
            "--nonce",
            &nonce_account.to_string(),
            "--nonce-authority",
            &pubkey2_string,
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: pubkey2,
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Validated(
                        Source::NonceAccount(nonce_account),
                        blockhash
                    ),
                    nonce_account: Some(nonce_account),
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 1,
                    new_authorized: None,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(Presigner::new(&pubkey2, &sig2)),
                    Box::new(Presigner::new(
                        &authorized_keypair.pubkey(),
                        &authorized_sig
                    )),
                ],
            }
        );

        // Test checked VoteAuthorize SubCommand
        let (voter_keypair_file, mut tmp_file) = make_tmp_file();
        let voter_keypair = Keypair::new();
        write_keypair(&voter_keypair, tmp_file.as_file_mut()).unwrap();

        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter-checked",
            &pubkey_string,
            &default_keypair_file,
            &voter_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: voter_keypair.pubkey(),
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 0,
                    new_authorized: Some(1),
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&voter_keypair_file).unwrap())
                ],
            }
        );

        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter-checked",
            &pubkey_string,
            &authorized_keypair_file,
            &voter_keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_authorize_voter, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: voter_keypair.pubkey(),
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 1,
                    new_authorized: Some(2),
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authorized_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&voter_keypair_file).unwrap()),
                ],
            }
        );

        let test_authorize_voter = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter-checked",
            &pubkey_string,
            &authorized_keypair_file,
            &pubkey2_string,
        ]);
        assert!(parse_command(&test_authorize_voter, &default_signer, &mut None).is_err());

        // Test vote-authorize-voter-checked with --use-v2-instruction flag.
        let (new_voter_keypair_file, mut tmp_file) = make_tmp_file();
        let new_voter_keypair = Keypair::new();
        write_keypair(&new_voter_keypair, tmp_file.as_file_mut()).unwrap();

        let test_authorize_voter_checked_with_bls = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-authorize-voter-checked",
            &pubkey_string,
            &authorized_keypair_file,
            &new_voter_keypair_file,
            "--use-v2-instruction",
        ]);
        assert_eq!(
            parse_command(
                &test_authorize_voter_checked_with_bls,
                &default_signer,
                &mut None
            )
            .unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteAuthorize {
                    vote_account_pubkey: pubkey,
                    new_authorized_pubkey: new_voter_keypair.pubkey(),
                    vote_authorize: VoteAuthorize::Voter,
                    use_v2_instruction: true,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    authorized: 1,
                    new_authorized: Some(2),
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&authorized_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&new_voter_keypair_file).unwrap()),
                ],
            }
        );

        // Test CreateVoteAccount SubCommand
        let (identity_keypair_file, mut tmp_file) = make_tmp_file();
        let identity_keypair = Keypair::new();
        let authorized_withdrawer = Keypair::new().pubkey();
        write_keypair(&identity_keypair, tmp_file.as_file_mut()).unwrap();
        let (keypair_file, mut tmp_file) = make_tmp_file();
        let keypair = Keypair::new();
        write_keypair(&keypair, tmp_file.as_file_mut()).unwrap();

        let test_create_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer,
                    commission: Some(10),
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        let test_create_vote_account2 = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account2, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer,
                    commission: None, // No --commission; uses default at runtime.
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        let test_create_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
            "--blockhash",
            &blockhash_string,
            "--sign-only",
            "--fee-payer",
            &default_keypair.pubkey().to_string(),
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer,
                    commission: Some(10), // Explicitly set.
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: true,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Static(blockhash),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        let identity_sig = identity_keypair.sign_message(&[0u8]);
        let identity_signer = format!("{}={}", identity_keypair.pubkey(), identity_sig);
        let test_create_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair.pubkey().to_string(),
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
            "--blockhash",
            &blockhash_string,
            "--signer",
            &identity_signer,
            "--signer",
            &signer2,
            "--fee-payer",
            &default_keypair_file,
            "--nonce",
            &nonce_account.to_string(),
            "--nonce-authority",
            &pubkey2_string,
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer,
                    commission: Some(10),
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Validated(
                        Source::NonceAccount(nonce_account),
                        blockhash
                    ),
                    nonce_account: Some(nonce_account),
                    nonce_authority: 3,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(Presigner::new(&identity_keypair.pubkey(), &identity_sig)),
                    Box::new(Presigner::new(&pubkey2, &sig2)),
                ],
            }
        );

        // test init with an authed voter
        let authed = solana_pubkey::new_rand();
        let (keypair_file, mut tmp_file) = make_tmp_file();
        let keypair = Keypair::new();
        write_keypair(&keypair, tmp_file.as_file_mut()).unwrap();

        let test_create_vote_account3 = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--authorized-voter",
            &authed.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account3, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: Some(authed),
                    authorized_withdrawer,
                    commission: None, // No --commission specified.
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(keypair),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        let (keypair_file, mut tmp_file) = make_tmp_file();
        let keypair = Keypair::new();
        write_keypair(&keypair, tmp_file.as_file_mut()).unwrap();
        // succeed even though withdrawer unsafe (because forcefully allowed)
        let test_create_vote_account4 = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &identity_keypair_file,
            "--allow-unsafe-authorized-withdrawer",
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account4, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer: identity_keypair.pubkey(),
                    commission: None, // No --commission specified.
                    use_v2_instruction: false,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        // Test create-vote-account with --use-v2-instruction flag (VoteInitV2).
        let (keypair_file, mut tmp_file) = make_tmp_file();
        let keypair = Keypair::new();
        write_keypair(&keypair, tmp_file.as_file_mut()).unwrap();
        let inflation_rewards_collector = Keypair::new().pubkey();
        let block_revenue_collector = Keypair::new().pubkey();

        // Test with VoteInitV2 and all optional arguments specified.
        let test_create_vote_account_v2 = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--use-v2-instruction",
            "--authorized-voter",
            &authed.to_string(),
            "--inflation-rewards-commission-bps",
            "500",
            "--inflation-rewards-collector",
            &inflation_rewards_collector.to_string(),
            "--block-revenue-commission-bps",
            "1000",
            "--block-revenue-collector",
            &block_revenue_collector.to_string(),
        ]);
        assert_eq!(
            parse_command(&test_create_vote_account_v2, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: Some(authed),
                    authorized_withdrawer,
                    commission: None,
                    use_v2_instruction: true,
                    inflation_rewards_commission_bps: Some(500),
                    inflation_rewards_collector: Some(inflation_rewards_collector),
                    block_revenue_commission_bps: Some(1000),
                    block_revenue_collector: Some(block_revenue_collector),
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        // Test with VoteInitV2 in sign-only mode.
        let (keypair_file, mut tmp_file) = make_tmp_file();
        let sign_only_vote_keypair = Keypair::new();
        write_keypair(&sign_only_vote_keypair, tmp_file.as_file_mut()).unwrap();

        let test_create_vote_account_v2_sign_only = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--use-v2-instruction",
            "--blockhash",
            &blockhash_string,
            "--sign-only",
        ]);
        assert_eq!(
            parse_command(
                &test_create_vote_account_v2_sign_only,
                &default_signer,
                &mut None
            )
            .unwrap(),
            CliCommandInfo {
                command: CliCommand::CreateVoteAccount {
                    vote_account: 1,
                    seed: None,
                    identity_account: 2,
                    authorized_voter: None,
                    authorized_withdrawer,
                    commission: None,
                    use_v2_instruction: true,

                    inflation_rewards_commission_bps: None,
                    inflation_rewards_collector: None,
                    block_revenue_commission_bps: None,
                    block_revenue_collector: None,
                    sign_only: true,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Static(blockhash),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        // Test that --commission conflicts with any VoteInitV2 args.
        let (keypair_file, mut tmp_file) = make_tmp_file();
        let conflict_vote_keypair = Keypair::new();
        write_keypair(&conflict_vote_keypair, tmp_file.as_file_mut()).unwrap();

        // --commission with --use-v2-instruction should error.
        let test_conflict = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
            "--use-v2-instruction",
        ]);
        assert!(parse_command(&test_conflict, &default_signer, &mut None).is_err());

        // --commission with --inflation-rewards-commission-bps should error.
        let test_conflict = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
            "--inflation-rewards-commission-bps",
            "1000",
        ]);
        assert!(parse_command(&test_conflict, &default_signer, &mut None).is_err());

        // --commission with --block-revenue-commission-bps should error.
        let test_conflict = test_commands.clone().get_matches_from(vec![
            "test",
            "create-vote-account",
            &keypair_file,
            &identity_keypair_file,
            &authorized_withdrawer.to_string(),
            "--commission",
            "10",
            "--block-revenue-commission-bps",
            "500",
        ]);
        assert!(parse_command(&test_conflict, &default_signer, &mut None).is_err());

        let test_update_validator = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-update-validator",
            &pubkey_string,
            &identity_keypair_file,
            &keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_update_validator, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteUpdateValidator {
                    vote_account_pubkey: pubkey,
                    new_identity_account: 2,
                    withdraw_authority: 1,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                    Box::new(read_keypair_file(&identity_keypair_file).unwrap()),
                ],
            }
        );

        let test_update_commission = test_commands.clone().get_matches_from(vec![
            "test",
            "vote-update-commission",
            &pubkey_string,
            "42",
            &keypair_file,
        ]);
        assert_eq!(
            parse_command(&test_update_commission, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::VoteUpdateCommission {
                    vote_account_pubkey: pubkey,
                    commission: 42,
                    withdraw_authority: 1,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&keypair_file).unwrap()),
                ],
            }
        );

        for (kind_arg, commission_kind) in [
            ("inflation-rewards", CommissionKind::InflationRewards),
            ("block-revenue", CommissionKind::BlockRevenue),
        ] {
            let test_update_commission_bps = test_commands.clone().get_matches_from(vec![
                "test",
                "vote-update-commission-bps",
                &pubkey_string,
                kind_arg,
                "250",
                &keypair_file,
            ]);
            assert_eq!(
                parse_command(&test_update_commission_bps, &default_signer, &mut None).unwrap(),
                CliCommandInfo {
                    command: CliCommand::VoteUpdateCommissionBps {
                        vote_account_pubkey: pubkey,
                        commission_kind: commission_kind.clone(),
                        commission_bps: 250,
                        withdraw_authority: 1,
                        sign_only: false,
                        dump_transaction_message: false,
                        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                        nonce_account: None,
                        nonce_authority: 0,
                        memo: None,
                        fee_payer: 0,
                        compute_unit_price: None,
                    },
                    signers: vec![
                        Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                        Box::new(read_keypair_file(&keypair_file).unwrap()),
                    ],
                }
            );

            let test_update_commission_collector = test_commands.clone().get_matches_from(vec![
                "test",
                "vote-update-commission-collector",
                &pubkey_string,
                kind_arg,
                &pubkey2_string,
                &keypair_file,
            ]);
            assert_eq!(
                parse_command(
                    &test_update_commission_collector,
                    &default_signer,
                    &mut None
                )
                .unwrap(),
                CliCommandInfo {
                    command: CliCommand::VoteUpdateCommissionCollector {
                        vote_account_pubkey: pubkey,
                        commission_kind,
                        new_collector: pubkey2,
                        withdraw_authority: 1,
                        sign_only: false,
                        dump_transaction_message: false,
                        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                        nonce_account: None,
                        nonce_authority: 0,
                        memo: None,
                        fee_payer: 0,
                        compute_unit_price: None,
                    },
                    signers: vec![
                        Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                        Box::new(read_keypair_file(&keypair_file).unwrap()),
                    ],
                }
            );
        }

        let test_bad_commission_kind = test_commands.clone().get_matches_from_safe(vec![
            "test",
            "vote-update-commission-bps",
            &pubkey_string,
            "transaction-fees",
            "250",
            &keypair_file,
        ]);
        assert_eq!(
            test_bad_commission_kind.unwrap_err().kind,
            clap::ErrorKind::InvalidValue
        );

        let test_bad_commission_kind_collector = test_commands.clone().get_matches_from_safe(vec![
            "test",
            "vote-update-commission-collector",
            &pubkey_string,
            "transaction-fees",
            &pubkey2_string,
            &keypair_file,
        ]);
        assert_eq!(
            test_bad_commission_kind_collector.unwrap_err().kind,
            clap::ErrorKind::InvalidValue
        );

        // Basis points are capped at 10000 (100%).
        let test_bad_commission_bps = test_commands.clone().get_matches_from_safe(vec![
            "test",
            "vote-update-commission-bps",
            &pubkey_string,
            "block-revenue",
            "10001",
            &keypair_file,
        ]);
        assert_eq!(
            test_bad_commission_bps.unwrap_err().kind,
            clap::ErrorKind::ValueValidation
        );

        // Test WithdrawFromVoteAccount subcommand
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair_file,
            &pubkey_string,
            "42",
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    withdraw_amount: SpendAmount::Some(42_000_000_000),
                    allow_vat_withdrawal: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(read_keypair_file(&default_keypair_file).unwrap())],
            }
        );

        // Test WithdrawFromVoteAccount subcommand
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair_file,
            &pubkey_string,
            "ALL",
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    withdraw_amount: SpendAmount::RentExempt,
                    allow_vat_withdrawal: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(read_keypair_file(&default_keypair_file).unwrap())],
            }
        );

        // Test WithdrawFromVoteAccount subcommand with the VAT withdrawal override
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair_file,
            &pubkey_string,
            "ALL",
            "--allow-vat-withdrawal",
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    withdraw_amount: SpendAmount::RentExempt,
                    allow_vat_withdrawal: true,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(read_keypair_file(&default_keypair_file).unwrap())],
            }
        );

        // Test WithdrawFromVoteAccount subcommand with authority
        let withdraw_authority = Keypair::new();
        let (withdraw_authority_file, mut tmp_file) = make_tmp_file();
        write_keypair(&withdraw_authority, tmp_file.as_file_mut()).unwrap();
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair_file,
            &pubkey_string,
            "42",
            "--authorized-withdrawer",
            &withdraw_authority_file,
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 1,
                    withdraw_amount: SpendAmount::Some(42_000_000_000),
                    allow_vat_withdrawal: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&withdraw_authority_file).unwrap())
                ],
            }
        );

        // Offline withdrawal signing requires an explicit acknowledgement that
        // the vote account balance and VAT reserve cannot be checked.
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair.pubkey().to_string(),
            &pubkey_string,
            "42",
            "--authorized-withdrawer",
            &withdraw_authority_file,
            "--blockhash",
            &blockhash_string,
            "--sign-only",
            "--fee-payer",
            &withdraw_authority_file,
        ]);
        assert!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).is_err()
        );

        // Test WithdrawFromVoteAccount subcommand with offline authority and
        // the VAT withdrawal acknowledgement.
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair.pubkey().to_string(),
            &pubkey_string,
            "42",
            "--authorized-withdrawer",
            &withdraw_authority_file,
            "--blockhash",
            &blockhash_string,
            "--sign-only",
            "--fee-payer",
            &withdraw_authority_file,
            "--allow-vat-withdrawal",
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: keypair.pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    withdraw_amount: SpendAmount::Some(42_000_000_000),
                    allow_vat_withdrawal: true,
                    sign_only: true,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Static(blockhash),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(
                    read_keypair_file(&withdraw_authority_file).unwrap()
                )],
            }
        );

        let authorized_sig = withdraw_authority.sign_message(&[0u8]);
        let authorized_signer = format!("{}={}", withdraw_authority.pubkey(), authorized_sig);
        let test_withdraw_from_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "withdraw-from-vote-account",
            &keypair.pubkey().to_string(),
            &pubkey_string,
            "42",
            "--authorized-withdrawer",
            &withdraw_authority.pubkey().to_string(),
            "--blockhash",
            &blockhash_string,
            "--signer",
            &authorized_signer,
            "--fee-payer",
            &withdraw_authority.pubkey().to_string(),
        ]);
        assert_eq!(
            parse_command(&test_withdraw_from_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::WithdrawFromVoteAccount {
                    vote_account_pubkey: keypair.pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    withdraw_amount: SpendAmount::Some(42_000_000_000),
                    allow_vat_withdrawal: false,
                    sign_only: false,
                    dump_transaction_message: false,
                    blockhash_query: BlockhashQuery::Validated(Source::Cluster, blockhash),
                    nonce_account: None,
                    nonce_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(Presigner::new(
                    &withdraw_authority.pubkey(),
                    &authorized_sig
                )),],
            }
        );

        // Test CloseVoteAccount subcommand
        let test_close_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "close-vote-account",
            &keypair_file,
            &pubkey_string,
        ]);
        assert_eq!(
            parse_command(&test_close_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CloseVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 0,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![Box::new(read_keypair_file(&default_keypair_file).unwrap())],
            }
        );

        // Test CloseVoteAccount subcommand with authority
        let withdraw_authority = Keypair::new();
        let (withdraw_authority_file, mut tmp_file) = make_tmp_file();
        write_keypair(&withdraw_authority, tmp_file.as_file_mut()).unwrap();
        let test_close_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "close-vote-account",
            &keypair_file,
            &pubkey_string,
            "--authorized-withdrawer",
            &withdraw_authority_file,
        ]);
        assert_eq!(
            parse_command(&test_close_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CloseVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 1,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: None,
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&withdraw_authority_file).unwrap())
                ],
            }
        );

        // Test CloseVoteAccount subcommand with authority w/ ComputeUnitPrice
        let withdraw_authority = Keypair::new();
        let (withdraw_authority_file, mut tmp_file) = make_tmp_file();
        write_keypair(&withdraw_authority, tmp_file.as_file_mut()).unwrap();
        let test_close_vote_account = test_commands.clone().get_matches_from(vec![
            "test",
            "close-vote-account",
            &keypair_file,
            &pubkey_string,
            "--authorized-withdrawer",
            &withdraw_authority_file,
            "--with-compute-unit-price",
            "99",
        ]);
        assert_eq!(
            parse_command(&test_close_vote_account, &default_signer, &mut None).unwrap(),
            CliCommandInfo {
                command: CliCommand::CloseVoteAccount {
                    vote_account_pubkey: read_keypair_file(&keypair_file).unwrap().pubkey(),
                    destination_account_pubkey: pubkey,
                    withdraw_authority: 1,
                    memo: None,
                    fee_payer: 0,
                    compute_unit_price: Some(99),
                },
                signers: vec![
                    Box::new(read_keypair_file(&default_keypair_file).unwrap()),
                    Box::new(read_keypair_file(&withdraw_authority_file).unwrap())
                ],
            }
        );
    }

    #[test]
    fn test_check_remaining_balance() {
        const RENT_EXEMPT_MINIMUM: u64 = 27_000_000;
        const PENDING_DELEGATOR_REWARDS: u64 = 5_000_000;
        const VAT_TO_RESERVE: u64 = 500_000;
        const BALANCE: u64 = 33_000_000;
        // Largest withdrawals leaving each applicable reserve behind.
        const MAX_WITHDRAWAL: u64 = BALANCE - RENT_EXEMPT_MINIMUM;
        const MAX_WITHDRAWAL_WITH_VAT: u64 = MAX_WITHDRAWAL - VAT_TO_RESERVE;
        const MAX_WITHDRAWAL_WITH_ALL_RESERVES: u64 =
            MAX_WITHDRAWAL_WITH_VAT - PENDING_DELEGATOR_REWARDS;

        // Without pending rewards, only the rent-exempt minimum must remain.
        check_remaining_balance(BALANCE, MAX_WITHDRAWAL, RENT_EXEMPT_MINIMUM, 0, 0).unwrap();
        check_remaining_balance(BALANCE, MAX_WITHDRAWAL + 1, RENT_EXEMPT_MINIMUM, 0, 0)
            .unwrap_err();

        // The VAT reserve is protected by default.
        check_remaining_balance(
            BALANCE,
            MAX_WITHDRAWAL_WITH_VAT,
            RENT_EXEMPT_MINIMUM,
            0,
            VAT_TO_RESERVE,
        )
        .unwrap();
        check_remaining_balance(
            BALANCE,
            MAX_WITHDRAWAL_WITH_VAT + 1,
            RENT_EXEMPT_MINIMUM,
            0,
            VAT_TO_RESERVE,
        )
        .unwrap_err();

        // Pending rewards must remain in the account alongside the VAT reserve.
        check_remaining_balance(
            BALANCE,
            MAX_WITHDRAWAL_WITH_ALL_RESERVES,
            RENT_EXEMPT_MINIMUM,
            PENDING_DELEGATOR_REWARDS,
            VAT_TO_RESERVE,
        )
        .unwrap();
        check_remaining_balance(
            BALANCE,
            MAX_WITHDRAWAL_WITH_ALL_RESERVES + 1,
            RENT_EXEMPT_MINIMUM,
            PENDING_DELEGATOR_REWARDS,
            VAT_TO_RESERVE,
        )
        .unwrap_err();

        // Closing requires the VAT withdrawal override and no pending rewards.
        check_remaining_balance(BALANCE, BALANCE, RENT_EXEMPT_MINIMUM, 0, VAT_TO_RESERVE)
            .unwrap_err();
        check_remaining_balance(BALANCE, BALANCE, RENT_EXEMPT_MINIMUM, 0, 0).unwrap();
        check_remaining_balance(
            BALANCE,
            BALANCE,
            RENT_EXEMPT_MINIMUM,
            PENDING_DELEGATOR_REWARDS,
            0,
        )
        .unwrap_err();
    }
}
