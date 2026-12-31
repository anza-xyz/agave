#![allow(clippy::arithmetic_side_effects)]
mod typed;
use {
    agave_votor_messages::consensus_message::BLS_KEYPAIR_DERIVE_SEED,
    bip39::{Language, Mnemonic},
    clap::{
        Arg, ArgAction, ArgMatches, Command, builder::ValueParser, crate_description, crate_name,
        value_parser,
    },
    rand::RngCore,
    solana_bls_signatures::keypair::Keypair as BLSKeypair,
    solana_clap_v3_utils::{
        DisplayError,
        input_parsers::{
            STDOUT_OUTFILE_TOKEN,
            signer::{SignerSource, SignerSourceKind, SignerSourceParserBuilder},
        },
        keygen::{
            KeyGenerationCommonArgs, NO_OUTFILE_ARG, check_for_overwrite,
            derivation_path::{acquire_derivation_path, derivation_path_arg},
            mnemonic::{
                acquire_passphrase_and_message, no_passphrase_and_message, try_get_language,
                try_get_word_count,
            },
            no_outfile_arg,
        },
        keypair::{
            SKIP_SEED_PHRASE_VALIDATION_ARG, keypair_from_seed_phrase, keypair_from_source,
            prompt_passphrase, signer_from_source,
        },
    },
    solana_cli_config::{CONFIG_FILE, Config},
    solana_instruction::{AccountMeta, Instruction},
    solana_keypair::{
        Keypair, keypair_from_seed, seed_derivable::keypair_from_seed_and_derivation_path,
    },
    solana_message::Message,
    solana_pubkey::Pubkey,
    solana_remote_wallet::remote_wallet::RemoteWalletManager,
    solana_signer::{EncodableKey, Signer},
    std::{
        collections::HashSet,
        error,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread,
        time::Instant,
    },
};

mod smallest_length_44_public_key {
    use solana_pubkey::Pubkey;

    pub(super) static PUBKEY: Pubkey =
        Pubkey::from_str_const("21111111111111111111111111111111111111111111");

    #[test]
    fn assert_length() {
        use crate::smallest_length_44_public_key;
        assert_eq!(smallest_length_44_public_key::PUBKEY.to_string().len(), 44);
    }
}

struct GrindMatch {
    starts: String,
    ends: String,
    count: AtomicU64,
}

#[derive(Debug, Clone)]
enum GrindType {
    Starts,
    Ends,
    StartsAndEnds,
}

fn grind_parser(grind_type: GrindType) -> ValueParser {
    ValueParser::from(move |v: &str| -> Result<String, String> {
        let (required_div_count, prefix_suffix) = match grind_type {
            GrindType::Starts => (1, "PREFIX"),
            GrindType::Ends => (1, "SUFFIX"),
            GrindType::StartsAndEnds => (2, "PREFIX and SUFFIX"),
        };
        if v.matches(':').count() != required_div_count || (v.starts_with(':') || v.ends_with(':'))
        {
            return Err(format!("Expected : between {prefix_suffix} and COUNT"));
        }
        // `args` is guaranteed to have length at least 1 by the previous if statement
        let mut args: Vec<&str> = v.split(':').collect();
        let count = args.pop().unwrap().parse::<u64>();
        for arg in args.iter() {
            if arg.is_empty() || arg.len() > 44 {
                return Err("Address patterns must contain 1 to 44 base58 characters".into());
            }
            bs58::decode(arg)
                .into_vec()
                .map_err(|err| format!("{}: {:?}", args[0], err))?;
        }
        if count.is_err() || count.unwrap() == 0 {
            return Err(String::from("Expected COUNT to be of type u64"));
        }
        Ok(v.to_string())
    })
}

fn get_keypair_from_matches(
    matches: &ArgMatches,
    config: Config,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<Box<dyn Signer>, Box<dyn error::Error>> {
    let config_source;
    let keypair_source = if matches.try_contains_id("keypair")? {
        matches.get_one::<SignerSource>("keypair").unwrap()
    } else if !config.keypair_path.is_empty() {
        config_source = SignerSource::parse(&config.keypair_path)?;
        &config_source
    } else {
        let mut path = dirs_next::home_dir().expect("home directory");
        path.extend([".config", "solana", "id.json"]);
        config_source = SignerSource::parse(path.to_str().unwrap())?;
        &config_source
    };
    signer_from_source(matches, keypair_source, "pubkey recovery", wallet_manager)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "scheme", content = "seeds", rename_all = "lowercase")]
enum TypedSigner {
    Ed25519([u8; Keypair::SECRET_KEY_LENGTH]),
    #[serde(rename = "ml-dsa-44")]
    MlDsa44([u8; 32]),
}

impl EncodableKey for TypedSigner {
    fn read<R: std::io::Read>(reader: &mut R) -> Result<Self, Box<dyn error::Error>> {
        Ok(serde_json::from_reader(reader)?)
    }

    fn write<W: std::io::Write>(&self, writer: &mut W) -> Result<String, Box<dyn error::Error>> {
        let json = serde_json::to_string(self)?;
        writer.write_all(json.as_bytes())?;
        Ok(json)
    }
}

fn output_keypair(
    keypair: &Keypair,
    outfile: &str,
    source: &str,
    typed: bool,
) -> Result<(), Box<dyn error::Error>> {
    if typed {
        output_key(
            &TypedSigner::Ed25519(*keypair.secret_bytes()),
            outfile,
            source,
        )
    } else {
        output_key(keypair, outfile, source)
    }
}

fn output_key(
    key: &impl EncodableKey,
    outfile: &str,
    source: &str,
) -> Result<(), Box<dyn error::Error>> {
    if outfile == STDOUT_OUTFILE_TOKEN {
        key.write(&mut std::io::stdout())?;
    } else {
        key.write_to_file(outfile)?;
        println!("Wrote {source} to {outfile}");
    }
    Ok(())
}

fn grind_print_info(grind_matches: &[GrindMatch], num_threads: usize) {
    println!("Searching with {num_threads} threads for:");
    for gm in grind_matches {
        let mut msg = Vec::<String>::new();
        if gm.count.load(Ordering::Relaxed) > 1 {
            msg.push("pubkeys".to_string());
            msg.push("start".to_string());
            msg.push("end".to_string());
        } else {
            msg.push("pubkey".to_string());
            msg.push("starts".to_string());
            msg.push("ends".to_string());
        }
        println!(
            "\t{} {} that {} with '{}' and {} with '{}'",
            gm.count.load(Ordering::Relaxed),
            msg[0],
            msg[1],
            gm.starts,
            msg[2],
            gm.ends
        );
    }
}

fn grind_parse_args(
    ignore_case: bool,
    starts_with_args: HashSet<String>,
    ends_with_args: HashSet<String>,
    starts_and_ends_with_args: HashSet<String>,
    num_threads: usize,
) -> Vec<GrindMatch> {
    let mut grind_matches = Vec::<GrindMatch>::new();
    for sw in starts_with_args {
        let args: Vec<&str> = sw.split(':').collect();
        grind_matches.push(GrindMatch {
            starts: if ignore_case {
                args[0].to_lowercase()
            } else {
                args[0].to_string()
            },
            ends: "".to_string(),
            count: AtomicU64::new(args[1].parse::<u64>().unwrap()),
        });
    }
    for ew in ends_with_args {
        let args: Vec<&str> = ew.split(':').collect();
        grind_matches.push(GrindMatch {
            starts: "".to_string(),
            ends: if ignore_case {
                args[0].to_lowercase()
            } else {
                args[0].to_string()
            },
            count: AtomicU64::new(args[1].parse::<u64>().unwrap()),
        });
    }
    for swew in starts_and_ends_with_args {
        let args: Vec<&str> = swew.split(':').collect();
        grind_matches.push(GrindMatch {
            starts: if ignore_case {
                args[0].to_lowercase()
            } else {
                args[0].to_string()
            },
            ends: if ignore_case {
                args[1].to_lowercase()
            } else {
                args[1].to_string()
            },
            count: AtomicU64::new(args[2].parse::<u64>().unwrap()),
        });
    }
    grind_print_info(&grind_matches, num_threads);
    grind_matches
}

fn app<'a>(num_threads: &'a str, crate_version: &'a str) -> Command<'a> {
    let typed = Arg::new("typed").long("typed").help(
        "Write a JSON object with the scheme and the 32-byte secret seed in \"seeds\" \
         instead of the 64-byte keypair array",
    );
    let scheme = Arg::new("scheme")
        .long("scheme")
        .takes_value(true)
        .possible_values(["ed25519", "ml-dsa-44"])
        .default_value("ed25519")
        .help("Signature scheme. ML-DSA-44 always writes typed JSON");
    Command::new(crate_name!())
        .about(crate_description!())
        .version(crate_version)
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg({
            let arg = Arg::new("config_file")
                .short('C')
                .long("config")
                .value_name("FILEPATH")
                .takes_value(true)
                .global(true)
                .help("Configuration file to use");
            if let Some(ref config_file) = *CONFIG_FILE {
                arg.default_value(config_file)
            } else {
                arg
            }
        })
        .subcommand(
            Command::new("verify")
                .about("Verify a keypair can sign and verify a message.")
                .arg(
                    Arg::new("pubkey")
                        .index(1)
                        .value_name("PUBKEY")
                        .takes_value(true)
                        .required(true)
                        .help("Public key"),
                )
                .arg(
                    Arg::new("keypair")
                        .index(2)
                        .value_name("KEYPAIR")
                        .takes_value(true)
                        .value_parser(SignerSourceParserBuilder::default().allow_all().build())
                        .help("Filepath or URL to a keypair"),
                ),
        )
        .subcommand(
            Command::new("new")
                .arg(scheme.clone().requires_if("ml-dsa-44", "outfile"))
                .arg(typed.clone().conflicts_with(NO_OUTFILE_ARG.name))
                .about(
                    "Generate new keypair file from a random seed phrase and optional BIP39 \
                     passphrase",
                )
                .disable_version_flag(true)
                .arg(
                    Arg::new("outfile")
                        .short('o')
                        .long("outfile")
                        .value_name("FILEPATH")
                        .takes_value(true)
                        .help("Path to generated file"),
                )
                .arg(
                    Arg::new("force")
                        .short('f')
                        .long("force")
                        .help("Overwrite the output file if it exists"),
                )
                .arg(Arg::new("silent").short('s').long("silent").help(
                    "Do not display seed phrase. Useful when piping output to other programs that \
                     prompt for user input, like gpg",
                ))
                .arg(derivation_path_arg())
                .key_generation_common_args()
                .arg(no_outfile_arg().conflicts_with_all(&["outfile", "silent"])),
        )
        .subcommand(
            Command::new("grind")
                .arg(scheme.clone())
                .arg(typed.clone().conflicts_with(NO_OUTFILE_ARG.name))
                .about("Grind for vanity keypairs")
                .disable_version_flag(true)
                .arg(
                    Arg::new("ignore_case")
                        .long("ignore-case")
                        .help("Performs case insensitive matches"),
                )
                .arg(
                    Arg::new("starts_with")
                        .long("starts-with")
                        .value_name("PREFIX:COUNT")
                        .number_of_values(1)
                        .takes_value(true)
                        .action(ArgAction::Append)
                        .multiple_values(true)
                        .value_parser(grind_parser(GrindType::Starts))
                        .help(
                            "Saves specified number of keypairs whos public key starts with the \
                             indicated prefix\nExample: --starts-with sol:4\nPREFIX type is \
                             Base58\nCOUNT type is u64",
                        ),
                )
                .arg(
                    Arg::new("ends_with")
                        .long("ends-with")
                        .value_name("SUFFIX:COUNT")
                        .number_of_values(1)
                        .takes_value(true)
                        .action(ArgAction::Append)
                        .multiple_values(true)
                        .value_parser(grind_parser(GrindType::Ends))
                        .help(
                            "Saves specified number of keypairs whos public key ends with the \
                             indicated suffix\nExample: --ends-with ana:4\nSUFFIX type is \
                             Base58\nCOUNT type is u64",
                        ),
                )
                .arg(
                    Arg::new("starts_and_ends_with")
                        .long("starts-and-ends-with")
                        .value_name("PREFIX:SUFFIX:COUNT")
                        .number_of_values(1)
                        .takes_value(true)
                        .action(ArgAction::Append)
                        .multiple_values(true)
                        .value_parser(grind_parser(GrindType::StartsAndEnds))
                        .help(
                            "Saves specified number of keypairs whos public key starts and ends \
                             with the indicated prefix and suffix\nExample: \
                             --starts-and-ends-with sol:ana:4\nPREFIX and SUFFIX type is \
                             Base58\nCOUNT type is u64",
                        ),
                )
                .arg(
                    Arg::new("num_threads")
                        .long("num-threads")
                        .value_name("NUMBER")
                        .takes_value(true)
                        .value_parser(value_parser!(usize))
                        .default_value(num_threads)
                        .help("Specify the number of grind threads"),
                )
                .arg(Arg::new("use_mnemonic").long("use-mnemonic").help(
                    "Generate using a mnemonic key phrase.  Expect a significant slowdown in this \
                     mode",
                ))
                .arg(derivation_path_arg().requires("use_mnemonic"))
                .key_generation_common_args()
                .arg(
                    no_outfile_arg()
                        // Require a seed phrase to avoid generating a keypair
                        // but having no way to get the private key
                        .requires("use_mnemonic"),
                ),
        )
        .subcommand(
            Command::new("sign-transaction")
                .about("Sign an unsigned base64 Solana v2 message and print the base64 transaction")
                .arg(
                    Arg::new("message")
                        .required(true)
                        .value_name("BASE64_MESSAGE"),
                )
                .arg(
                    Arg::new("signers")
                        .required(true)
                        .multiple_values(true)
                        .value_name("KEYPAIR")
                        .help("Typed JSON keypair files in message signer order"),
                ),
        )
        .subcommand(
            Command::new("pubkey")
                .arg(
                    Arg::new("typed")
                        .long("typed")
                        .requires("keypair")
                        .help("Read a typed JSON keypair file"),
                )
                .about("Display the pubkey from a keypair file")
                .disable_version_flag(true)
                .arg(
                    Arg::new("keypair")
                        .index(1)
                        .value_name("KEYPAIR")
                        .takes_value(true)
                        .value_parser(SignerSourceParserBuilder::default().allow_all().build())
                        .help("Filepath or URL to a keypair"),
                )
                .arg(
                    Arg::new(SKIP_SEED_PHRASE_VALIDATION_ARG.name)
                        .long(SKIP_SEED_PHRASE_VALIDATION_ARG.long)
                        .help(SKIP_SEED_PHRASE_VALIDATION_ARG.help),
                )
                .arg(
                    Arg::new("outfile")
                        .short('o')
                        .long("outfile")
                        .value_name("FILEPATH")
                        .takes_value(true)
                        .help("Path to generated file"),
                )
                .arg(
                    Arg::new("force")
                        .short('f')
                        .long("force")
                        .help("Overwrite the output file if it exists"),
                ),
        )
        .subcommand(
            Command::new("bls-pubkey")
                .alias("bls_pubkey")
                .about("Display the compressed BLS pubkey derived from given ed25519 keypair file")
                .disable_version_flag(true)
                .arg(
                    Arg::new("keypair")
                        .index(1)
                        .value_name("KEYPAIR")
                        .takes_value(true)
                        .required(true)
                        .value_parser(SignerSourceParserBuilder::default().allow_all().build())
                        .help("Filepath or URL to a keypair"),
                )
                .arg(
                    Arg::new(SKIP_SEED_PHRASE_VALIDATION_ARG.name)
                        .long(SKIP_SEED_PHRASE_VALIDATION_ARG.long)
                        .help(SKIP_SEED_PHRASE_VALIDATION_ARG.help),
                )
                .arg(
                    Arg::new("outfile")
                        .short('o')
                        .long("outfile")
                        .value_name("FILEPATH")
                        .takes_value(true)
                        .help("Path to generated file"),
                )
                .arg(
                    Arg::new("force")
                        .short('f')
                        .long("force")
                        .help("Overwrite the output file if it exists"),
                ),
        )
        .subcommand(
            Command::new("recover")
                .arg(scheme.requires_if("ml-dsa-44", "outfile"))
                .arg(derivation_path_arg())
                .arg(typed)
                .about(
                    "Recover keypair from seed phrase and optional BIP39 passphrase, or from a \
                     base58-encoded keypair",
                )
                .disable_version_flag(true)
                .arg(
                    Arg::new("prompt_signer")
                        .index(1)
                        .value_name("KEYPAIR")
                        .takes_value(true)
                        .value_parser(
                            SignerSourceParserBuilder::default()
                                .allow_prompt()
                                .allow_legacy()
                                .allow_base58_keypair()
                                .build(),
                        )
                        .help(
                            "`prompt:` URI scheme, `ASK` keyword, or base58-encoded keypair string",
                        ),
                )
                .arg(
                    Arg::new("outfile")
                        .short('o')
                        .long("outfile")
                        .value_name("FILEPATH")
                        .takes_value(true)
                        .help("Path to generated file"),
                )
                .arg(
                    Arg::new("force")
                        .short('f')
                        .long("force")
                        .help("Overwrite the output file if it exists"),
                )
                .arg(
                    Arg::new(SKIP_SEED_PHRASE_VALIDATION_ARG.name)
                        .long(SKIP_SEED_PHRASE_VALIDATION_ARG.long)
                        .help(SKIP_SEED_PHRASE_VALIDATION_ARG.help),
                ),
        )
}

fn generate_mnemonic(language: Language, word_count: usize) -> Result<Mnemonic, bip39::Error> {
    if !(12..=24).contains(&word_count) || !word_count.is_multiple_of(3) {
        return Err(bip39::Error::BadWordCount(word_count));
    }
    let mut entropy = [0u8; 32];
    let entropy = &mut entropy[..word_count / 3 * 4];
    rand::rng().fill_bytes(entropy);
    Mnemonic::from_entropy_in(language, entropy)
}

fn write_pubkey_file(outfile: &str, pubkey: Pubkey) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let printable = format!("{pubkey}");
    let serialized = serde_json::to_string(&printable)?;

    if let Some(outdir) = std::path::Path::new(&outfile).parent() {
        std::fs::create_dir_all(outdir)?;
    }
    let mut f = std::fs::File::create(outfile)?;
    f.write_all(&serialized.into_bytes())?;

    Ok(())
}

fn format_bls_pubkey_compressed(bls_pubkey_compressed: &[u8]) -> String {
    bs58::encode(bls_pubkey_compressed).into_string()
}

fn write_bls_pubkey_file(
    outfile: &str,
    bls_pubkey_compressed: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let printable = format_bls_pubkey_compressed(bls_pubkey_compressed);
    let serialized = serde_json::to_string(&printable)?;

    if let Some(outdir) = std::path::Path::new(&outfile).parent() {
        std::fs::create_dir_all(outdir)?;
    }
    let mut f = std::fs::File::create(outfile)?;
    f.write_all(&serialized.into_bytes())?;

    Ok(())
}

fn main() -> Result<(), Box<dyn error::Error>> {
    let default_num_threads = num_cpus::get().to_string();
    let matches = app(&default_num_threads, solana_version::version!())
        .try_get_matches()
        .unwrap_or_else(|e| e.exit());
    do_main(&matches).map_err(|err| DisplayError::new_as_boxed(err).into())
}

fn do_main(matches: &ArgMatches) -> Result<(), Box<dyn error::Error>> {
    let config = if let Some(config_file) = matches.try_get_one::<String>("config_file")? {
        Config::load(config_file).unwrap_or_default()
    } else {
        Config::default()
    };

    let mut wallet_manager = None;

    let subcommand = matches.subcommand().unwrap();

    match subcommand {
        ("sign-transaction", matches) => {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            let message = STANDARD.decode(matches.value_of("message").unwrap())?;
            let signers = matches
                .values_of("signers")
                .unwrap()
                .map(TypedSigner::read_from_file)
                .collect::<Result<Vec<_>, _>>()?;
            println!(
                "{}",
                STANDARD.encode(typed::sign_transaction(message, &signers)?)
            );
        }
        ("pubkey", matches) => {
            let pubkey = if matches.is_present("typed") {
                let SignerSourceKind::Filepath(path) =
                    &matches.get_one::<SignerSource>("keypair").unwrap().kind
                else {
                    return Err("--typed requires a keypair file".into());
                };
                TypedSigner::read_from_file(path)?.pubkey()
            } else {
                get_keypair_from_matches(matches, config, &mut wallet_manager)?.try_pubkey()?
            };

            if matches.try_contains_id("outfile")? {
                let outfile = matches.get_one::<String>("outfile").unwrap();
                check_for_overwrite(outfile, matches)?;
                write_pubkey_file(outfile, pubkey)?;
            } else {
                println!("{pubkey}");
            }
        }
        ("bls-pubkey", matches) => {
            let keypair = get_keypair_from_matches(matches, config, &mut wallet_manager)?;
            let bls_keypair = BLSKeypair::derive_from_signer(&keypair, BLS_KEYPAIR_DERIVE_SEED)?;
            let bls_pubkey_compressed = bls_keypair.public.to_bytes_compressed();

            if matches.try_contains_id("outfile")? {
                let outfile = matches.get_one::<String>("outfile").unwrap();
                check_for_overwrite(outfile, matches)?;
                write_bls_pubkey_file(outfile, &bls_pubkey_compressed)?;
            } else {
                println!("{}", format_bls_pubkey_compressed(&bls_pubkey_compressed));
            }
        }
        ("new", matches) => {
            let mut path = dirs_next::home_dir().expect("home directory");
            let outfile = if matches.try_contains_id("outfile")? {
                matches.get_one::<String>("outfile").map(|s| s.as_str())
            } else if matches.try_contains_id(NO_OUTFILE_ARG.name)? {
                None
            } else {
                path.extend([".config", "solana", "id.json"]);
                Some(path.to_str().unwrap())
            };

            match outfile {
                Some(STDOUT_OUTFILE_TOKEN) => (),
                Some(outfile) => check_for_overwrite(outfile, matches)?,
                None => (),
            }

            let word_count = try_get_word_count(matches)?.unwrap();
            let language = try_get_language(matches)?.unwrap();

            let silent = matches.try_contains_id("silent")?;
            if !silent {
                println!("Generating a new keypair");
            }

            let derivation_path = acquire_derivation_path(matches)?;
            let ml_dsa = matches.value_of("scheme") == Some("ml-dsa-44");

            let mnemonic = generate_mnemonic(language, word_count)
                .map_err(|e| format!("Unable to generate mnemonic: {e}"))?;
            let (passphrase, passphrase_message) = acquire_passphrase_and_message(matches)
                .map_err(|err| format!("Unable to acquire passphrase: {err}"))?;

            let seed = mnemonic.to_seed(&passphrase);
            let public_info = if ml_dsa {
                let signer = TypedSigner::ml_dsa(&seed, derivation_path)?;
                output_key(
                    &signer,
                    outfile.expect("required by --scheme ml-dsa-44"),
                    "new keypair",
                )?;
                format!("ML-DSA-44 address: {}", signer.pubkey())
            } else {
                let keypair = match derivation_path {
                    Some(_) => keypair_from_seed_and_derivation_path(&seed, derivation_path),
                    None => keypair_from_seed(&seed),
                }?;
                if let Some(outfile) = outfile {
                    output_keypair(
                        &keypair,
                        outfile,
                        "new keypair",
                        matches.try_contains_id("typed")?,
                    )
                    .map_err(|err| format!("Unable to write {outfile}: {err}"))?;
                }
                format!("pubkey: {}", keypair.pubkey())
            };

            if !silent {
                let phrase = mnemonic.to_string();
                let divider = String::from_utf8(vec![b'='; phrase.len()]).unwrap();
                println!(
                    "{divider}\n{public_info}\n{divider}\nSave this seed phrase{passphrase_message} \
                     to recover your new keypair:\n{phrase}\n{divider}"
                );
            }
        }
        ("recover", matches) => {
            let mut path = dirs_next::home_dir().expect("home directory");
            let outfile = if matches.try_contains_id("outfile")? {
                matches.get_one::<String>("outfile").unwrap()
            } else {
                path.extend([".config", "solana", "id.json"]);
                path.to_str().unwrap()
            };

            if outfile != STDOUT_OUTFILE_TOKEN {
                check_for_overwrite(outfile, matches)?;
            }

            if matches.value_of("scheme") == Some("ml-dsa-44") {
                if matches.try_contains_id("prompt_signer")?
                    || matches.try_contains_id(SKIP_SEED_PHRASE_VALIDATION_ARG.name)?
                {
                    return Err("ML-DSA-44 recovery requires a validated seed phrase; omit KEYPAIR and --skip-seed-phrase-validation".into());
                }
                let phrase = rpassword::prompt_password("[recover] ML-DSA-44 seed phrase: ")?;
                let mnemonic = Mnemonic::parse(phrase.trim())?;
                let passphrase =
                    prompt_passphrase("[recover] BIP39 passphrase (ENTER for none): ")?;
                let signer = TypedSigner::ml_dsa(
                    &mnemonic.to_seed(&passphrase),
                    acquire_derivation_path(matches)?,
                )?;
                eprintln!(
                    "Recovered ML-DSA-44 address: {}. Continue? (y/n)",
                    signer.pubkey()
                );
                let mut reply = String::new();
                std::io::stdin().read_line(&mut reply)?;
                if !reply.trim().eq_ignore_ascii_case("y") {
                    return Err("Recovery cancelled".into());
                }
                return output_key(&signer, outfile, "recovered keypair");
            }
            if matches.is_present("derivation_path") {
                return Err("Use a prompt: URI to recover Ed25519 with a derivation path".into());
            }
            let keypair_name = "recover";
            let keypair =
                if let Some(source) = matches.try_get_one::<SignerSource>("prompt_signer")? {
                    keypair_from_source(matches, source, keypair_name, true)?
                } else {
                    let skip_validation =
                        matches.try_contains_id(SKIP_SEED_PHRASE_VALIDATION_ARG.name)?;
                    keypair_from_seed_phrase(keypair_name, skip_validation, true, None, true)?
                };
            output_keypair(
                &keypair,
                outfile,
                "recovered keypair",
                matches.try_contains_id("typed")?,
            )?;
        }
        ("grind", matches) => {
            let ml_dsa = matches.value_of("scheme") == Some("ml-dsa-44");
            let ignore_case = matches.try_contains_id("ignore_case")?;

            let starts_with_args = if matches.try_contains_id("starts_with")? {
                matches
                    .get_many::<String>("starts_with")
                    .unwrap()
                    .map(|s| {
                        if ignore_case {
                            s.to_lowercase()
                        } else {
                            s.to_owned()
                        }
                    })
                    .collect()
            } else {
                HashSet::new()
            };
            let ends_with_args = if matches.try_contains_id("ends_with")? {
                matches
                    .get_many::<String>("ends_with")
                    .unwrap()
                    .map(|s| {
                        if ignore_case {
                            s.to_lowercase()
                        } else {
                            s.to_owned()
                        }
                    })
                    .collect()
            } else {
                HashSet::new()
            };
            let starts_and_ends_with_args = if matches.try_contains_id("starts_and_ends_with")? {
                matches
                    .get_many::<String>("starts_and_ends_with")
                    .unwrap()
                    .map(|s| {
                        if ignore_case {
                            s.to_lowercase()
                        } else {
                            s.to_owned()
                        }
                    })
                    .collect()
            } else {
                HashSet::new()
            };

            if starts_with_args.is_empty()
                && ends_with_args.is_empty()
                && starts_and_ends_with_args.is_empty()
            {
                return Err(
                    "Error: No keypair search criteria provided (--starts-with or --ends-with or \
                     --starts-and-ends-with)"
                        .into(),
                );
            }

            let num_threads = *matches.get_one::<usize>("num_threads").unwrap();

            let grind_matches = grind_parse_args(
                ignore_case,
                starts_with_args,
                ends_with_args,
                starts_and_ends_with_args,
                num_threads,
            );

            let use_mnemonic = matches.try_contains_id("use_mnemonic")?;

            let derivation_path = acquire_derivation_path(matches)?;

            let word_count = try_get_word_count(matches)?.unwrap();
            let language = try_get_language(matches)?.unwrap();

            let (passphrase, passphrase_message) = if use_mnemonic {
                acquire_passphrase_and_message(matches).unwrap()
            } else {
                no_passphrase_and_message()
            };
            let no_outfile = matches.try_contains_id(NO_OUTFILE_ARG.name)?;
            let typed = matches.try_contains_id("typed")?;

            // The vast majority of base58 encoded public keys have length 44, but
            // these only encapsulate prefixes 1-9 and A-H.  If the user is searching
            // for a keypair that starts with a prefix of J-Z or a-z, then there is no
            // reason to waste time searching for a keypair that will never match
            static BS58_ALPHABET: &str =
                "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
            let skip_len_44_pubkeys = grind_matches.iter().all(|g| {
                // If we are ignoring the case, upper-case the search string.
                // Uppercase letters are always earlier in the alphabet, thus smaller.
                let target_key = if ignore_case {
                    g.starts
                        .chars()
                        .map(|c| {
                            let up = c.to_ascii_uppercase();
                            if BS58_ALPHABET.contains(up) { up } else { c }
                        })
                        .collect()
                } else {
                    g.starts.clone()
                };
                let target_key =
                    target_key + &(0..44 - g.starts.len()).map(|_| "1").collect::<String>();
                match bs58::decode(target_key).into_vec() {
                    Ok(out) => out.len() > 32,
                    Err(_) => false,
                }
            });
            let grind_matches_thread_safe = Arc::new(grind_matches);
            let attempts = Arc::new(AtomicU64::new(1));
            let found = Arc::new(AtomicU64::new(0));
            let start = Instant::now();
            let done = Arc::new(AtomicBool::new(false));

            let thread_handles: Vec<_> = (0..num_threads)
                .map(|_| {
                    let done = done.clone();
                    let attempts = attempts.clone();
                    let found = found.clone();
                    let grind_matches_thread_safe = grind_matches_thread_safe.clone();
                    let passphrase = passphrase.clone();
                    let passphrase_message = passphrase_message.clone();
                    let derivation_path = derivation_path.clone();

                    thread::spawn(move || {
                        loop {
                            if done.load(Ordering::Relaxed) {
                                break;
                            }
                            let attempts = attempts.fetch_add(1, Ordering::Relaxed);
                            if attempts.is_multiple_of(1_000_000) {
                                println!(
                                    "Searched {} keypairs in {}s. {} matches found.",
                                    attempts,
                                    start.elapsed().as_secs(),
                                    found.load(Ordering::Relaxed),
                                );
                            }
                            let (candidate, phrase) = if use_mnemonic {
                                let mnemonic = generate_mnemonic(language, word_count)
                                    .expect("CLI word count is always a valid BIP39 length");
                                let seed = mnemonic.to_seed(&passphrase);
                                let candidate = if ml_dsa {
                                    TypedSigner::ml_dsa(&seed, derivation_path.clone()).unwrap()
                                } else {
                                    let keypair = match derivation_path {
                                        Some(_) => keypair_from_seed_and_derivation_path(
                                            &seed,
                                            derivation_path.clone(),
                                        ),
                                        None => keypair_from_seed(&seed),
                                    }
                                    .unwrap();
                                    TypedSigner::Ed25519(*keypair.secret_bytes())
                                };
                                (candidate, mnemonic.to_string())
                            } else if ml_dsa {
                                (TypedSigner::MlDsa44(rand::random()), String::new())
                            } else {
                                (TypedSigner::Ed25519(rand::random()), String::new())
                            };
                            let address = candidate.pubkey();
                            // Skip keypairs that will never match the user specified prefix
                            if skip_len_44_pubkeys
                                && address >= smallest_length_44_public_key::PUBKEY
                            {
                                continue;
                            }
                            let mut pubkey = bs58::encode(address).into_string();
                            if ignore_case {
                                pubkey = pubkey.to_lowercase();
                            }
                            let mut total_matches_found = 0;
                            for i in 0..grind_matches_thread_safe.len() {
                                if grind_matches_thread_safe[i].count.load(Ordering::Relaxed) == 0 {
                                    total_matches_found += 1;
                                    continue;
                                }

                                // A check immediately after arg parsing ensures that some keypair
                                // search criteria is supplied. That is, one of `.starts` or `.ends`
                                // will be a non-empty `String`. If the search criteria only specifies
                                // one of these parameters, an empty `String` is used for the other.
                                //
                                // `String::starts_with("")` and `String::ends_with("")` return true for
                                // for all strings so calling those two functions with the match strings
                                // is sufficient for evaluating a candidate keypair.
                                //
                                // Note that the below logic works if no search criteria is given - no
                                // search criteria means any pubkey will match
                                let pubkey_matches_start =
                                    pubkey.starts_with(&grind_matches_thread_safe[i].starts);
                                let pubkey_matches_end =
                                    pubkey.ends_with(&grind_matches_thread_safe[i].ends);

                                if pubkey_matches_start && pubkey_matches_end {
                                    if grind_matches_thread_safe[i]
                                        .count
                                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                                            n.checked_sub(1)
                                        })
                                        .is_err()
                                    {
                                        continue;
                                    }
                                    found.fetch_add(1, Ordering::Relaxed);
                                    if !no_outfile {
                                        let file = format!("{address}.json");
                                        match &candidate {
                                            TypedSigner::Ed25519(seed) if !typed => output_key(
                                                &Keypair::new_from_array(*seed),
                                                &file,
                                                "keypair",
                                            ),
                                            _ => output_key(&candidate, &file, "keypair"),
                                        }
                                        .unwrap();
                                    }
                                    if use_mnemonic {
                                        let divider =
                                            String::from_utf8(vec![b'='; phrase.len()]).unwrap();
                                        println!(
                                            "{divider}\nFound matching key {address}\n\n\
                                             Save this seed phrase{passphrase_message} to \
                                             recover your new keypair:\n{phrase}\n{divider}"
                                        );
                                    }
                                }
                            }
                            if total_matches_found == grind_matches_thread_safe.len() {
                                done.store(true, Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect();

            for thread_handle in thread_handles {
                thread_handle.join().unwrap();
            }
        }
        ("verify", matches) => {
            let keypair = get_keypair_from_matches(matches, config, &mut wallet_manager)?;
            let simple_message = Message::new(
                &[Instruction::new_with_wincode(
                    Pubkey::default(),
                    &0,
                    vec![AccountMeta::new(keypair.pubkey(), true)],
                )],
                Some(&keypair.pubkey()),
            )
            .serialize();
            let signature = keypair.try_sign_message(&simple_message)?;
            let pubkey_bs58 = matches.try_get_one::<String>("pubkey")?.unwrap();
            let pubkey = bs58::decode(pubkey_bs58)
                .into_vec()
                .map_err(|err| format!("Invalid public key {pubkey_bs58}: {err}"))?;
            if signature.verify(&pubkey, &simple_message) {
                println!("Verification for public key: {pubkey_bs58}: Success");
            } else {
                let err_msg = format!("Verification for public key: {pubkey_bs58}: Failed");
                return Err(err_msg.into());
            }
        }
        _ => unreachable!(),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_keypair::{read_keypair_file, write_keypair_file},
        tempfile::{TempDir, tempdir},
    };

    fn read_pubkey_file(infile: &str) -> Result<Pubkey, Box<dyn std::error::Error>> {
        let f = std::fs::File::open(infile)?;
        let printable: String = serde_json::from_reader(f)?;

        use std::str::FromStr;
        Ok(Pubkey::from_str(&printable)?)
    }

    fn read_bls_pubkey_file(infile: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let f = std::fs::File::open(infile)?;
        let printable: String = serde_json::from_reader(f)?;

        Ok(bs58::decode(printable).into_vec()?)
    }

    fn process_test_command(args: &[&str]) -> Result<(), Box<dyn error::Error>> {
        let default_num_threads = num_cpus::get().to_string();
        let solana_version = solana_version::version!();
        let app_matches = app(&default_num_threads, solana_version).get_matches_from(args);
        do_main(&app_matches)
    }

    fn create_tmp_keypair_and_config_file(
        keypair_out_dir: &TempDir,
        config_out_dir: &TempDir,
    ) -> (Pubkey, String, String) {
        let keypair = Keypair::new();
        let keypair_path = keypair_out_dir
            .path()
            .join(format!("{}-keypair", keypair.pubkey()));
        let keypair_outfile = keypair_path.into_os_string().into_string().unwrap();
        write_keypair_file(&keypair, &keypair_outfile).unwrap();

        let config = Config {
            keypair_path: keypair_outfile.clone(),
            ..Config::default()
        };
        let config_path = config_out_dir
            .path()
            .join(format!("{}-config", keypair.pubkey()));
        let config_outfile = config_path.into_os_string().into_string().unwrap();
        config.save(&config_outfile).unwrap();

        (keypair.pubkey(), keypair_outfile, config_outfile)
    }

    fn tmp_outfile_path(out_dir: &TempDir, name: &str) -> String {
        let path = out_dir.path().join(name);
        path.into_os_string().into_string().unwrap()
    }

    #[test]
    fn test_arguments() {
        let default_num_threads = num_cpus::get().to_string();
        let solana_version = solana_version::version!();

        // run clap internal assert statements
        app(&default_num_threads, solana_version).debug_assert();
    }

    #[test]
    fn test_generate_mnemonic() {
        for word_count in [12, 15, 18, 21, 24] {
            let mnemonic = generate_mnemonic(Language::English, word_count).unwrap();
            assert_eq!(mnemonic.word_count(), word_count);
        }
        assert_ne!(
            generate_mnemonic(Language::English, 24).unwrap(),
            generate_mnemonic(Language::English, 24).unwrap(),
        );
    }

    #[test]
    fn test_verify() {
        let keypair_out_dir = tempdir().unwrap();
        let config_out_dir = tempdir().unwrap();
        let (correct_pubkey, keypair_path, config_path) =
            create_tmp_keypair_and_config_file(&keypair_out_dir, &config_out_dir);

        // success case using a keypair file
        process_test_command(&[
            "solana-keygen",
            "verify",
            &correct_pubkey.to_string(),
            &keypair_path,
        ])
        .unwrap();

        // success case using a config file
        process_test_command(&[
            "solana-keygen",
            "verify",
            &correct_pubkey.to_string(),
            "--config",
            &config_path,
        ])
        .unwrap();

        // fail case using a keypair file
        let incorrect_pubkey = Pubkey::new_unique();
        let result = process_test_command(&[
            "solana-keygen",
            "verify",
            &incorrect_pubkey.to_string(),
            &keypair_path,
        ])
        .unwrap_err()
        .to_string();

        let expected = format!("Verification for public key: {incorrect_pubkey}: Failed");
        assert_eq!(result, expected);

        // fail case with a public key that is not valid base58
        let result = process_test_command(&["solana-keygen", "verify", "0OIl", &keypair_path])
            .unwrap_err()
            .to_string();
        assert!(result.starts_with("Invalid public key 0OIl"), "{result}");

        // fail case using a config file
        let result = process_test_command(&[
            "solana-keygen",
            "verify",
            &incorrect_pubkey.to_string(),
            "--config",
            &config_path,
        ])
        .unwrap_err()
        .to_string();

        let expected = format!("Verification for public key: {incorrect_pubkey}: Failed");
        assert_eq!(result, expected);

        // keypair file takes precedence over config file
        let alt_keypair_out_dir = tempdir().unwrap();
        let alt_config_out_dir = tempdir().unwrap();
        let (_, alt_keypair_path, alt_config_path) =
            create_tmp_keypair_and_config_file(&alt_keypair_out_dir, &alt_config_out_dir);

        process_test_command(&[
            "solana-keygen",
            "verify",
            &correct_pubkey.to_string(),
            &keypair_path,
            "--config",
            &alt_config_path,
        ])
        .unwrap();

        let result = process_test_command(&[
            "solana-keygen",
            "verify",
            &correct_pubkey.to_string(),
            &alt_keypair_path,
            "--config",
            &config_path,
        ])
        .unwrap_err()
        .to_string();

        let expected = format!("Verification for public key: {correct_pubkey}: Failed");
        assert_eq!(result, expected);
    }

    #[test]
    fn test_pubkey() {
        let keypair_out_dir = tempdir().unwrap();
        let config_out_dir = tempdir().unwrap();
        let (expected_pubkey, keypair_path, config_path) =
            create_tmp_keypair_and_config_file(&keypair_out_dir, &config_out_dir);

        // success case using a keypair file
        {
            let outfile_dir = tempdir().unwrap();
            let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

            process_test_command(&[
                "solana-keygen",
                "pubkey",
                &keypair_path,
                "--outfile",
                &outfile_path,
            ])
            .unwrap();

            let result_pubkey = read_pubkey_file(&outfile_path).unwrap();
            assert_eq!(result_pubkey, expected_pubkey);
        }

        // success case using a config file
        {
            let outfile_dir = tempdir().unwrap();
            let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

            process_test_command(&[
                "solana-keygen",
                "pubkey",
                "--config",
                &config_path,
                "--outfile",
                &outfile_path,
            ])
            .unwrap();

            let result_pubkey = read_pubkey_file(&outfile_path).unwrap();
            assert_eq!(result_pubkey, expected_pubkey);
        }

        // keypair file takes precedence over config file
        {
            let alt_keypair_out_dir = tempdir().unwrap();
            let alt_config_out_dir = tempdir().unwrap();
            let (_, _, alt_config_path) =
                create_tmp_keypair_and_config_file(&alt_keypair_out_dir, &alt_config_out_dir);
            let outfile_dir = tempdir().unwrap();
            let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

            process_test_command(&[
                "solana-keygen",
                "pubkey",
                &keypair_path,
                "--config",
                &alt_config_path,
                "--outfile",
                &outfile_path,
            ])
            .unwrap();

            let result_pubkey = read_pubkey_file(&outfile_path).unwrap();
            assert_eq!(result_pubkey, expected_pubkey);
        }

        // refuse to overwrite file
        {
            let outfile_dir = tempdir().unwrap();
            let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

            process_test_command(&[
                "solana-keygen",
                "pubkey",
                &keypair_path,
                "--outfile",
                &outfile_path,
            ])
            .unwrap();

            let result = process_test_command(&[
                "solana-keygen",
                "pubkey",
                "--config",
                &config_path,
                "--outfile",
                &outfile_path,
            ])
            .unwrap_err()
            .to_string();

            let expected = format!("Refusing to overwrite {outfile_path} without --force flag");
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn test_ml_dsa_44_output() {
        use ml_dsa::{Keypair as _, MlDsa44, Signer as _, SigningKey, Verifier as _};

        let dir = tempdir().unwrap();
        let outfile = tmp_outfile_path(&dir, "ml-dsa.json");
        process_test_command(&[
            "solana-keygen",
            "new",
            "--scheme",
            "ml-dsa-44",
            "--silent",
            "--no-bip39-passphrase",
            "--outfile",
            &outfile,
        ])
        .unwrap();
        let json: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(outfile).unwrap()).unwrap();
        assert_eq!(json["scheme"], "ml-dsa-44");
        let seed: [u8; 32] = serde_json::from_value(json["seeds"].clone()).unwrap();
        let key = SigningKey::<MlDsa44>::from_seed(&seed.into());
        let signature = key.sign(b"test");
        key.verifying_key().verify(b"test", &signature).unwrap();
    }

    #[test]
    fn test_ml_dsa_44_requires_outfile() {
        for command in ["new", "recover"] {
            assert!(
                app("1", "test")
                    .try_get_matches_from(["solana-keygen", command, "--scheme", "ml-dsa-44",])
                    .is_err()
            );
        }
    }

    #[test]
    fn test_typed_keypair_output() {
        let dir = tempdir().unwrap();
        let outfile = tmp_outfile_path(&dir, "typed.json");
        process_test_command(&[
            "solana-keygen",
            "new",
            "--typed",
            "--silent",
            "--no-bip39-passphrase",
            "--outfile",
            &outfile,
        ])
        .unwrap();

        let TypedSigner::Ed25519(seed) = TypedSigner::read_from_file(&outfile).unwrap() else {
            panic!("expected Ed25519");
        };
        let json: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(outfile).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"scheme": "ed25519", "seeds": seed})
        );
    }

    #[test]
    fn test_typed_seed_reconstructs_keypair() {
        let dir = tempdir().unwrap();
        let outfile = tmp_outfile_path(&dir, "typed.json");
        let keypair = Keypair::new();
        output_keypair(&keypair, &outfile, "keypair", true).unwrap();
        let TypedSigner::Ed25519(seed) = TypedSigner::read_from_file(outfile).unwrap() else {
            panic!("expected Ed25519");
        };
        assert_eq!(keypair_from_seed(&seed).unwrap().pubkey(), keypair.pubkey());
    }

    #[test]
    fn test_new() {
        let keypair_out_dir = tempdir().unwrap();
        let config_out_dir = tempdir().unwrap();
        let (expected_pubkey, _, _) =
            create_tmp_keypair_and_config_file(&keypair_out_dir, &config_out_dir);

        let outfile_dir = tempdir().unwrap();
        let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

        // general success case
        process_test_command(&[
            "solana-keygen",
            "new",
            "--outfile",
            &outfile_path,
            "--no-bip39-passphrase",
        ])
        .unwrap();

        read_keypair_file(&outfile_path).unwrap();

        // refuse to overwrite file
        let result = process_test_command(&[
            "solana-keygen",
            "new",
            "--outfile",
            &outfile_path,
            "--no-bip39-passphrase",
        ])
        .unwrap_err()
        .to_string();

        let expected = format!("Refusing to overwrite {outfile_path} without --force flag");
        assert_eq!(result, expected);

        // no outfile
        process_test_command(&[
            "solana-keygen",
            "new",
            "--no-bip39-passphrase",
            "--no-outfile",
        ])
        .unwrap();

        // sanity check on languages and word count combinations
        let languages = [
            "english",
            "chinese-simplified",
            "chinese-traditional",
            "japanese",
            "spanish",
            "korean",
            "french",
            "italian",
        ];
        let word_counts = ["12", "15", "18", "21", "24"];

        for language in languages {
            for word_count in word_counts {
                process_test_command(&[
                    "solana-keygen",
                    "new",
                    "--no-outfile",
                    "--no-bip39-passphrase",
                    "--language",
                    language,
                    "--word-count",
                    word_count,
                ])
                .unwrap();
            }
        }

        // sanity check derivation path
        process_test_command(&[
            "solana-keygen",
            "new",
            "--no-bip39-passphrase",
            "--no-outfile",
            "--derivation-path",
            // empty derivation path
        ])
        .unwrap();

        process_test_command(&[
            "solana-keygen",
            "new",
            "--no-bip39-passphrase",
            "--no-outfile",
            "--derivation-path",
            "m/44'/501'/0'/0'", // default derivation path
        ])
        .unwrap();

        let result = process_test_command(&[
            "solana-keygen",
            "new",
            "--no-bip39-passphrase",
            "--no-outfile",
            "--derivation-path",
            "-", // invalid derivation path
        ])
        .unwrap_err()
        .to_string();

        let expected = "invalid derivation path: invalid prefix: -";
        assert_eq!(result, expected);
    }

    #[test]
    fn test_grind() {
        // simple sanity checks
        process_test_command(&[
            "solana-keygen",
            "grind",
            "--no-outfile",
            "--no-bip39-passphrase",
            "--use-mnemonic",
            "--starts-with",
            "a:1",
        ])
        .unwrap();

        process_test_command(&[
            "solana-keygen",
            "grind",
            "--no-outfile",
            "--no-bip39-passphrase",
            "--use-mnemonic",
            "--ends-with",
            "b:1",
        ])
        .unwrap();
    }

    #[test]
    fn test_read_write_pubkey() -> Result<(), std::boxed::Box<dyn std::error::Error>> {
        let filename = "test_pubkey.json";
        let pubkey = solana_pubkey::new_rand();
        write_pubkey_file(filename, pubkey)?;
        let read = read_pubkey_file(filename)?;
        assert_eq!(read, pubkey);
        std::fs::remove_file(filename)?;
        Ok(())
    }

    #[test]
    fn test_read_write_bls_pubkey() -> Result<(), std::boxed::Box<dyn std::error::Error>> {
        let filename = "test_bls_pubkey.json";
        let bls_keypair = BLSKeypair::new();
        let bls_pubkey = bls_keypair.public.to_bytes_compressed();
        write_bls_pubkey_file(filename, &bls_pubkey)?;
        let read = read_bls_pubkey_file(filename)?;
        assert_eq!(read, bls_pubkey);
        std::fs::remove_file(filename)?;
        Ok(())
    }

    #[test]
    fn test_generate_bls_pubkey_from_existing_keypair() {
        let keypair_out_dir = tempdir().unwrap();
        let config_out_dir = tempdir().unwrap();
        let (expected_pubkey, keypair_file, _) =
            create_tmp_keypair_and_config_file(&keypair_out_dir, &config_out_dir);
        let my_keypair = read_keypair_file(&keypair_file).unwrap();

        let outfile_dir = tempdir().unwrap();
        let outfile_path = tmp_outfile_path(&outfile_dir, &expected_pubkey.to_string());

        process_test_command(&[
            "solana-keygen",
            "bls-pubkey",
            "--outfile",
            &outfile_path,
            &keypair_file,
        ])
        .unwrap();

        let bls_keypair =
            BLSKeypair::derive_from_signer(&my_keypair, BLS_KEYPAIR_DERIVE_SEED).unwrap();
        let read_bls_pubkey = read_bls_pubkey_file(&outfile_path).unwrap();
        assert_eq!(read_bls_pubkey, bls_keypair.public.to_bytes_compressed());
    }

    #[test]
    fn test_parse_recover_from_base58_keypair() {
        let keypair = Keypair::new();

        let keypair_base58 = keypair.to_base58_string();

        // Note: The recover command with base58 keypair prompts for confirmation,
        // but we can test the underlying functionality via keypair_from_source
        // Here we test that the command parses correctly
        let default_num_threads = num_cpus::get().to_string();
        let solana_version = solana_version::version!();
        let app_matches = app(&default_num_threads, solana_version).get_matches_from(vec![
            "solana-keygen",
            "recover",
            &keypair_base58,
            "-o",
            &keypair_base58,
        ]);

        // Verify the argument was parsed correctly
        let subcommand = app_matches.subcommand().unwrap();
        assert_eq!(subcommand.0, "recover");
        let matches = subcommand.1;
        assert!(matches.try_contains_id("prompt_signer").unwrap());
    }

    #[test]
    fn test_base58_keypair_pubkey_command() {
        let keypair = Keypair::new();
        let pubkey = keypair.pubkey();
        let keypair_base58 = keypair.to_base58_string();

        let outfile_dir = tempdir().unwrap();
        let outfile_path = tmp_outfile_path(&outfile_dir, &pubkey.to_string());

        process_test_command(&[
            "solana-keygen",
            "pubkey",
            &keypair_base58,
            "--outfile",
            &outfile_path,
        ])
        .unwrap();

        let result_pubkey = read_pubkey_file(&outfile_path).unwrap();
        assert_eq!(result_pubkey, pubkey);
    }
}
