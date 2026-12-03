use {
    super::*,
    crate::{
        test_utils::{parse_test_config, parse_worker_config},
        xdp::{MAX_XDP_WORKERS, XdpWorkerPool},
    },
    std::collections::BTreeSet,
};

#[test]
fn test_embedded_default_resolves_to_one_shared_worker() {
    let (config, warnings) = load(None).expect("embedded default config should validate");
    let interface = &config.interfaces()["primary"];
    assert_eq!(
        interface.device,
        NetworkDeviceSelector::Route(RouteSelector::Default),
        "default primary interface should select the device carrying the default route"
    );
    assert_eq!(
        interface.xdp.workers,
        XdpWorkerPool::Auto { count: 1 },
        "embedded default should request one automatically assigned worker"
    );
    let allowed = BTreeSet::from([1, 3, 5]);
    assert!(
        warnings.is_empty(),
        "embedded default should validate without warnings: {warnings:?}"
    );
    let runtime = config
        .resolve_xdp(&allowed)
        .expect("default worker should resolve using the highest allowed CPU")
        .expect("embedded default should enable XDP");
    assert_eq!(
        runtime.interface_label(),
        "primary",
        "embedded default should transmit on the primary interface"
    );
    assert_eq!(
        runtime.workers(),
        [XdpWorkerBinding { queue: 0, cpu: 5 }],
        "default worker should use queue 0 and the highest allowed CPU"
    );
    assert!(!runtime.zero_copy(), "zero-copy should be off by default");
    for &component in runtime.sender_positions().get_values() {
        assert_eq!(
            component,
            &[0],
            "every component should select the sole default worker"
        );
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
        let interface = &config.interfaces()["primary"];
        assert_eq!(
            interface.device, device,
            "{overrides}: inherit the device unless its selector is replaced"
        );
        assert_eq!(
            interface.xdp.zero_copy, zero_copy,
            "{overrides}: inherit zero_copy unless explicitly overridden"
        );
        assert_eq!(
            interface.xdp.workers, workers,
            "{overrides}: inherit workers unless the worker pool is replaced"
        );
    }
}

#[test]
fn test_invalid_selectors_are_rejected() {
    for label in ["primary", "fast"] {
        for (field, value, expected) in [
            (
                "device",
                r#"{ route = "default", name = "eth0" }"#,
                "more than 1 element",
            ),
            ("device", r#"{ route = "other" }"#, "expected `default`"),
            ("device", "{}", "found 0 elements"),
            (
                "xdp.workers",
                "{ auto = { count = 1 }, cpus = [8] }",
                "more than 1 element",
            ),
        ] {
            let contents = format!(
                r#"
schema_version = 1
[interfaces.{label}]
{field} = {value}
"#
            );
            let error = parse(&contents)
                .expect_err("invalid or ambiguous selectors must be rejected")
                .to_string();
            assert!(error.contains(expected), "{contents}: {error}");
            assert!(
                error.contains(&format!("interfaces.{label}.{field}")),
                "{contents}: {error}"
            );
        }
    }
}

#[test]
fn test_invalid_device_names_are_rejected() {
    for enabled in [false, true] {
        for (name, reason) in [
            (r#""""#, "must not be empty"),
            (r#""eth\u0000x""#, "must not contain a NUL character"),
        ] {
            let contents = format!(
                r#"
schema_version = 1
xdp.enabled = {enabled}
[interfaces.primary]
device.name = {name}
"#
            );
            let error = parse(&contents)
                .expect_err("invalid device names must be rejected")
                .to_string();
            assert!(
                error.contains(&format!("interfaces.primary.device.name {reason}")),
                "{contents}: {error}"
            );
        }
    }
}

#[test]
fn test_invalid_worker_pools_are_rejected() {
    for (workers, expected) in [
        ("{}", "found 0 elements"),
        ("{ auto = {} }", "missing field `count`"),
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
fn test_explicit_bindings_support_both_device_selectors() {
    for (device, expected_device) in [
        (
            r#"device.route = "default""#,
            NetworkDeviceSelector::Route(RouteSelector::Default),
        ),
        (
            r#"device.name = "eth0""#,
            NetworkDeviceSelector::Name("eth0".into()),
        ),
    ] {
        let contents = format!(
            r#"
schema_version = 1
[interfaces.primary]
{device}
xdp.zero_copy = true
xdp.workers.bindings = [{{ queue = 0, cpu = 8 }}, {{ queue = 3, cpu = 9 }}]

[tpu.xdp]
tx.queues = [3, 0]
"#
        );
        let (config, _) =
            parse(&contents).expect("explicit bindings should accept either selector");
        let runtime = config
            .resolve_xdp(&BTreeSet::from([8, 9, 10]))
            .expect("sparse queue bindings should resolve")
            .expect("XDP should be enabled");
        assert_eq!(runtime.device(), &expected_device);
        assert!(runtime.zero_copy(), "the zero-copy request should persist");
        assert_eq!(
            runtime.workers(),
            [
                XdpWorkerBinding { queue: 0, cpu: 8 },
                XdpWorkerBinding { queue: 3, cpu: 9 },
            ]
        );
        assert_eq!(runtime.sender_positions().tpu, &[1, 0]);
    }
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
        assert_eq!(error.kind(), DiagnosticKind::SchemaVersion, "{error}");
        assert_eq!(error.source_name(), Some("<input>"), "{error}");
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
        assert!(config.resolve_xdp(&BTreeSet::new()).unwrap().is_none());
        assert!(warnings.is_empty(), "{disabled}: {warnings:?}");

        let enabled = format!("schema_version = 1\nxdp.enabled = true\n{references}\n");
        let error = parse(&enabled).expect_err("enabled XDP should reject undeclared references");
        assert_eq!(error.kind(), DiagnosticKind::InvalidReference);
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
    assert!(config.xdp_queue_ids().is_none());
    assert!(config.resolve_xdp(&BTreeSet::new()).unwrap().is_none());
    assert!(warnings.is_empty(), "{warnings:?}");
    let error = parse(&format!("schema_version = 1\n{TWO_INTERFACES}"))
        .expect_err("enabled XDP must reject more than one interface");
    assert!(
        error.message().contains("exactly one effective interface"),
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
[interfaces.fast]
device.name = "eth0"
[interfaces.fast.xdp]
zero_copy = false
workers.cpus = [8]
"#;
    let error = parse(RENAMED)
        .expect_err("renaming an interface must invalidate references to its old label");
    assert!(
        error.message().contains("not a declared interface"),
        "{error}"
    );

    let updated_references = parse_test_config(&format!(
        r#"
{RENAMED}
[tpu.xdp]
tx.interface = "fast"
[turbine.xdp]
tx.interface = "fast"
[repair.xdp]
tx.interface = "fast"
[gossip.xdp]
tx.interface = "fast"
[votor.xdp]
tx.interface = "fast"
"#
    ));
    let runtime = updated_references
        .resolve_xdp(&BTreeSet::from([8, 9]))
        .expect("updated component references should resolve on the renamed interface")
        .unwrap();
    assert_eq!(
        runtime.interface_label(),
        "fast",
        "runtime should retain the renamed interface label"
    );
    for &component in runtime.sender_positions().get_values() {
        assert_eq!(
            component,
            &[0],
            "every component should select the sole worker on the renamed interface"
        );
    }
}

#[test]
fn test_undeclared_interface_error_identifies_component_and_labels() {
    let error = parse(
        r#"
schema_version = 1
[tpu.xdp]
tx.interface = "other"
"#,
    )
    .expect_err("component references to undeclared interfaces must be rejected")
    .to_string();
    assert!(
        [
            "tpu.xdp.tx.interface",
            "other",
            "not a declared interface",
            "primary"
        ]
        .iter()
        .all(|fragment| error.contains(fragment)),
        "the error should identify the component, unknown label, and declared labels: {error}"
    );
}

#[test]
fn test_component_level_switches_are_rejected() {
    for component in ["tpu", "turbine", "repair", "gossip", "votor"] {
        let error = parse(&format!(
            r#"
schema_version = 1
[{component}.xdp]
enabled = true
"#
        ))
        .expect_err("component-level XDP switches must be rejected");
        assert!(
            error.message().contains("unknown field `enabled`"),
            "{component}: {error}"
        );
    }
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
        for component in ["tpu", "turbine", "repair", "gossip", "votor"] {
            for enabled in [true, false] {
                let error = parse(&format!(
                    r#"
schema_version = 1
xdp.enabled = {enabled}
[{component}.xdp]
tx.queues = {queues}
"#
                ))
                .expect_err("malformed, empty, or duplicate queue selections must fail")
                .to_string();
                assert!(
                    error.contains(expected),
                    "{component}, XDP enabled={enabled}, queues={queues}: {error}"
                );
                assert!(
                    error.contains(&format!("{component}.xdp.tx.queues")),
                    "{error}"
                );
            }
        }
    }
}
