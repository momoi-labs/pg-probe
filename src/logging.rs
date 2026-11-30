//! Structured logging configuration following the Momoi Labs logging standard.
//!
//! All `pg-probe` log output goes to `std::io::stderr` so `stdout` remains clean
//! for command output, interactive TUI rendering (`top`), and MCP stdio traffic.

use std::time::Duration;

use clap::ValueEnum;
use tracing::Subscriber;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

/// Logical service name emitted in `service.name` structured log fields.
pub const SERVICE_NAME: &str = "pg-probe";

/// Output format for `tracing` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    /// Flat OpenTelemetry-aligned NDJSON, one JSON object per line.
    Json,
    /// Single-line compact human-readable terminal output.
    Pretty,
}

impl LogFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Pretty => "pretty",
        }
    }
}

/// Resolves an [`EnvFilter`] from `RUST_LOG`, falling back to `default_directive`
/// when `RUST_LOG` is unset or invalid.
pub fn env_filter(default_directive: &str) -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_directive))
}

/// Builds a boxed `tracing` subscriber without mutating global state so callers
/// and tests can inject an in-memory writer or scope it with `with_default`.
pub fn make_subscriber<W>(
    format: LogFormat,
    filter: EnvFilter,
    writer: W,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    match format {
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .json()
                .flatten_event(true)
                .with_current_span(false)
                .with_span_list(false)
                .finish(),
        ),
        LogFormat::Pretty => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(true)
                .finish(),
        ),
    }
}

/// Installs the global subscriber on `std::io::stderr` with `RUST_LOG` or
/// `info` as the fallback level.
pub fn init_logging(format: LogFormat) {
    init_logging_with_default(format, "info");
}

/// Installs the global subscriber on `std::io::stderr` with `RUST_LOG` or
/// `default_filter` as the fallback directive.
pub fn init_logging_with_default(format: LogFormat, default_filter: &str) {
    let filter = env_filter(default_filter);
    let subscriber = make_subscriber(format, filter, std::io::stderr);
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Rounds an elapsed duration to milliseconds with 3 decimal places.
pub fn round_ms(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

/// W3C Trace Context (`traceparent` version `00`) identifiers for an HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub trace_flags: String,
}

impl TraceContext {
    /// Extracts a valid incoming `traceparent` or starts a new root trace,
    /// always generating a fresh non-zero `span_id`.
    pub fn from_header(raw: Option<&str>) -> Self {
        let span_id = generate_span_id();
        if let Some((trace_id, trace_flags)) = raw.and_then(parse_traceparent) {
            return Self {
                trace_id: trace_id.to_owned(),
                span_id,
                trace_flags: trace_flags.to_owned(),
            };
        }
        Self {
            trace_id: generate_trace_id(),
            span_id,
            trace_flags: "01".to_owned(),
        }
    }

    /// Formats the outgoing W3C `traceparent` header value.
    pub fn traceparent_header(&self) -> String {
        format!("00-{}-{}-{}", self.trace_id, self.span_id, self.trace_flags)
    }
}

/// Parses and strictly validates a W3C `traceparent` version `00` header,
/// returning `(trace_id, trace_flags)` when valid.
pub fn parse_traceparent(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if version != "00" {
        return None;
    }
    if trace_id.len() != 32 || !is_lower_hex(trace_id) || is_all_zeros(trace_id) {
        return None;
    }
    if parent_id.len() != 16 || !is_lower_hex(parent_id) || is_all_zeros(parent_id) {
        return None;
    }
    if flags.len() != 2 || !is_lower_hex(flags) {
        return None;
    }
    Some((trace_id, flags))
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_all_zeros(s: &str) -> bool {
    s.bytes().all(|b| b == b'0')
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn generate_trace_id() -> String {
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        if bytes.iter().any(|&b| b != 0) {
            return encode_hex(&bytes);
        }
    }
}

fn generate_span_id() -> String {
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        let span = &bytes[..8];
        if span.iter().any(|&b| b != 0) {
            return encode_hex(span);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use super::*;

    #[derive(Clone, Default)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl BufferWriter {
        fn contents(&self) -> String {
            let guard = self.0.lock().unwrap();
            String::from_utf8(guard.clone()).unwrap()
        }
    }

    struct LockedWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for LockedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for BufferWriter {
        type Writer = LockedWriter;

        fn make_writer(&'a self) -> Self::Writer {
            LockedWriter(Arc::clone(&self.0))
        }
    }

    #[test]
    fn json_subscriber_emits_flat_ndjson_without_fields_wrapper() {
        let buffer = BufferWriter::default();
        let subscriber = make_subscriber(LogFormat::Json, EnvFilter::new("info"), buffer.clone());

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("outer", request = 1);
            let _entered = span.enter();
            tracing::info!(
                service.name = SERVICE_NAME,
                source = "linux.uname",
                status = "collected",
                duration_ms = 1.428,
                "collector outcome",
            );
        });

        let output = buffer.contents();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "expected one NDJSON line, got: {output}");

        let parsed: Value = serde_json::from_str(lines[0]).expect("line must be valid JSON");
        assert!(parsed.get("timestamp").and_then(Value::as_str).is_some());
        assert_eq!(parsed["level"], "INFO");
        assert_eq!(parsed["message"], "collector outcome");
        assert_eq!(parsed["service.name"], SERVICE_NAME);
        assert_eq!(parsed["source"], "linux.uname");
        assert_eq!(parsed["status"], "collected");
        assert_eq!(parsed["duration_ms"], 1.428);
        assert!(parsed.get("target").and_then(Value::as_str).is_some());
        assert!(
            parsed.get("fields").is_none(),
            "event fields must be flattened, not wrapped in 'fields': {parsed}"
        );
        assert!(
            parsed.get("span").is_none() && parsed.get("spans").is_none(),
            "span wrappers must be omitted: {parsed}"
        );
    }

    #[test]
    fn pretty_subscriber_emits_compact_non_json_output() {
        let buffer = BufferWriter::default();
        let subscriber = make_subscriber(LogFormat::Pretty, EnvFilter::new("info"), buffer.clone());

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                service.name = SERVICE_NAME,
                source = "linux.uname",
                status = "collected",
                "collector outcome",
            );
        });

        let output = buffer.contents();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "pretty mode must be single-line: {output}");
        assert!(
            serde_json::from_str::<Value>(lines[0]).is_err(),
            "pretty output must not be JSON: {}",
            lines[0]
        );
        assert!(lines[0].contains("collector outcome"));
        assert!(lines[0].contains("linux.uname"));
        assert!(lines[0].contains("collected"));
    }

    #[test]
    fn parse_traceparent_accepts_valid_v00_header() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            parse_traceparent(valid),
            Some(("4bf92f3577b34da6a3ce929d0e0e4736", "01"))
        );
        assert_eq!(
            parse_traceparent(&format!("  {valid}  ")),
            Some(("4bf92f3577b34da6a3ce929d0e0e4736", "01"))
        );
    }

    #[test]
    fn parse_traceparent_rejects_invalid_headers() {
        let invalid_cases = [
            "",
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00F067AA0BA902B7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0A",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-1",
            "00-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-00f067aa0ba902b7-01",
        ];
        for case in invalid_cases {
            assert_eq!(
                parse_traceparent(case),
                None,
                "expected invalid traceparent to be rejected: {case:?}"
            );
        }
    }

    #[test]
    fn trace_context_propagates_valid_trace_and_mints_new_span() {
        let incoming_trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let incoming_parent = "00f067aa0ba902b7";
        let ctx =
            TraceContext::from_header(Some(&format!("00-{incoming_trace}-{incoming_parent}-00")));
        assert_eq!(ctx.trace_id, incoming_trace);
        assert_eq!(ctx.trace_flags, "00");
        assert_eq!(ctx.span_id.len(), 16);
        assert!(is_lower_hex(&ctx.span_id));
        assert!(!is_all_zeros(&ctx.span_id));
        assert_ne!(ctx.span_id, incoming_parent);
        assert!(parse_traceparent(&ctx.traceparent_header()).is_some());
    }

    #[test]
    fn trace_context_generates_fresh_ids_when_header_missing_or_invalid() {
        for raw in [None, Some("not-a-traceparent")] {
            let ctx = TraceContext::from_header(raw);
            assert_eq!(ctx.trace_id.len(), 32);
            assert!(is_lower_hex(&ctx.trace_id));
            assert!(!is_all_zeros(&ctx.trace_id));
            assert_eq!(ctx.span_id.len(), 16);
            assert!(is_lower_hex(&ctx.span_id));
            assert!(!is_all_zeros(&ctx.span_id));
            assert_eq!(ctx.trace_flags, "01");
            assert!(parse_traceparent(&ctx.traceparent_header()).is_some());
        }
    }

    #[test]
    fn round_ms_rounds_to_three_decimal_places() {
        assert_eq!(round_ms(Duration::from_nanos(1_428_400)), 1.428);
        assert_eq!(round_ms(Duration::from_nanos(1_428_600)), 1.429);
    }

    #[test]
    fn log_format_as_str_matches_cli_values() {
        assert_eq!(LogFormat::Json.as_str(), "json");
        assert_eq!(LogFormat::Pretty.as_str(), "pretty");
    }
}
