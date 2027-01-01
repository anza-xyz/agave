use {
    super::*,
    crate::{
        interface::{NetworkDeviceSelector, RouteSelector},
        test_utils::{parse_test_config, parse_worker_config},
        xdp::{InterfaceXdp, MAX_XDP_WORKERS, XdpWorkerBinding, XdpWorkerPool},
    },
    std::collections::BTreeSet,
};

#[test]
fn test_embedded_default_selects_one_shared_queue() {
    let (config, warnings) = load(None).unwrap();
    let interface = &config.effective.interfaces["primary"];
    assert_eq!(
        interface.device,
        NetworkDeviceSelector::Route(RouteSelector::Default)
    );
    assert_eq!(interface.xdp.workers, XdpWorkerPool::Auto { count: 1 });
    assert!(!interface.xdp.zero_copy);
    assert!(config.xdp_enabled());
    assert!(warnings.is_empty(), "{warnings:?}");
    let runtime = config
        .resolve_xdp(&BTreeSet::from([1, 3, 5]))
        .unwrap()
        .unwrap();
    assert_eq!(runtime.interface_label(), "primary");
    assert_eq!(runtime.workers(), [XdpWorkerBinding { queue: 0, cpu: 5 }]);
    assert!(!runtime.zero_copy());
    for &queues in runtime.sender_positions().get_values() {
        assert_eq!(queues, &[0]);
    }
}

#[test]
fn test_new_interface_reports_missing_workers_with_field_path() {
    let error = parse(
        r#"
schema_version = 1
[interfaces.fast]
device.name = "eth0"
[interfaces.fast.xdp]
zero_copy = false
"#,
    )
    .expect_err("new interfaces must declare their own workers")
    .to_string();
    assert!(error.contains("missing field `workers`"), "{error}");
    assert!(error.contains("interfaces.fast.xdp"), "{error}");
}

#[test]
fn test_partial_interface_overrides_inherit_unspecified_fields() {
    for (overrides, device, zero_copy, workers) in [
        (
            "xdp.workers.cpus = [8, 9]",
            NetworkDeviceSelector::Route(RouteSelector::Default),
            false,
            XdpWorkerPool::Cpus(vec![8, 9]),
        ),
        (
            "device.name = \"eth0\"",
            NetworkDeviceSelector::Name("eth0".to_string()),
            false,
            XdpWorkerPool::Auto { count: 1 },
        ),
        (
            "xdp.zero_copy = true",
            NetworkDeviceSelector::Route(RouteSelector::Default),
            true,
            XdpWorkerPool::Auto { count: 1 },
        ),
    ] {
        let config = parse_test_config(&format!(
            "schema_version = 1\n[interfaces.primary]\n{overrides}"
        ));
        let runtime = config
            .resolve_xdp(&BTreeSet::from([1, 2, 3]))
            .unwrap()
            .unwrap();
        assert_eq!(runtime.device(), &device);
        assert_eq!(runtime.zero_copy(), zero_copy);
        let interface = &config.effective.interfaces["primary"];
        assert_eq!(
            interface.device, device,
            "{overrides}: inherit the device unless its selector is replaced"
        );
        assert_eq!(
            interface.xdp,
            InterfaceXdp { zero_copy, workers },
            "{overrides}"
        );
    }
}

#[test]
fn test_invalid_device_selectors_are_rejected() {
    for (device, expected) in [
        (
            r#"{ route = "default", name = "eth0" }"#,
            "more than 1 element",
        ),
        (r#"{ route = "other" }"#, "expected `default`"),
        ("{}", "found 0 elements"),
        (r#"{ name = "" }"#, "device.name must not be empty"),
        (
            r#"{ name = "eth\u0000x" }"#,
            "device.name must not contain a NUL character",
        ),
    ] {
        let error = parse(&format!(
            "schema_version = 1\ninterfaces.primary.device = {device}"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "{device}: {error}");
        assert!(error.contains("interfaces.primary.device"), "{error}");
    }
}

#[test]
fn test_disabled_xdp_still_validates_device_names() {
    let error =
        parse("schema_version = 1\nxdp.enabled = false\ninterfaces.primary.device.name = ''")
            .unwrap_err()
            .to_string();
    assert!(
        error.contains("interfaces.primary.device.name must not be empty"),
        "{error}"
    );
}

#[test]
fn test_invalid_worker_pools_are_rejected() {
    for (workers, expected) in [
        ("{}", "found 0 elements"),
        ("{ auto = {} }", "missing field `count`"),
        (
            "{ auto = { count = 1 }, cpus = [8] }",
            "more than 1 element",
        ),
        ("{ unused = \"warn\" }", "unknown variant `unused`"),
        (
            "{ auto = { count = 1, unused = true } }",
            "unknown field `unused`",
        ),
        (
            "{ cpus = [8, 9, 8] }",
            "interfaces.primary.xdp.workers.cpus contains duplicate CPU 8",
        ),
        (
            "{ bindings = [{ queue = 3, cpu = 8 }, { queue = 3, cpu = 9 }] }",
            "interfaces.primary.xdp.workers.bindings contains duplicate queue 3",
        ),
        (
            "{ bindings = [{ queue = 3, cpu = 8 }, { queue = 7, cpu = 8 }] }",
            "interfaces.primary.xdp.workers.bindings contains duplicate CPU 8",
        ),
        (
            "{ auto = { count = 1 }, bindings = [{ queue = 0, cpu = 8 }] }",
            "more than 1 element",
        ),
        (
            "{ cpus = [8], bindings = [{ queue = 0, cpu = 8 }] }",
            "more than 1 element",
        ),
    ] {
        let error = parse_worker_config(workers)
            .expect_err("invalid worker pools must fail structural validation")
            .to_string();
        assert!(error.contains(expected), "{workers}: {error}");
        assert!(error.contains("interfaces.primary.xdp.workers"), "{error}");
    }
}

#[test]
fn test_sparse_queues_preserve_declared_and_explicit_sender_order() {
    let (config, warnings) = parse(
        r#"
schema_version = 1
interfaces.primary.xdp.workers.bindings = [{ queue = 7, cpu = 8 }, { queue = 3, cpu = 9 }]
tpu.xdp.tx.queues = [3, 7]
repair.xdp.tx.queues = [3]
"#,
    )
    .unwrap();
    let runtime = config
        .resolve_xdp(&BTreeSet::from([8, 9, 10]))
        .unwrap()
        .unwrap();
    assert_eq!(runtime.sender_positions().tpu, &[1, 0]);
    let queues = config.effective.selected_queues(&config.worker_queue_ids);
    assert_eq!(queues.tpu, &[3, 7]);
    assert_eq!(queues.repair, &[3]);
    assert_eq!(queues.gossip, &[7, 3]);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn test_shared_explicit_selections_can_cover_the_pool() {
    let (_, warnings) = parse(
        r#"
schema_version = 1
interfaces.primary.xdp.workers.auto.count = 3
gossip.xdp.tx.queues = [0]
repair.xdp.tx.queues = [1]
tpu.xdp.tx.queues = [0, 1]
turbine.xdp.tx.queues = [1]
votor.xdp.tx.queues = [2]
"#,
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn test_invalid_schema_versions_are_rejected() {
    for (contents, expected) in [
        (
            "[xdp]\nenabled = false",
            "schema_version must be set to an integer",
        ),
        ("schema_version = 2", "supports version 1"),
        (
            "schema_version = \"one\"",
            "schema_version must be set to an integer",
        ),
    ] {
        let error = parse(contents)
            .expect_err("missing, unsupported, or non-integer schema versions must be rejected");
        assert!(error.to_string().contains(expected), "{contents}: {error}");
    }
}

#[test]
fn test_xdp_references_are_only_checked_when_enabled() {
    for (references, expected) in [
        (
            "tpu.xdp.tx.queues = [99]",
            "tpu.xdp.tx.queues references queue(s) 99 ",
        ),
        (
            "interfaces = {}",
            "gossip.xdp.tx.interface names \"primary\"",
        ),
        (
            "gossip.xdp.tx.interface = \"missing\"",
            "gossip.xdp.tx.interface names \"missing\"",
        ),
    ] {
        let disabled = format!("schema_version = 1\nxdp.enabled = false\n{references}\n");
        let (config, warnings) = parse(&disabled)
            .expect("disabled XDP should accept undeclared interface and queue references");
        assert!(!config.xdp_enabled());
        assert!(config.resolve_xdp(&BTreeSet::new()).unwrap().is_none());
        assert!(warnings.is_empty(), "{disabled}: {warnings:?}");

        let enabled = format!("schema_version = 1\nxdp.enabled = true\n{references}\n");
        let error = parse(&enabled).expect_err("enabled XDP should reject undeclared references");
        assert!(error.to_string().contains(expected), "{enabled}: {error}");
    }
}

#[test]
fn test_only_enabled_xdp_requires_exactly_one_interface() {
    const TWO_INTERFACES: &str = r#"
[interfaces.primary]
device.route = "default"
xdp.zero_copy = false
xdp.workers.auto.count = 1

[interfaces.secondary]
device.name = "eth1"
xdp.zero_copy = false
xdp.workers.cpus = [8]
"#;
    let (config, warnings) = parse(&format!(
        "schema_version = 1\nxdp.enabled = false\n{TWO_INTERFACES}"
    ))
    .expect("disabled XDP should accept more than one interface");
    assert!(!config.xdp_enabled());
    assert!(config.resolve_xdp(&BTreeSet::new()).unwrap().is_none());
    assert!(warnings.is_empty(), "{warnings:?}");
    let error = parse(&format!("schema_version = 1\n{TWO_INTERFACES}"))
        .expect_err("enabled XDP must reject more than one interface");
    assert!(
        error
            .to_string()
            .contains("exactly one effective interface"),
        "{error}"
    );
}

#[test]
fn test_every_worker_mode_enforces_the_same_cardinality_limit() {
    for (count, should_succeed) in [
        (0, false),
        (1, true),
        (MAX_XDP_WORKERS, true),
        (MAX_XDP_WORKERS + 1, false),
    ] {
        let cpus: Vec<_> = (0..count).collect();
        let bindings = (0..count)
            .map(|cpu| XdpWorkerBinding {
                queue: cpu as u32,
                cpu,
            })
            .collect();
        for (field, pool) in [
            ("auto.count", XdpWorkerPool::Auto { count }),
            ("cpus", XdpWorkerPool::Cpus(cpus)),
            ("bindings", XdpWorkerPool::Bindings(bindings)),
        ] {
            let result = pool.validate();
            if should_succeed {
                result.unwrap_or_else(|error| panic!("{field}/{count}: {error}"));
            } else {
                let error = result
                    .expect_err("empty or oversized worker pools must be rejected")
                    .to_string();
                let expected = format!(
                    "workers.{field} must request between 1 and {MAX_XDP_WORKERS} workers; found \
                     {count}"
                );
                assert!(error.contains(&expected), "{field}/{count}: {error}");
            }
        }
    }
}

#[test]
fn test_renaming_the_interface_requires_updating_component_references() {
    const RENAMED: &str = r#"
schema_version = 1
interfaces.fast.device.name = "eth0"
interfaces.fast.xdp.zero_copy = false
interfaces.fast.xdp.workers.cpus = [8]
"#;
    let error = parse(RENAMED).unwrap_err().to_string();
    assert!(
        error.contains(r#"gossip.xdp.tx.interface names "primary""#),
        "{error}"
    );
    assert!(
        error.contains(r#"not a declared interface; declared: ["fast"]"#),
        "{error}"
    );

    let config = parse_test_config(&format!(
        r#"{RENAMED}
tpu.xdp.tx.interface = "fast"
turbine.xdp.tx.interface = "fast"
repair.xdp.tx.interface = "fast"
gossip.xdp.tx.interface = "fast"
votor.xdp.tx.interface = "fast"
"#
    ));
    let runtime = config
        .resolve_xdp(&BTreeSet::from([8, 9]))
        .unwrap()
        .unwrap();
    assert_eq!(runtime.interface_label(), "fast");
    for &queues in runtime.sender_positions().get_values() {
        assert_eq!(queues, &[0]);
    }
}

#[test]
fn test_component_level_switches_are_rejected() {
    let error = parse("schema_version = 1\ntpu.xdp.enabled = true")
        .unwrap_err()
        .to_string();
    assert!(error.contains("unknown field `enabled`"), "{error}");
    assert!(error.contains("tpu.xdp.enabled"), "{error}");
}

#[test]
fn test_invalid_queue_selections_are_rejected() {
    let syntax_error = "non-negative 32-bit queue IDs";
    for (queues, expected) in [
        ("true", syntax_error),
        ("\"other\"", syntax_error),
        ("[]", "tx.queues must not be an empty queue list"),
        ("[3, 3]", "tx.queues contains duplicate queue 3"),
        ("[-1]", syntax_error),
        ("[4294967296]", syntax_error),
        ("[\"zero\"]", syntax_error),
    ] {
        let error = parse(&format!("schema_version = 1\ntpu.xdp.tx.queues = {queues}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "queues={queues}: {error}");
        assert!(error.contains("tpu.xdp.tx.queues"), "{error}");
    }
}

#[test]
fn test_all_components_validate_queues_even_when_xdp_is_disabled() {
    for component in ["tpu", "turbine", "repair", "gossip", "votor"] {
        let field = format!("{component}.xdp.tx.queues");
        let error = parse(&format!(
            "schema_version = 1\nxdp.enabled = false\n{field} = [3, 3]"
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&format!("{field} contains duplicate queue 3")),
            "{error}"
        );
    }
}
