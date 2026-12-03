#[cfg(target_os = "linux")]
use {
    agave_cpu_utils::cpu_affinity,
    agave_xdp::transmitter::{QueueCpuBinding, XdpConfig},
    log::info,
};
use {
    agave_validator_config::{Diagnostic, ValidatedConfig, XdpOverrides, load_with_xdp_overrides},
    clap::{Arg, ArgMatches},
    solana_clap_utils::{input_parsers::parse_cpu_ranges, input_validators::validate_cpu_ranges},
    std::path::Path,
};

fn cli_cpus(matches: &ArgMatches) -> Result<Option<Vec<usize>>, String> {
    let Some(value) = matches.value_of("xdp_cpu_cores") else {
        return Ok(None);
    };
    let cpus = parse_cpu_ranges(value).map_err(|error| error.to_string())?;
    if cpus.is_empty() {
        return Err(format!("--xdp-cpu-cores `{value}` selects no CPUs"));
    }
    Ok(Some(cpus))
}

pub(crate) fn load_file(
    matches: &ArgMatches,
) -> Result<(Option<ValidatedConfig>, Vec<Diagnostic>), Box<dyn std::error::Error>> {
    let path = matches.value_of_os("validator_config_file");
    let (config, warnings) = if let Some(path) = path {
        let overrides = XdpOverrides {
            disable: matches.is_present("no_xdp"),
            interface: matches.value_of("xdp_interface").map(str::to_owned),
            cpus: cli_cpus(matches)?,
            zero_copy: if matches.is_present("xdp_zero_copy") {
                Some(true)
            } else if matches.is_present("no_xdp_zero_copy") {
                Some(false)
            } else {
                None
            },
        };
        let (config, warnings) = load_with_xdp_overrides(Path::new(path), overrides)?;
        (Some(config), warnings)
    } else {
        (None, Vec::new())
    };
    let xdp_enabled = config.as_ref().map_or_else(
        || !matches.is_present("no_xdp"),
        ValidatedConfig::xdp_enabled,
    );
    if xdp_enabled && matches.is_present("allow_private_addr") {
        return Err(
            "--allow-private-addr requires --no-xdp or xdp.enabled = false in the config file"
                .into(),
        );
    }
    Ok((config, warnings))
}

#[cfg(target_os = "linux")]
pub(crate) fn new_config(matches: &ArgMatches) -> Result<Option<XdpConfig>, String> {
    if matches.is_present("no_xdp") {
        return Ok(None);
    }
    let xdp_interface = matches.value_of("xdp_interface");
    let xdp_zero_copy = matches.is_present("xdp_zero_copy");
    let cpus =
        if let Some(cpus) = cli_cpus(matches)? {
            Some(cpus)
        } else {
            // Auto-select a single core.
            match cpu_affinity(None) {
                Ok(allowed) => match allowed.iter().next_back() {
                    Some(cpu) => Some(vec![**cpu]),
                    None => {
                        return Err("XDP requires a CPU core, but none is available. Pass \
                                    --no-xdp to disable XDP."
                            .to_string());
                    }
                },
                Err(e) => {
                    return Err(format!(
                        "failed to query CPU affinity: {e}. Pass --no-xdp to disable XDP, or \
                         provide --xdp-cpu-cores explicitly."
                    ));
                }
            }
        };
    Ok(cpus.map(|cpus| {
        info!("XDP enabled on CPU cores: {cpus:?}");
        // Map the CPU list onto hardware queues sequentially (queue i -> cpus[i]).
        let queues = cpus
            .into_iter()
            .enumerate()
            .map(|(queue, cpu)| QueueCpuBinding {
                queue: queue as u32,
                cpu,
            })
            .collect();
        XdpConfig::new(xdp_interface, queues, xdp_zero_copy)
    }))
}

pub(crate) fn args<'a, 'b>() -> Vec<Arg<'a, 'b>> {
    vec![
        Arg::with_name("no_xdp")
            .long("no-xdp")
            .takes_value(false)
            .conflicts_with("no_xdp_zero_copy")
            .help("Disable XDP transmit and fall back to UDP sockets"),
        Arg::with_name("xdp_interface")
            .long("xdp-interface")
            .takes_value(true)
            .value_name("INTERFACE")
            .conflicts_with("no_xdp")
            .help(
                "Network interface to use for XDP transmit. Auto-detected from default route if \
                 not specified",
            ),
        Arg::with_name("xdp_cpu_cores")
            .long("xdp-cpu-cores")
            .takes_value(true)
            .value_name("CPU_LIST")
            .conflicts_with("no_xdp")
            .validator(|value| validate_cpu_ranges(value, "--xdp-cpu-cores"))
            .help(
                "CPU cores to reserve for XDP transmit (e.g. \"2-4,7\"). Defaults to 1 \
                 auto-selected core",
            ),
        Arg::with_name("xdp_zero_copy")
            .long("xdp-zero-copy")
            .takes_value(false)
            .conflicts_with("no_xdp")
            .conflicts_with("no_xdp_zero_copy")
            .help("Enable XDP zero copy mode. Requires hardware and driver support"),
        Arg::with_name("no_xdp_zero_copy")
            .long("no-xdp-zero-copy")
            .takes_value(false)
            .conflicts_with("xdp_zero_copy")
            .conflicts_with("no_xdp")
            .help("Use XDP copy mode"),
    ]
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use {
        super::*,
        crate::{cli::DefaultArgs, commands::run::args::add_args},
    };

    #[test]
    fn test_no_xdp_flag_disables_xdp() {
        let default_args = DefaultArgs::default();
        let app = add_args(clap::App::new("agave-validator"), &default_args);
        let matches = app.get_matches_from(vec!["agave-validator", "--no-xdp"]);
        let result = new_config(&matches);
        assert!(
            result
                .expect("--no-xdp should bypass XDP configuration validation")
                .is_none(),
            "--no-xdp must disable XDP"
        );
    }

    #[test]
    fn test_file_queue_references_use_cli_worker_pool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("validator.toml");
        std::fs::write(
            &path,
            "schema_version = 1\ntpu.xdp.tx.queues = [1]\ninterfaces.primary.xdp.zero_copy = true",
        )
        .unwrap();
        let default_args = DefaultArgs::default();
        let app = add_args(clap::App::new("agave-validator"), &default_args);
        let matches = app.get_matches_from([
            "agave-validator",
            "--experimental-config-file",
            path.to_str().unwrap(),
            "--xdp-interface",
            "eth1",
            "--xdp-cpu-cores",
            "8-9",
            "--no-xdp-zero-copy",
        ]);
        let (config, warnings) = load_file(&matches).unwrap();
        assert!(warnings.is_empty());
        let runtime = config
            .unwrap()
            .resolve_xdp(&[0, 8, 9].into())
            .unwrap()
            .unwrap();
        assert_eq!(
            runtime.device(),
            &agave_validator_config::NetworkDeviceSelector::Name("eth1".into())
        );
        assert!(!runtime.zero_copy());
        assert_eq!(
            runtime
                .workers()
                .iter()
                .map(|b| (b.queue, b.cpu))
                .collect::<Vec<_>>(),
            [(0, 8), (1, 9)]
        );
        assert_eq!(runtime.sender_positions().tpu, [1]);
    }

    #[test]
    fn test_xdp_copy_mode_selection() {
        for (flag, zero_copy) in [
            (None, false),
            (Some("--xdp-zero-copy"), true),
            (Some("--no-xdp-zero-copy"), false),
        ] {
            let default_args = DefaultArgs::default();
            let app = add_args(clap::App::new("agave-validator"), &default_args);
            let mut args = vec!["agave-validator", "--xdp-cpu-cores", "1"];
            args.extend(flag);
            let matches = app
                .get_matches_from_safe(args)
                .expect("valid XDP copy mode selection should be accepted");
            let config = new_config(&matches)
                .expect("explicit XDP core should be valid")
                .expect("copy mode selection should keep XDP enabled");
            assert_eq!(
                config.zero_copy, zero_copy,
                "XDP copy mode must match the selection {flag:?}"
            );
        }
    }

    #[test]
    fn test_empty_xdp_cpu_cores_is_error() {
        let default_args = DefaultArgs::default();
        let app = add_args(clap::App::new("agave-validator"), &default_args);
        let matches = app.get_matches_from(vec!["agave-validator", "--xdp-cpu-cores", "5-3"]);
        let result = new_config(&matches);
        assert!(
            result.unwrap_err().contains("selects no CPUs"),
            "empty XDP CPU core selection must produce an error"
        );
    }
}
