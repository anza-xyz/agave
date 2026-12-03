use {
    super::args::xdp_config,
    agave_cpu_utils::cpu_affinity,
    agave_validator_config::{
        NetworkDeviceSelector, RouteSelector, ValidatedConfig, XdpRuntimeConfig,
    },
    agave_xdp::{
        device::NetworkDevice,
        interface_ipv4,
        transmitter::{QueueCpuBinding, TransmitterBuilder, XdpConfig},
    },
    clap::ArgMatches,
    solana_core::{
        system_monitor_service::XdpNetworkConfigReport,
        validator::{XdpComponents, XdpTransmitSetup},
    },
    std::{
        net::{IpAddr, Ipv4Addr},
        sync::{Arc, atomic::AtomicBool},
    },
};

pub(super) struct XdpTransmitConfig {
    pub(super) transmitter: XdpConfig,
    components: XdpComponents,
}

impl XdpTransmitConfig {
    fn all_senders(transmitter: XdpConfig) -> Self {
        let all: Box<[usize]> = (0..transmitter.queues.len()).collect();
        Self {
            transmitter,
            components: XdpComponents {
                tpu: Some(all.clone()),
                turbine: Some(all.clone()),
                repair: Some(all.clone()),
                gossip: Some(all.clone()),
                votor: Some(all),
            },
        }
    }
}

impl From<XdpRuntimeConfig> for XdpTransmitConfig {
    fn from(runtime: XdpRuntimeConfig) -> Self {
        let device = match runtime.device() {
            NetworkDeviceSelector::Name(name) => Some(name.as_str()),
            NetworkDeviceSelector::Route(RouteSelector::Default) => None,
        };
        let workers = runtime
            .workers()
            .iter()
            .map(|binding| QueueCpuBinding {
                queue: binding.queue,
                cpu: binding.cpu,
            })
            .collect();
        let positions = runtime.sender_positions();
        Self {
            transmitter: XdpConfig::new(device, workers, runtime.zero_copy()),
            components: XdpComponents {
                gossip: Some(positions.gossip.into()),
                repair: Some(positions.repair.into()),
                tpu: Some(positions.tpu.into()),
                turbine: Some(positions.turbine.into()),
                votor: Some(positions.votor.into()),
            },
        }
    }
}

pub(super) fn transmit_config(
    matches: &ArgMatches,
    file_config: Option<&ValidatedConfig>,
) -> Result<Option<XdpTransmitConfig>, String> {
    if let Some(config) = file_config {
        if !config.xdp_enabled() {
            return Ok(None);
        }
        let affinity = cpu_affinity(None)
            .map_err(|error| format!("failed to query process CPU affinity for XDP: {error}"))?
            .into_iter()
            .map(|cpu| *cpu)
            .collect();
        return config
            .resolve_xdp(&affinity)
            .map(|config| config.map(Into::into))
            .map_err(|error| error.to_string());
    }

    Ok(xdp_config::new_config(matches)?.map(XdpTransmitConfig::all_senders))
}

pub(super) fn build_xdp_transmit_setup(
    config: XdpTransmitConfig,
    bind_ip_addr: IpAddr,
    exit: Arc<AtomicBool>,
) -> Result<(XdpTransmitSetup, XdpNetworkConfigReport), String> {
    let XdpTransmitConfig {
        transmitter: mut xdp_config,
        components,
    } = config;
    let device = if let Some(interface) = xdp_config.interface.as_ref() {
        NetworkDevice::new(interface)
            .map_err(|err| format!("failed to open XDP interface {interface:?}: {err}"))?
    } else {
        NetworkDevice::new_from_default_route().map_err(|err| {
            format!("failed to select XDP interface from the default route: {err}")
        })?
    };

    let xdp_interface = device.name().to_string();
    // Keep the transmitter and metrics on the selected XDP device. Source IP lookup
    // uses the same interface name, with bond-master fallback.
    xdp_config.interface = Some(xdp_interface.clone());
    let src_ip = resolve_xdp_source_ip(bind_ip_addr, &xdp_interface)?;
    let transmitter_builder = TransmitterBuilder::new(xdp_config, exit)
        .map_err(|err| format!("failed to create XDP transmitter on {xdp_interface}: {err}"))?;
    let zero_copy = transmitter_builder
        .zero_copy()
        .map_err(|err| format!("failed to read XDP socket mode on {xdp_interface}: {err}"))?;
    log::info!("XDP transmitting on {xdp_interface}, zero_copy={zero_copy}");
    Ok((
        XdpTransmitSetup {
            transmitter_builder,
            src_ip,
            components,
        },
        XdpNetworkConfigReport {
            zero_copy,
            interface: xdp_interface,
        },
    ))
}

fn resolve_xdp_source_ip(bind_address: IpAddr, interface: &str) -> Result<Ipv4Addr, String> {
    match bind_address {
        IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
        IpAddr::V4(_) => interface_ipv4(interface)
            .map_err(|err| format!("failed to resolve XDP source IPv4 address: {err}")),
        IpAddr::V6(_) => Err("XDP does not support IPv6 bind addresses".to_string()),
    }
}

#[cfg(test)]
mod xdp_tests {
    use {
        super::*,
        std::net::{IpAddr, Ipv4Addr, Ipv6Addr},
    };

    #[test]
    fn test_file_config_maps_hardware_queues_to_component_senders() {
        let (config, _) = agave_validator_config::parse(
            r#"
schema_version = 1
gossip.xdp.tx.queues = [7]
repair.xdp.tx.queues = [3]
tpu.xdp.tx.queues = [7, 3]
turbine.xdp.tx.queues = [3, 7]
votor.xdp.tx.queues = [3]
[interfaces.primary]
device.name = "eth1"
xdp.zero_copy = true
xdp.workers.bindings = [{queue = 3, cpu = 8}, {queue = 5, cpu = 9}, {queue = 7, cpu = 10}]
"#,
        )
        .unwrap();
        let runtime = config.resolve_xdp(&[0, 8, 9, 10].into()).unwrap().unwrap();
        let XdpTransmitConfig {
            transmitter,
            components,
        } = runtime.into();
        assert_eq!(transmitter.interface.as_deref(), Some("eth1"));
        assert!(transmitter.zero_copy);
        assert_eq!(
            transmitter
                .queues
                .iter()
                .map(|b| (b.queue, b.cpu))
                .collect::<Vec<_>>(),
            [(3, 8), (7, 10)],
        );
        assert_eq!(components.gossip.as_deref(), Some([1].as_slice()));
        assert_eq!(components.repair.as_deref(), Some([0].as_slice()));
        assert_eq!(components.tpu.as_deref(), Some([1, 0].as_slice()));
        assert_eq!(components.turbine.as_deref(), Some([0, 1].as_slice()));
        assert_eq!(components.votor.as_deref(), Some([0].as_slice()));
    }

    #[test]
    fn test_resolve_xdp_source_ip() {
        let address = Ipv4Addr::new(192, 0, 2, 1);
        for (bind, interface, expected) in [
            (IpAddr::V4(address), "", Ok(address)),
            (
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                "lo",
                Ok(Ipv4Addr::LOCALHOST),
            ),
            (
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                "",
                Err("failed to resolve XDP source IPv4 address"),
            ),
            (
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                "",
                Err("does not support IPv6"),
            ),
        ] {
            let result = resolve_xdp_source_ip(bind, interface);
            match expected {
                Ok(expected) => assert_eq!(
                    result.expect("a valid IPv4 source address should resolve"),
                    expected,
                    "source IPv4 selection must use the explicit bind address or fall back to the \
                     selected interface for unspecified binds: {bind} on {interface:?}"
                ),
                Err(expected) => {
                    let error = result.expect_err("invalid source address setup should fail");
                    assert!(
                        error.contains(expected),
                        "invalid XDP source address setup must return a descriptive error \
                         containing {expected:?}: {bind} on {interface:?}: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_build_xdp_transmit_setup_reports_transmitter_error() {
        let result = build_xdp_transmit_setup(
            XdpTransmitConfig::all_senders(XdpConfig::new(
                Some("lo"),
                vec![QueueCpuBinding {
                    queue: 0,
                    cpu: usize::MAX,
                }],
                false,
            )),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
            Arc::new(AtomicBool::new(false)),
        );
        let error = result
            .err()
            .expect("an invalid CPU ID should fail transmitter initialization");
        assert!(
            error.contains("failed to create XDP transmitter on lo: invalid CPU"),
            "transmitter errors must identify the selected interface and the failure: {error}"
        );
    }
}
