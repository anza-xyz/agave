use crate::{Diagnostic, ValidatedConfig, parse};

pub(crate) fn parse_test_config(contents: &str) -> ValidatedConfig {
    parse(contents)
        .unwrap_or_else(|error| panic!("invalid test config:\n{contents}\n{error}"))
        .0
}

pub(crate) fn parse_worker_config(workers: &str) -> Result<ValidatedConfig, Diagnostic> {
    parse(&format!(
        r#"
schema_version = 1
[interfaces.primary]
device.name = "eth0"
[interfaces.primary.xdp]
zero_copy = false
workers = {workers}
"#
    ))
    .map(|(config, _)| config)
}
