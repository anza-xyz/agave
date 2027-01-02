use crate::{Diagnostic, ValidatedConfig, parse};

pub(crate) fn parse_test_config(contents: &str) -> ValidatedConfig {
    parse(contents)
        .unwrap_or_else(|error| panic!("invalid test config:\n{contents}\n{error}"))
        .0
}

pub(crate) fn parse_worker_config(workers: &str) -> Result<ValidatedConfig, Diagnostic> {
    parse(&format!(
        "schema_version = 1\ninterfaces.primary.xdp.workers = {workers}"
    ))
    .map(|(config, _)| config)
}
