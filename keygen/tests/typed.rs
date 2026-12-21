use std::{fs, process::Command};

#[test]
fn grind_names_the_file_after_the_typed_address() {
    let dir = tempfile::tempdir().unwrap();
    let cli = env!("CARGO_BIN_EXE_solana-keygen");
    let grind = Command::new(cli)
        .current_dir(dir.path())
        .args([
            "grind",
            "--scheme",
            "ml-dsa-44",
            "--starts-with",
            "A:1",
            "--num-threads",
            "2",
        ])
        .output()
        .unwrap();
    assert!(grind.status.success());
    let mut files = fs::read_dir(dir.path()).unwrap();
    let file = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    let output = Command::new(cli)
        .args(["pubkey", "--typed"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(output.status.success());
    let address = String::from_utf8(output.stdout).unwrap();
    assert!(address.starts_with('A'));
    assert_eq!(file, dir.path().join(format!("{}.json", address.trim())));
}
