#![cfg(feature = "agave-unstable-api")]

//! Validator configuration schema, TOML parsing, and policy validation.
//! XDP policy resolution uses supplied CPU information; device lookup and
//! transmitter setup belong to the validator.

mod diagnostic;
mod file;
mod interface;
mod xdp;

pub use {
    diagnostic::Diagnostic,
    file::{load, load_with_xdp_overrides, parse},
    interface::{NetworkDeviceSelector, RouteSelector},
    xdp::{XdpEndpoints, XdpOverrides, XdpRuntimeConfig, XdpWorkerBinding},
};
use {
    interface::NetworkInterface,
    serde::Deserialize,
    std::collections::{BTreeMap, BTreeSet},
    xdp::{ConfigXdp, EndpointXdp},
};

/// An endpoint's section, such as `[tpu]`, after merging the user config file over
/// the built-in defaults, before validation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectiveEndpoint {
    xdp: EndpointXdp,
}

/// The built-in defaults merged with the user config file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectiveConfig {
    xdp: ConfigXdp,
    interfaces: BTreeMap<String, NetworkInterface>,
    gossip: EffectiveEndpoint,
    repair: EffectiveEndpoint,
    tpu: EffectiveEndpoint,
    turbine: EffectiveEndpoint,
    votor: EffectiveEndpoint,
}

/// Effective settings that passed host-independent validation.
#[derive(Debug)]
pub struct ValidatedConfig {
    effective: EffectiveConfig,
    // In declaration order. Empty when XDP is disabled.
    worker_queue_ids: Vec<u32>,
    inactive_queue_ids: BTreeSet<u32>,
}

impl ValidatedConfig {
    /// Whether XDP is enabled for all endpoints.
    pub fn xdp_enabled(&self) -> bool {
        self.effective.xdp.enabled
    }
}

impl EffectiveConfig {
    fn endpoints(&self) -> XdpEndpoints<&EndpointXdp> {
        XdpEndpoints {
            gossip: &self.gossip.xdp,
            repair: &self.repair.xdp,
            tpu: &self.tpu.xdp,
            turbine: &self.turbine.xdp,
            votor: &self.votor.xdp,
        }
    }
}

#[cfg(test)]
mod test_utils;
#[cfg(test)]
mod tests;
