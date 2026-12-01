use {
    agave_validator_config::{load, parse},
    std::{collections::BTreeSet, fs},
};

#[test]
fn test_file_errors_include_the_filename_and_reason() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("validator.toml");
    let read_error = format!("failed to read config file `{}`", path.display());
    let load_error = || load(Some(&path)).unwrap_err().to_string();
    assert!(load_error().contains(&read_error));
    fs::write(&path, [0xff]).unwrap();
    assert!(load_error().contains(&read_error));

    for (text, expected) in [
        (
            "# é\nschema_version = 1\nxdp.enabled = ]",
            "line 3, column 15",
        ),
        ("schema_version = 2", "schema_version 2 is unsupported"),
        (
            "schema_version = 1\nxdp.enabeld = false",
            "unknown field `enabeld`",
        ),
        (
            "schema_version = 1\ntpu.xdp.tx.queues = [1, 0, 3]",
            "tpu.xdp.tx.queues references queue(s) 1, 3 not declared by \
             interfaces.primary.xdp.workers",
        ),
    ] {
        fs::write(&path, text).unwrap();
        let error = load_error();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn test_schema_errors_include_array_indexes_and_quoted_labels() {
    let error = parse(
        r#"
schema_version = 1
[interfaces."nic.0"]
device.name = "eth0"
xdp.zero_copy = false
xdp.workers.bindings = [{ queue = 0, cpu = 8 }, { queue = 1, cpu = "nine" }]
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(r#"interfaces."nic.0".xdp.workers.bindings[1].cpu"#),
        "{error}"
    );
    assert!(error.contains("invalid type"), "{error}");
}

#[test]
fn test_validation_errors_quote_interface_labels() {
    let error = parse(
        r#"
schema_version = 1
[interfaces."nic.0"]
device.name = ""
xdp.zero_copy = false
xdp.workers.auto.count = 1
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(r#"interfaces."nic.0".device.name must not be empty"#),
        "{error}"
    );
}

#[test]
fn test_inactive_queue_warnings_follow_worker_order() {
    let (config, warnings) = parse(
        r#"
schema_version = 1
gossip.xdp.tx.queues = [3]
repair.xdp.tx.queues = [3]
tpu.xdp.tx.queues = [3]
turbine.xdp.tx.queues = [3]
votor.xdp.tx.queues = [3]
interfaces.primary.xdp.workers.bindings = [
    { queue = 7, cpu = 8 }, { queue = 3, cpu = 9 }, { queue = 1, cpu = 10 },
]
"#,
    )
    .unwrap();
    assert_eq!(
        warnings.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            r#"worker queue 7 on interface "primary" is inactive (unreferenced)"#,
            r#"worker queue 1 on interface "primary" is inactive (unreferenced)"#,
        ]
    );
    let error = config.resolve_xdp(&BTreeSet::new()).unwrap_err();
    assert!(
        error.to_string().contains("CPU affinity is empty"),
        "{error}"
    );
}
