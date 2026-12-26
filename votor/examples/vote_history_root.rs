//! Prints the latest root slot stored in a vote history file.
//!
//! Usage:
//!     cargo run -p agave-votor --features agave-unstable-api --example vote_history_root -- \
//!         <LEDGER>/vote_history-<NODE_PUBKEY>.bin
//!
//! The node pubkey is parsed from the file name, and the file's signature is
//! verified against it before the root is reported.

use {
    agave_votor::vote_history_storage::{FileVoteHistoryStorage, VoteHistoryStorage},
    solana_pubkey::Pubkey,
    std::{env, path::PathBuf, process::exit, str::FromStr},
};

const USAGE: &str = "usage: vote_history_root <LEDGER>/vote_history-<NODE_PUBKEY>.bin";

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        return Err(USAGE.to_string());
    };
    let path = PathBuf::from(&path)
        .canonicalize()
        .map_err(|e| format!("cannot open {path}: {e}"))?;

    let pubkey = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("vote_history-"))
        .and_then(|name| name.strip_suffix(".bin"))
        .ok_or_else(|| {
            format!(
                "{} is not named vote_history-<NODE_PUBKEY>.bin\n{USAGE}",
                path.display()
            )
        })?;
    let node_pubkey = Pubkey::from_str(pubkey)
        .map_err(|e| format!("invalid pubkey {pubkey:?} in file name: {e}"))?;

    // `path` is canonical, so it has a parent directory.
    let storage = FileVoteHistoryStorage::new(path.parent().unwrap().to_path_buf());
    let vote_history = storage
        .load(&node_pubkey)
        .map_err(|e| format!("failed to load {}: {e}", path.display()))?;
    let root = vote_history.root();
    println!("Latest root: {root}");
    let votes_cast_since = vote_history.votes_cast_since(root);
    match votes_cast_since.into_iter().max_by_key(|v| v.slot()) {
        None => println!("Validator cast no votes since root"),
        Some(vote) => println!("Latest vote slot: {}", vote.slot()),
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        exit(1);
    }
}
