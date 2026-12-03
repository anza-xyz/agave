//! XDP worker pools, queue selections, and their validation.

mod runtime;

pub use runtime::XdpRuntimeConfig;
use {
    crate::{
        Diagnostic, EffectiveConfig, NetworkDeviceSelector, ValidatedConfig,
        diagnostic::{format_interface_path, format_label},
    },
    serde::Deserialize,
    std::collections::BTreeSet,
};

// Bound the declared worker pool while allowing headroom above
// 256-channel NIC configurations. This limits worker count, not queue IDs.
pub(crate) const MAX_XDP_WORKERS: usize = 512;

/// Explicit validator command-line settings applied before XDP reference validation.
#[derive(Debug, Default)]
pub struct XdpOverrides {
    pub disable: bool,
    pub interface: Option<String>,
    pub cpus: Option<Vec<usize>>,
    pub zero_copy: Option<bool>,
}

impl XdpOverrides {
    pub(crate) fn apply(self, config: &mut EffectiveConfig) -> Result<(), Diagnostic> {
        if self.disable {
            config.xdp.enabled = false;
        }
        // Interface overrides address the sole active interface. Validation reports
        // missing or ambiguous interfaces using the ordinary config diagnostics.
        if !config.xdp.enabled || config.interfaces.len() != 1 {
            return Ok(());
        }
        let interface = config
            .interfaces
            .values_mut()
            .next()
            .expect("checked for exactly one interface");
        if let Some(name) = self.interface {
            let device = NetworkDeviceSelector::Name(name);
            device
                .validate()
                .map_err(|error| Diagnostic::invalid_file("--xdp-interface", error))?;
            interface.device = device;
        }
        if let Some(cpus) = self.cpus {
            let workers = XdpWorkerPool::Cpus(cpus);
            workers
                .validate()
                .map_err(|error| Diagnostic::invalid_file("--xdp-cpu-cores", error))?;
            interface.xdp.workers = workers;
        }
        if let Some(zero_copy) = self.zero_copy {
            interface.xdp.zero_copy = zero_copy;
        }
        Ok(())
    }
}

/// How the XDP worker pool assigns hardware queues to CPUs.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum XdpWorkerPool {
    /// Assign CPUs automatically at runtime.
    Auto { count: usize },
    /// Assign queue IDs in sequence using these CPUs in order.
    Cpus(Vec<usize>),
    /// Assign each worker an explicit queue ID and CPU.
    Bindings(Vec<XdpWorkerBinding>),
}

/// An XDP worker's hardware queue and the CPU it runs on.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct XdpWorkerBinding {
    pub queue: u32,
    pub cpu: usize,
}

/// The queue selection for an endpoint.
#[derive(Debug, Deserialize)]
#[serde(
    rename_all = "snake_case",
    expecting = "\"all\" or an array of non-negative 32-bit queue IDs"
)]
enum QueueSelection {
    /// Every declared worker queue.
    All,
    /// Specific hardware queue IDs, in sender order.
    #[serde(untagged)]
    Explicit(Vec<u32>),
}

/// An interface's `xdp` section: zero-copy mode and its worker pool.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct InterfaceXdp {
    pub(crate) zero_copy: bool,
    pub(crate) workers: XdpWorkerPool,
}

/// An endpoint's `[<endpoint>.xdp]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndpointXdp {
    tx: EndpointTx,
}

/// The interface and hardware queues an endpoint transmits on.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointTx {
    interface: String,
    queues: QueueSelection,
}

/// The top-level `[xdp]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigXdp {
    pub(crate) enabled: bool,
}

fn find_duplicate<T: Copy + Ord>(values: impl IntoIterator<Item = T>) -> Option<T> {
    let mut seen = BTreeSet::new();
    values.into_iter().find(|value| !seen.insert(*value))
}

impl XdpWorkerPool {
    pub(crate) fn validate(&self) -> Result<(), Diagnostic> {
        let (field, len) = match self {
            Self::Auto { count } => ("auto.count", *count),
            Self::Cpus(cpus) => ("cpus", cpus.len()),
            Self::Bindings(bindings) => ("bindings", bindings.len()),
        };
        let invalid = |message: String| Diagnostic(format!("workers.{field} {message}"));
        if !(1..=MAX_XDP_WORKERS).contains(&len) {
            return Err(invalid(format!(
                "must request between 1 and {MAX_XDP_WORKERS} workers; found {len}"
            )));
        }
        let duplicate_cpu = match self {
            Self::Auto { .. } => None,
            Self::Cpus(cpus) => find_duplicate(cpus.iter().copied()),
            Self::Bindings(bindings) => {
                if let Some(queue) = find_duplicate(bindings.iter().map(|binding| binding.queue)) {
                    return Err(invalid(format!("contains duplicate queue {queue}")));
                }
                find_duplicate(bindings.iter().map(|binding| binding.cpu))
            }
        };
        if let Some(cpu) = duplicate_cpu {
            return Err(invalid(format!("contains duplicate CPU {cpu}")));
        }
        Ok(())
    }

    fn queue_ids(&self) -> Vec<u32> {
        match self {
            Self::Auto { count } => (0..*count as u32).collect(),
            Self::Cpus(cpus) => (0..cpus.len() as u32).collect(),
            Self::Bindings(bindings) => bindings.iter().map(|binding| binding.queue).collect(),
        }
    }
}

impl EffectiveConfig {
    /// Hardware queues in each endpoint's sender order.
    pub(crate) fn selected_queues<'a>(
        &'a self,
        worker_queue_ids: &'a [u32],
    ) -> XdpEndpoints<&'a [u32]> {
        self.endpoints().map(|&endpoint| match &endpoint.tx.queues {
            QueueSelection::All => worker_queue_ids,
            QueueSelection::Explicit(queues) => queues.as_slice(),
        })
    }
}

/// One value per validator network endpoint that uses XDP.
#[derive(Debug)]
pub struct XdpEndpoints<T> {
    pub gossip: T,
    pub repair: T,
    pub tpu: T,
    pub turbine: T,
    pub votor: T,
}

impl<T> XdpEndpoints<T> {
    fn map<'a, U>(&'a self, mut f: impl FnMut(&'a T) -> U) -> XdpEndpoints<U> {
        XdpEndpoints {
            gossip: f(&self.gossip),
            repair: f(&self.repair),
            tpu: f(&self.tpu),
            turbine: f(&self.turbine),
            votor: f(&self.votor),
        }
    }

    fn named(&self) -> [(&'static str, &T); 5] {
        let Self {
            gossip,
            repair,
            tpu,
            turbine,
            votor,
        } = self;
        [
            ("gossip", gossip),
            ("repair", repair),
            ("tpu", tpu),
            ("turbine", turbine),
            ("votor", votor),
        ]
    }

    pub(crate) fn get_values(&self) -> [&T; 5] {
        self.named().map(|(_, value)| value)
    }
}

/// Validate schema constraints independently of host state, even when XDP is
/// disabled. Deserialization alone does not check them.
fn validate_structural(config: &EffectiveConfig) -> Result<(), Diagnostic> {
    for (label, interface) in &config.interfaces {
        interface
            .device
            .validate()
            .map_err(|error| Diagnostic(format!("{}.{error}", format_interface_path(label))))?;
        interface
            .xdp
            .workers
            .validate()
            .map_err(|error| Diagnostic(format!("{}.xdp.{error}", format_interface_path(label))))?;
    }
    for (name, endpoint) in config.endpoints().named() {
        let QueueSelection::Explicit(queues) = &endpoint.tx.queues else {
            continue;
        };
        if queues.is_empty() {
            return Err(Diagnostic(format!(
                "{name}.xdp.tx.queues must not be an empty queue list"
            )));
        }
        if let Some(queue) = find_duplicate(queues.iter().copied()) {
            return Err(Diagnostic(format!(
                "{name}.xdp.tx.queues contains duplicate queue {queue}"
            )));
        }
    }
    Ok(())
}

fn validate_interfaces(config: &EffectiveConfig) -> Result<(&str, &XdpWorkerPool), Diagnostic> {
    for (name, endpoint) in config.endpoints().named() {
        let label = &endpoint.tx.interface;
        if !config.interfaces.contains_key(label) {
            let declared = config
                .interfaces
                .keys()
                .map(|label| format_label(label))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Diagnostic(format!(
                "{name}.xdp.tx.interface names {}, which is not a declared interface; declared: \
                 [{declared}]",
                format_label(label),
            )));
        }
    }
    match config.interfaces.first_key_value() {
        Some((label, interface)) if config.interfaces.len() == 1 => {
            Ok((label, &interface.xdp.workers))
        }
        _ => Err(Diagnostic(format!(
            "interfaces must contain exactly one effective interface when XDP is enabled; found {}",
            config.interfaces.len()
        ))),
    }
}

fn validate_queues(config: &EffectiveConfig) -> Result<(Vec<u32>, BTreeSet<u32>), Diagnostic> {
    if !config.xdp.enabled {
        return Ok((Vec::new(), BTreeSet::new()));
    }
    let (label, workers) = validate_interfaces(config)?;
    let worker_queue_ids = workers.queue_ids();
    let declared: BTreeSet<_> = worker_queue_ids.iter().copied().collect();
    for (name, endpoint) in config.endpoints().named() {
        let QueueSelection::Explicit(queues) = &endpoint.tx.queues else {
            continue;
        };
        let missing: Vec<_> = queues
            .iter()
            .filter(|queue| !declared.contains(queue))
            .map(ToString::to_string)
            .collect();
        if !missing.is_empty() {
            return Err(Diagnostic(format!(
                "{name}.xdp.tx.queues references queue(s) {} not declared by {}.xdp.workers",
                missing.join(", "),
                format_interface_path(label)
            )));
        }
    }

    // Reuse the membership set to find unused workers. Validate every explicit
    // reference above, even if another endpoint selects the entire pool.
    let mut inactive = declared;
    for &queues in config.selected_queues(&worker_queue_ids).get_values() {
        if queues.len() == worker_queue_ids.len() {
            inactive.clear();
            break;
        }
        for queue in queues {
            inactive.remove(queue);
        }
    }
    Ok((worker_queue_ids, inactive))
}

pub(crate) fn validate(
    effective: EffectiveConfig,
) -> Result<(ValidatedConfig, Vec<Diagnostic>), Diagnostic> {
    validate_structural(&effective)?;
    let (worker_queue_ids, inactive) = validate_queues(&effective)?;
    let config = ValidatedConfig {
        effective,
        worker_queue_ids,
        inactive_queue_ids: inactive,
    };
    if config.inactive_queue_ids.is_empty() {
        return Ok((config, Vec::new()));
    }
    let (label, _) = config
        .effective
        .interfaces
        .first_key_value()
        .expect("enabled XDP has one validated interface");
    let label = format_label(label);
    let warnings = config
        .worker_queue_ids
        .iter()
        .filter(|id| config.inactive_queue_ids.contains(id))
        .map(|queue| {
            Diagnostic(format!(
                "worker queue {queue} on interface {label} is inactive (unreferenced)"
            ))
        })
        .collect();
    Ok((config, warnings))
}
