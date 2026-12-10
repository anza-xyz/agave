//! Exports `DataPoint`s as OTLP gauges over HTTP/protobuf.
//!
//! Configured with the standard OpenTelemetry exporter environment variables:
//! - `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` (used verbatim), or
//!   `OTEL_EXPORTER_OTLP_ENDPOINT` (with `/v1/metrics` appended)
//! - `OTEL_EXPORTER_OTLP_HEADERS`: `key=value,...`, values percent-encoded
//! - `OTEL_EXPORTER_OTLP_COMPRESSION`: `gzip` or unset
//! - `OTEL_SERVICE_NAME`: defaults to the executable name
//!
//! `OTEL_EXPORTER_OTLP_METRICS_*` variants take precedence over the generic ones.
//!
//! Every numeric or bool field of a `DataPoint` becomes one gauge named `<point>.<field>`, with
//! the point's tags as attributes. String fields are not exported.

use {
    crate::{
        datapoint::DataPoint,
        metrics::{MetricsWriter, get_host_id},
    },
    flate2::{Compression, write::GzEncoder},
    log::*,
    prost::Message,
    proto::{
        ExportMetricsServiceRequest, Gauge, InstrumentationScope, KeyValue, Metric,
        NumberDataPoint, Resource, ResourceMetrics, ScopeMetrics, metric, number_data_point::Value,
    },
    reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
    std::{collections::HashMap, env, io::Write, time::UNIX_EPOCH},
};

mod proto;

#[derive(Debug, PartialEq)]
struct OtlpConfig {
    endpoint: String,
    headers: HeaderMap,
    gzip: bool,
    service_name: String,
}

impl OtlpConfig {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let get = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let metrics_or_generic = |suffix: &str| {
            get(&format!("OTEL_EXPORTER_OTLP_METRICS_{suffix}"))
                .or_else(|| get(&format!("OTEL_EXPORTER_OTLP_{suffix}")))
        };

        let endpoint = get("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT").or_else(|| {
            get("OTEL_EXPORTER_OTLP_ENDPOINT")
                .map(|base| format!("{}/v1/metrics", base.trim_end_matches('/')))
        })?;
        let headers = metrics_or_generic("HEADERS")
            .map(|raw| parse_headers(&raw))
            .unwrap_or_default();
        let gzip = metrics_or_generic("COMPRESSION").is_some_and(|value| value.trim() == "gzip");
        let service_name = get("OTEL_SERVICE_NAME").unwrap_or_else(default_service_name);

        Some(Self {
            endpoint,
            headers,
            gzip,
            service_name,
        })
    }
}

fn default_service_name() -> String {
    env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem()?.to_str().map(str::to_string))
        .unwrap_or_else(|| "unknown_service".to_string())
}

fn parse_headers(raw: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for entry in raw.split(',').filter(|entry| !entry.trim().is_empty()) {
        let Some((key, value)) = entry.split_once('=') else {
            warn!("otlp: ignoring malformed header entry");
            continue;
        };
        let key = percent_decode(key.trim());
        let name = HeaderName::from_bytes(key.as_bytes());
        let value = HeaderValue::from_str(&percent_decode(value.trim()));
        match (name, value) {
            (Ok(name), Ok(mut value)) => {
                value.set_sensitive(true);
                headers.insert(name, value);
            }
            _ => warn!("otlp: ignoring invalid header {key}"),
        }
    }
    headers
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = s
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Parses a field value from the InfluxDB encoding produced by `DataPoint::add_field_*`.
/// Returns `None` for string fields.
fn parse_field_value(raw: &str) -> Option<Value> {
    if let Some(int) = raw.strip_suffix('i') {
        return int.parse().ok().map(Value::AsInt);
    }
    match raw {
        "true" => Some(Value::AsInt(1)),
        "false" => Some(Value::AsInt(0)),
        _ if raw.starts_with('"') => None,
        _ => raw.parse().ok().map(Value::AsDouble),
    }
}

fn build_request(
    points: &[DataPoint],
    service_name: &str,
    host_id: &str,
) -> ExportMetricsServiceRequest {
    let mut index = HashMap::<(&str, &str), usize>::new();
    let mut gauges = Vec::<(String, Vec<NumberDataPoint>)>::new();

    for point in points {
        let time_unix_nano = point
            .timestamp
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_nanos() as u64);

        for (field, raw) in &point.fields {
            let Some(value) = parse_field_value(raw) else {
                continue;
            };
            let slot = *index.entry((point.name, field)).or_insert_with(|| {
                gauges.push((format!("{}.{field}", point.name), Vec::new()));
                gauges.len() - 1
            });
            gauges[slot].1.push(NumberDataPoint {
                attributes: point
                    .tags
                    .iter()
                    .map(|(key, value)| KeyValue::string(key, value))
                    .collect(),
                time_unix_nano,
                value: Some(value),
            });
        }
    }

    let metrics = gauges
        .into_iter()
        .map(|(name, data_points)| Metric {
            name,
            data: Some(metric::Data::Gauge(Gauge { data_points })),
        })
        .collect();

    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![
                    KeyValue::string("service.name", service_name),
                    KeyValue::string("service.instance.id", host_id),
                ],
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: env!("CARGO_PKG_NAME").to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                }),
                metrics,
            }],
        }],
    }
}

fn gzip(body: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(body.len() / 4), Compression::fast());
    encoder.write_all(body)?;
    encoder.finish()
}

pub struct OtlpMetricsWriter {
    config: Option<OtlpConfig>,
}

impl Default for OtlpMetricsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl OtlpMetricsWriter {
    /// Reads the configuration from the environment. Disabled if no endpoint is set.
    pub fn new() -> Self {
        let config = OtlpConfig::from_lookup(|name| env::var(name).ok());
        match &config {
            Some(config) => info!(
                "otlp metrics: endpoint={} gzip={} service.name={}",
                config.endpoint, config.gzip, config.service_name
            ),
            None => info!("otlp metrics disabled: no endpoint configured"),
        }
        Self { config }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.is_some()
    }
}

impl MetricsWriter for OtlpMetricsWriter {
    fn write(&self, client: &reqwest::blocking::Client, points: Vec<DataPoint>) {
        let Some(config) = &self.config else {
            return;
        };

        let body = build_request(&points, &config.service_name, &get_host_id()).encode_to_vec();

        let request = client
            .post(&config.endpoint)
            .headers(config.headers.clone())
            .header(CONTENT_TYPE, "application/x-protobuf");
        let request = if config.gzip {
            match gzip(&body) {
                Ok(compressed) => request.header(CONTENT_ENCODING, "gzip").body(compressed),
                Err(err) => {
                    warn!("otlp: gzip failed: {err}");
                    return;
                }
            }
        } else {
            request.body(body)
        };

        match request.send() {
            Ok(response) if !response.status().is_success() => {
                warn!("otlp submit response unsuccessful: {}", response.status());
            }
            Ok(_) => {}
            Err(err) => warn!("otlp submit error: {err}"),
        }
    }
}

#[cfg(test)]
mod test {
    use {
        super::*,
        proto::any_value,
        std::time::{Duration, SystemTime},
    };

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn test_parse_field_value() {
        let mut point = DataPoint::new("p");
        point
            .add_field_i64("i", -42)
            .add_field_f64("f", 1.5)
            .add_field_f64("whole", 3.0)
            .add_field_bool("t", true)
            .add_field_bool("f", false)
            .add_field_str("s", "1i");
        let values: Vec<_> = point
            .fields
            .iter()
            .map(|(_, raw)| parse_field_value(raw))
            .collect();

        assert_eq!(
            values,
            vec![
                Some(Value::AsInt(-42)),
                Some(Value::AsDouble(1.5)),
                Some(Value::AsDouble(3.0)),
                Some(Value::AsInt(1)),
                Some(Value::AsInt(0)),
                None,
            ]
        );
    }

    #[test]
    fn test_config_disabled_without_endpoint() {
        assert_eq!(OtlpConfig::from_lookup(lookup(&[])), None);
        assert_eq!(
            OtlpConfig::from_lookup(lookup(&[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")])),
            None
        );
    }

    #[test]
    fn test_config_endpoint() {
        let config = OtlpConfig::from_lookup(lookup(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318/"),
            ("OTEL_SERVICE_NAME", "validator"),
        ]))
        .unwrap();
        assert_eq!(config.endpoint, "http://collector:4318/v1/metrics");
        assert_eq!(config.service_name, "validator");
        assert!(!config.gzip);
        assert!(config.headers.is_empty());

        let config = OtlpConfig::from_lookup(lookup(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "http://other/custom"),
        ]))
        .unwrap();
        assert_eq!(config.endpoint, "http://other/custom");
    }

    #[test]
    fn test_config_headers_and_compression() {
        let config = OtlpConfig::from_lookup(lookup(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            (
                "OTEL_EXPORTER_OTLP_HEADERS",
                "Authorization=Basic%20abc%3D,malformed,x-tenant = a ,",
            ),
            ("OTEL_EXPORTER_OTLP_COMPRESSION", "none"),
            ("OTEL_EXPORTER_OTLP_METRICS_COMPRESSION", "gzip"),
        ]))
        .unwrap();
        assert_eq!(config.headers.len(), 2);
        assert_eq!(config.headers["authorization"], "Basic abc=");
        assert!(config.headers["authorization"].is_sensitive());
        assert_eq!(config.headers["x-tenant"], "a");
        assert!(config.gzip);
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("a%20b%2c%zz%4"), "a b,%zz%4");
    }

    #[test]
    fn test_build_request() {
        let timestamp = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789);
        let mut first = DataPoint::new("bank");
        first
            .add_tag("kind", "a")
            .add_field_i64("slot", 7)
            .add_field_str("note", "dropped")
            .add_field_f64("ratio", 0.5);
        first.timestamp = timestamp;
        let mut second = DataPoint::new("bank");
        second.add_tag("kind", "b").add_field_i64("slot", 8);
        second.timestamp = SystemTime::now();
        let mut only_strings = DataPoint::new("panic");
        only_strings.add_field_str("message", "boom");

        let request = build_request(&[first, second, only_strings], "validator", "host");
        let decoded =
            ExportMetricsServiceRequest::decode(request.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, request);

        let resource_metrics = &request.resource_metrics[0];
        assert_eq!(
            resource_metrics.resource.as_ref().unwrap().attributes,
            vec![
                KeyValue::string("service.name", "validator"),
                KeyValue::string("service.instance.id", "host"),
            ]
        );

        let metrics = &resource_metrics.scope_metrics[0].metrics;
        let names: Vec<_> = metrics.iter().map(|metric| metric.name.as_str()).collect();
        assert_eq!(names, ["bank.slot", "bank.ratio"]);

        let Some(metric::Data::Gauge(slot)) = &metrics[0].data else {
            panic!("expected gauge");
        };
        assert_eq!(slot.data_points.len(), 2);
        assert_eq!(slot.data_points[0].value, Some(Value::AsInt(7)));
        assert_eq!(
            slot.data_points[0].time_unix_nano,
            1_700_000_000_123_456_789
        );
        assert_eq!(slot.data_points[1].value, Some(Value::AsInt(8)));
        let kind = slot.data_points[1].attributes[0].value.as_ref().unwrap();
        assert_eq!(
            kind.value,
            Some(any_value::Value::StringValue("b".to_string()))
        );
    }

    #[test]
    fn test_gzip_roundtrip() {
        let body = b"otlp".repeat(100);
        let compressed = gzip(&body).unwrap();
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(compressed.as_slice()),
            &mut decoded,
        )
        .unwrap();
        assert_eq!(decoded, body);
    }
}
