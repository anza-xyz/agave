//! Configuration TOML parsing, version checks, and default merging.

use {
    crate::{Diagnostic, ValidatedConfig, XdpOverrides, xdp},
    std::path::Path,
};

/// The built-in defaults and reference for the config file format.
const DEFAULT_CONFIG: &str = include_str!("../default_config.toml");

const SCHEMA_VERSION: i64 = 1;
const DEFAULT_DESCRIPTION: &str = "<built-in>";
const INPUT_DESCRIPTION: &str = "<input>";

/// Load the built-in defaults merged with the user config file and validate the result.
pub fn load(user_path: Option<&Path>) -> Result<(ValidatedConfig, Vec<Diagnostic>), Diagnostic> {
    let Some(path) = user_path else {
        return validate(None, DEFAULT_DESCRIPTION, XdpOverrides::default());
    };
    load_with_xdp_overrides(path, XdpOverrides::default())
}

/// Load a user file with explicit XDP flags taking precedence over its settings.
/// Endpoint queue references are checked against the resulting worker pool.
pub fn load_with_xdp_overrides(
    path: &Path,
    overrides: XdpOverrides,
) -> Result<(ValidatedConfig, Vec<Diagnostic>), Diagnostic> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        Diagnostic(format!(
            "failed to read config file `{}`: {error}",
            path.display()
        ))
    })?;
    validate(Some(&text), &path.display().to_string(), overrides)
}

/// Parse user TOML, merge it with the built-in defaults, and validate the result.
///
/// The input must include the supported `schema_version`. The returned list
/// contains any validation warnings.
///
/// ```
/// use agave_validator_config::parse;
///
/// let (config, warnings) = parse("schema_version = 1\nxdp.enabled = false")?;
/// assert!(!config.xdp_enabled());
/// assert!(warnings.is_empty());
/// # Ok::<(), agave_validator_config::Diagnostic>(())
/// ```
pub fn parse(text: &str) -> Result<(ValidatedConfig, Vec<Diagnostic>), Diagnostic> {
    validate(Some(text), INPUT_DESCRIPTION, XdpOverrides::default())
}

fn parse_table(text: &str, source: &str) -> Result<toml::Table, Diagnostic> {
    let mut table: toml::Table =
        toml::from_str(text).map_err(|error| Diagnostic::invalid_file(source, error))?;
    let reason = match table.remove("schema_version") {
        Some(toml::Value::Integer(SCHEMA_VERSION)) => return Ok(table),
        Some(toml::Value::Integer(version)) => format!("{version} is unsupported"),
        _ => "must be set to an integer".to_owned(),
    };
    Err(Diagnostic::invalid_file(
        source,
        format_args!("schema_version {reason}; this binary supports version {SCHEMA_VERSION}"),
    ))
}

fn merge_tables(base: &mut toml::Table, user: toml::Table, path: &mut Vec<String>) {
    // The user supplies the interface labels; matching labels inherit fields.
    if path.len() == 1 && path[0] == "interfaces" {
        base.retain(|label, _| user.contains_key(label));
    }
    for (key, value) in user {
        // Device and worker selectors must not combine variants across files.
        let replace = (path.len() == 2 && path[0] == "interfaces" && key == "device")
            || (path.len() == 3 && path[0] == "interfaces" && path[2] == "xdp" && key == "workers");
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(user)) if !replace => {
                path.push(key);
                merge_tables(base, user, path);
                path.pop();
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn validate(
    user: Option<&str>,
    source: &str,
    overrides: XdpOverrides,
) -> Result<(ValidatedConfig, Vec<Diagnostic>), Diagnostic> {
    let mut merged = parse_table(DEFAULT_CONFIG, DEFAULT_DESCRIPTION)?;
    if let Some(text) = user {
        merge_tables(&mut merged, parse_table(text, source)?, &mut Vec::new());
    }
    let invalid = |error| Diagnostic::invalid_file(source, error);
    let mut effective = serde_path_to_error::deserialize(merged)
        .map_err(Diagnostic::schema)
        .map_err(invalid)?;
    overrides.apply(&mut effective)?;
    xdp::validate(effective).map_err(invalid)
}
