//! Logical network interfaces and device selectors.

use {
    crate::{Diagnostic, xdp::InterfaceXdp},
    serde::Deserialize,
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NetworkDeviceSelector {
    Route(RouteSelector),
    Name(String),
}

impl NetworkDeviceSelector {
    pub(crate) fn validate(&self) -> Result<(), Diagnostic> {
        let invalid = |reason: &str| Diagnostic(format!("device.name {reason}"));
        match self {
            Self::Name(name) if name.is_empty() => Err(invalid("must not be empty")),
            Self::Name(name) if name.contains('\0') => {
                Err(invalid("must not contain a NUL character"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RouteSelector {
    Default,
}

/// An `[interfaces.<label>]` section: the device to bind and its XDP settings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkInterface {
    pub(crate) device: NetworkDeviceSelector,
    pub(crate) xdp: InterfaceXdp,
}
