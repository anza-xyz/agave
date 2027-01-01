use {
    solana_cli_config::Config,
    solana_keypair::{Keypair, write_keypair_file},
    solana_signer::Signer,
    std::{fs, path::Path, process::Command},
    tempfile::tempdir,
};

fn solana(config_file: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_solana"));
    command.arg("--config").arg(config_file);
    command
}

#[test]
fn test_malformed_config_is_reported_and_preserved() {
    let temp_dir = tempdir().unwrap();
    let config_file = temp_dir.path().join("config.yml");
    let keypair_path = temp_dir.path().join("keypair.json");
    write_keypair_file(&Keypair::new(), &keypair_path).unwrap();

    let malformed_config = "json_rpc_url: [\n";
    fs::write(&config_file, malformed_config).unwrap();

    for args in [
        &["config", "get"][..],
        &["config", "set", "--url", "http://127.0.0.1:8899"],
        &["address", "--keypair", keypair_path.to_str().unwrap()],
    ] {
        let output = solana(&config_file).args(args).output().unwrap();
        assert!(!output.status.success(), "solana {args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Failed to load config file"), "{stderr}");
        assert!(stderr.contains(config_file.to_str().unwrap()), "{stderr}");
        assert_eq!(fs::read_to_string(&config_file).unwrap(), malformed_config);
    }
}

#[test]
fn test_missing_config_uses_defaults_and_can_be_created() {
    let temp_dir = tempdir().unwrap();
    let config_file = temp_dir.path().join("config.yml");
    let keypair_path = temp_dir.path().join("keypair.json");
    let keypair = Keypair::new();
    write_keypair_file(&keypair, &keypair_path).unwrap();

    let output = solana(&config_file)
        .args(["config", "get", "json_rpc_url"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&Config::default().json_rpc_url), "{stdout}");
    assert!(!config_file.exists());

    let url = "http://127.0.0.1:8899";
    let output = solana(&config_file)
        .args(["config", "set", "--url", url, "--keypair"])
        .arg(&keypair_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let config = Config::load(config_file.to_str().unwrap()).unwrap();
    assert_eq!(config.json_rpc_url, url);

    let output = solana(&config_file).arg("address").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        keypair.pubkey().to_string()
    );
}
