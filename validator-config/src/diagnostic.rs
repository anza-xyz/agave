//! Human-readable errors and warnings for validator configuration.

use {
    serde_path_to_error::Segment,
    std::{borrow::Cow, fmt},
};

/// A configuration error or warning suitable for display at startup.
#[derive(Debug)]
pub struct Diagnostic(pub(crate) String);

impl Diagnostic {
    pub(crate) fn invalid_file(source: &str, error: impl fmt::Display) -> Self {
        Self(format!("invalid config file `{source}`: {error}"))
    }

    pub(crate) fn schema(error: serde_path_to_error::Error<toml::de::Error>) -> Self {
        let mut path = String::new();
        for segment in error.path() {
            match segment {
                Segment::Map { key } | Segment::Enum { variant: key } => {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(&format_field_key(key));
                }
                Segment::Seq { index } => path.push_str(&format!("[{index}]")),
                Segment::Unknown => break,
            }
        }
        let message = error.inner().message();
        if path.is_empty() {
            Self(message.to_owned())
        } else {
            Self(format!("{message}\nin `{path}`"))
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Diagnostic {}

pub(crate) fn format_interface_path(label: &str) -> String {
    format!("interfaces.{}", format_field_key(label))
}

fn format_field_key(key: &str) -> Cow<'_, str> {
    if !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        Cow::Borrowed(key)
    } else {
        Cow::Owned(format_label(key))
    }
}

pub(crate) fn format_label(label: &str) -> String {
    toml::Value::String(label.to_string()).to_string()
}
