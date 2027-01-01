use {
    solana_ledger::{
        blockstore, blockstore::Blockstore, create_new_tmp_ledger_auto_delete,
        genesis_utils::create_genesis_config, get_tmp_ledger_path_auto_delete,
    },
    std::{
        path::Path,
        process::{Command, Output},
    },
};

fn run_ledger_tool(args: &[&str]) -> Output {
    Command::new(assert_cmd::cargo::cargo_bin!(env!("CARGO_PKG_NAME")))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn bad_arguments() {
    // At least a ledger path is required
    assert!(!run_ledger_tool(&[]).status.success());

    // Invalid ledger path should fail
    assert!(
        !run_ledger_tool(&["-l", "invalid_ledger", "verify"])
            .status
            .success()
    );
}

fn nominal_test_helper(ledger_path: &str) {
    let output = run_ledger_tool(&["-l", ledger_path, "verify"]);
    assert!(output.status.success());

    let output = run_ledger_tool(&["-l", ledger_path, "print", "-vv"]);
    assert!(output.status.success());
}

#[test]
fn nominal_default() {
    let genesis_config = create_genesis_config(100).genesis_config;
    let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
    nominal_test_helper(ledger_path.path().to_str().unwrap());
}

fn insert_test_shreds(ledger_path: &Path, ending_slot: u64) {
    let blockstore = Blockstore::open(ledger_path).unwrap();
    let (shreds, _) = blockstore::make_many_slot_entries(
        /*start_slot:*/ 0,
        ending_slot,
        /*entries_per_slot:*/ 10,
    );
    blockstore.insert_shreds(shreds, false).unwrap();
}

#[test]
fn ledger_tool_copy_test() {
    let genesis_config = create_genesis_config(100).genesis_config;

    let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);

    const LEDGER_TOOL_COPY_TEST_SHRED_COUNT: u64 = 25;
    const LEDGER_TOOL_COPY_TEST_ENDING_SLOT: u64 = LEDGER_TOOL_COPY_TEST_SHRED_COUNT + 1;
    insert_test_shreds(ledger_path.path(), LEDGER_TOOL_COPY_TEST_ENDING_SLOT);
    let ledger_path = ledger_path.path().to_str().unwrap();

    let target_ledger_path = get_tmp_ledger_path_auto_delete!();
    let target_ledger_path = target_ledger_path.path().to_str().unwrap();
    let output = run_ledger_tool(&[
        "-l",
        ledger_path,
        "copy",
        "--target-ledger",
        target_ledger_path,
        "--ending-slot",
        &(LEDGER_TOOL_COPY_TEST_ENDING_SLOT).to_string(),
    ]);
    assert!(output.status.success());
    for slot_id in 0..LEDGER_TOOL_COPY_TEST_ENDING_SLOT {
        let src_slot_output = run_ledger_tool(&["-l", ledger_path, "slot", &slot_id.to_string()]);

        let dst_slot_output =
            run_ledger_tool(&["-l", target_ledger_path, "slot", &slot_id.to_string()]);
        assert!(src_slot_output.status.success());
        assert!(dst_slot_output.status.success());
        assert!(!src_slot_output.stdout.is_empty());
    }
}

const LEDGER_TOOL_PURGE_TEST_SLOT_COUNT: u64 = 10;

fn purge_test_helper(purge_args: &[&str]) -> (Output, Vec<u64>) {
    let genesis_config = create_genesis_config(100).genesis_config;
    let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
    insert_test_shreds(ledger_path.path(), LEDGER_TOOL_PURGE_TEST_SLOT_COUNT);

    let mut args = vec!["-l", ledger_path.path().to_str().unwrap(), "purge"];
    args.extend(purge_args);
    let output = run_ledger_tool(&args);

    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slots_with_shreds = blockstore
        .slot_meta_iterator(0)
        .unwrap()
        .filter(|(_slot, slot_meta)| slot_meta.received > 0)
        .map(|(slot, _slot_meta)| slot)
        .collect();
    (output, slots_with_shreds)
}

#[test]
fn ledger_tool_purge_test() {
    let (output, slots_with_shreds) = purge_test_helper(&["3", "5"]);
    assert!(output.status.success());
    assert_eq!(slots_with_shreds, [0, 1, 2, 6, 7, 8, 9]);

    let (output, slots_with_shreds) = purge_test_helper(&["3"]);
    assert!(output.status.success());
    assert_eq!(slots_with_shreds, [0, 1, 2]);
}

#[test]
fn ledger_tool_purge_invalid_slot_test() {
    let all_slots: Vec<_> = (0..LEDGER_TOOL_PURGE_TEST_SLOT_COUNT).collect();
    let slot_past_u64_max = (u128::from(u64::MAX) + 1).to_string();

    for (purge_args, invalid_slot) in [
        (["3", "5,000"], "5,000"),
        (["3", &slot_past_u64_max], slot_past_u64_max.as_str()),
        (["3x", "5"], "3x"),
    ] {
        let (output, slots_with_shreds) = purge_test_helper(&purge_args);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(invalid_slot), "{stderr}");
        assert_eq!(slots_with_shreds, all_slots);
    }
}
