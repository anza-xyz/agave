#![cfg(feature = "agave-unstable-api")]
use {
    agave_snapshots::unpack_genesis_archive,
    log::*,
    solana_download_utils::download_genesis_if_missing,
    solana_genesis_config::{DEFAULT_GENESIS_ARCHIVE, DEFAULT_GENESIS_FILE, GenesisConfig},
    solana_hash::Hash,
    solana_rpc_client::rpc_client::RpcClient,
    std::{fs, net::SocketAddr, path::Path},
};

mod open;

fn check_genesis_hash(
    genesis_config: &GenesisConfig,
    expected_genesis_hash: Option<Hash>,
) -> Result<(), String> {
    let genesis_hash = genesis_config.hash();

    if let Some(expected_genesis_hash) = expected_genesis_hash
        && expected_genesis_hash != genesis_hash
    {
        return Err(format!(
            "Genesis hash mismatch: expected {expected_genesis_hash} but downloaded genesis hash \
             is {genesis_hash}",
        ));
    }

    Ok(())
}

fn load_local_genesis(
    ledger_path: &std::path::Path,
    expected_genesis_hash: Option<Hash>,
) -> Result<GenesisConfig, String> {
    let existing_genesis = GenesisConfig::load(ledger_path)
        .map_err(|err| format!("Failed to load genesis config: {err}"))?;
    check_genesis_hash(&existing_genesis, expected_genesis_hash)?;

    Ok(existing_genesis)
}

fn get_genesis_config(
    rpc_addr: &SocketAddr,
    ledger_path: &std::path::Path,
    expected_genesis_hash: Option<Hash>,
    max_genesis_archive_unpacked_size: u64,
    no_genesis_fetch: bool,
    use_progress_bar: bool,
) -> Result<GenesisConfig, String> {
    if no_genesis_fetch {
        return load_local_genesis(ledger_path, expected_genesis_hash);
    }

    let genesis_package = ledger_path.join(DEFAULT_GENESIS_ARCHIVE);
    if let Ok(tmp_genesis_package) =
        download_genesis_if_missing(rpc_addr, &genesis_package, use_progress_bar)
    {
        install_downloaded_genesis(
            &tmp_genesis_package,
            ledger_path,
            expected_genesis_hash,
            max_genesis_archive_unpacked_size,
        )
    } else {
        load_local_genesis(ledger_path, expected_genesis_hash)
    }
}

/// Unpacks the downloaded archive next to it and only moves the genesis into
/// `ledger_path` once its hash has been checked, so a mismatching download
/// never replaces the local genesis.
fn install_downloaded_genesis(
    tmp_genesis_package: &Path,
    ledger_path: &Path,
    expected_genesis_hash: Option<Hash>,
    max_genesis_archive_unpacked_size: u64,
) -> Result<GenesisConfig, String> {
    let tmp_genesis_path = tmp_genesis_package
        .parent()
        .ok_or_else(|| format!("Invalid genesis package path: {tmp_genesis_package:?}"))?;
    unpack_genesis_archive(
        tmp_genesis_package,
        tmp_genesis_path,
        max_genesis_archive_unpacked_size,
    )
    .map_err(|err| format!("Failed to unpack downloaded genesis config: {err}"))?;

    let downloaded_genesis = GenesisConfig::load(tmp_genesis_path)
        .map_err(|err| format!("Failed to load downloaded genesis config: {err}"))?;

    check_genesis_hash(&downloaded_genesis, expected_genesis_hash)?;
    fs::rename(
        tmp_genesis_path.join(DEFAULT_GENESIS_FILE),
        ledger_path.join(DEFAULT_GENESIS_FILE),
    )
    .map_err(|err| format!("Unable to rename: {err:?}"))?;
    fs::rename(
        tmp_genesis_package,
        ledger_path.join(DEFAULT_GENESIS_ARCHIVE),
    )
    .map_err(|err| format!("Unable to rename: {err:?}"))?;

    Ok(downloaded_genesis)
}

fn set_and_verify_expected_genesis_hash(
    genesis_config: GenesisConfig,
    expected_genesis_hash: &mut Option<Hash>,
    rpc_client: &RpcClient,
) -> Result<(), String> {
    let genesis_hash = genesis_config.hash();
    if expected_genesis_hash.is_none() {
        info!("Expected genesis hash set to {genesis_hash}");
        *expected_genesis_hash = Some(genesis_hash);
    }
    let expected_genesis_hash = expected_genesis_hash.unwrap();

    // Sanity check that the RPC node is using the expected genesis hash before
    // downloading a snapshot from it
    let rpc_genesis_hash = rpc_client
        .get_genesis_hash()
        .map_err(|err| format!("Failed to get genesis hash: {err}"))?;

    if expected_genesis_hash != rpc_genesis_hash {
        return Err(format!(
            "Genesis hash mismatch: expected {expected_genesis_hash} but RPC node genesis hash is \
             {rpc_genesis_hash}"
        ));
    }

    Ok(())
}

pub fn download_then_check_genesis_hash(
    rpc_addr: &SocketAddr,
    ledger_path: &std::path::Path,
    expected_genesis_hash: &mut Option<Hash>,
    max_genesis_archive_unpacked_size: u64,
    no_genesis_fetch: bool,
    use_progress_bar: bool,
    rpc_client: &RpcClient,
) -> Result<(), String> {
    let genesis_config = get_genesis_config(
        rpc_addr,
        ledger_path,
        *expected_genesis_hash,
        max_genesis_archive_unpacked_size,
        no_genesis_fetch,
        use_progress_bar,
    )?;

    set_and_verify_expected_genesis_hash(genesis_config, expected_genesis_hash, rpc_client)
}

pub use open::{MAX_GENESIS_ARCHIVE_UNPACKED_SIZE, OpenGenesisConfigError, open_genesis_config};

#[cfg(test)]
mod tests {
    use {super::*, std::fs::File};

    fn write_genesis_archive(genesis_config: &GenesisConfig, archive_path: &Path) {
        let genesis_dir = tempfile::tempdir().unwrap();
        genesis_config.write(genesis_dir.path()).unwrap();
        fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
        let encoder = bzip2::write::BzEncoder::new(
            File::create(archive_path).unwrap(),
            bzip2::Compression::default(),
        );
        let mut archive = tar::Builder::new(encoder);
        archive
            .append_path_with_name(
                genesis_dir.path().join(DEFAULT_GENESIS_FILE),
                DEFAULT_GENESIS_FILE,
            )
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn test_install_downloaded_genesis() {
        let ledger_dir = tempfile::tempdir().unwrap();
        let ledger_path = ledger_dir.path();
        let tmp_genesis_package = ledger_path
            .join("tmp-genesis")
            .join(DEFAULT_GENESIS_ARCHIVE);

        let local_genesis = GenesisConfig {
            creation_time: 1,
            ..GenesisConfig::default()
        };
        local_genesis.write(ledger_path).unwrap();
        let downloaded_genesis = GenesisConfig {
            creation_time: 2,
            ..GenesisConfig::default()
        };
        write_genesis_archive(&downloaded_genesis, &tmp_genesis_package);

        // A mismatching download must leave the local genesis untouched
        let err = install_downloaded_genesis(
            &tmp_genesis_package,
            ledger_path,
            Some(local_genesis.hash()),
            MAX_GENESIS_ARCHIVE_UNPACKED_SIZE,
        )
        .unwrap_err();
        assert!(err.starts_with("Genesis hash mismatch"), "{err}");
        assert_eq!(
            GenesisConfig::load(ledger_path).unwrap().hash(),
            local_genesis.hash()
        );
        assert!(!ledger_path.join(DEFAULT_GENESIS_ARCHIVE).exists());

        // Like download_genesis_if_missing(), start the next attempt from a clean directory
        fs::remove_dir_all(tmp_genesis_package.parent().unwrap()).unwrap();
        write_genesis_archive(&downloaded_genesis, &tmp_genesis_package);
        let installed_genesis = install_downloaded_genesis(
            &tmp_genesis_package,
            ledger_path,
            Some(downloaded_genesis.hash()),
            MAX_GENESIS_ARCHIVE_UNPACKED_SIZE,
        )
        .unwrap();
        assert_eq!(installed_genesis.hash(), downloaded_genesis.hash());
        assert_eq!(
            GenesisConfig::load(ledger_path).unwrap().hash(),
            downloaded_genesis.hash()
        );
        assert!(ledger_path.join(DEFAULT_GENESIS_ARCHIVE).exists());
        assert!(!tmp_genesis_package.exists());
    }
}
