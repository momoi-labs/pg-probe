use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin_cmd;
use flate2::write::GzEncoder;
use flate2::Compression;
use predicates::prelude::*;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::tempdir;
use uuid::Uuid;

struct Server(Child);

// The managed test environment permits one local listening socket at a time.
static SERVER_TEST_LOCK: Mutex<()> = Mutex::new(());
static NEXT_PORT_OFFSET: AtomicU16 = AtomicU16::new(0);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn available_port() -> u16 {
    let base = 40_000 + (std::process::id() % 20_000) as u16;
    base + NEXT_PORT_OFFSET.fetch_add(1, Ordering::Relaxed)
}

fn seed_artifact(directory: &std::path::Path) -> String {
    let sqlite = directory.join("analyze-test.sqlite");
    let connection = Connection::open(&sqlite).unwrap();
    connection
        .execute_batch(include_str!("../schema/migrations/V1__initial_schema.sql"))
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO snapshot VALUES (
            'test-snapshot', 1, 'pg-probe', 'test',
            '2026-08-19T12:00:00Z', '2026-08-19T12:00:01Z', 'complete'
         );
         INSERT INTO linux_identity (
            snapshot_id, hostname, kernel_sysname, kernel_release, kernel_machine
         ) VALUES ('test-snapshot', 'test-host', 'Linux', '6.12.0', 'x86_64');
         INSERT INTO sample VALUES ('test-snapshot', 1, '2026-08-19T12:00:00Z');
         INSERT INTO sample VALUES ('test-snapshot', 2, '2026-08-19T12:00:10Z');
         INSERT INTO linux_memory VALUES
            ('test-snapshot', 1, '2026-08-19T12:00:00Z', 'MemFree', 1024, 'bytes'),
            ('test-snapshot', 2, '2026-08-19T12:00:10Z', 'MemFree', 2048, 'bytes');
         INSERT INTO collector_outcome VALUES (
            'test-snapshot', 'linux.identity', 0,
            '2026-08-19T12:00:00Z', '2026-08-19T12:00:01Z', 'collected',
            NULL, NULL, '2026-08-19T12:00:00Z', 'pg-probe', 'test'
         );",
        )
        .unwrap();
    drop(connection);

    let file_name = "analyze-test.sqlite.gz";
    let output = fs::File::create(directory.join(file_name)).unwrap();
    let mut encoder = GzEncoder::new(output, Compression::default());
    encoder.write_all(&fs::read(&sqlite).unwrap()).unwrap();
    encoder.finish().unwrap();
    fs::remove_file(sqlite).unwrap();
    file_name.to_owned()
}

fn start_server(directory: &std::path::Path) -> (Server, u16) {
    let port = available_port();
    let child = Command::new(env!("CARGO_BIN_EXE_pg-probe"))
        .arg("analyze")
        .arg("--data-directory")
        .arg(directory)
        .arg("--port")
        .arg(port.to_string())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "analyze server did not become ready"
        );
        thread::sleep(Duration::from_millis(25));
    }
    (Server(child), port)
}

fn get(port: u16, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, body.to_owned())
}

#[test]
fn analyze_serves_schema_listing_detail_rows_and_console() {
    let _server_test = SERVER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = tempdir().unwrap();
    let file_name = seed_artifact(directory.path());
    let (_server, port) = start_server(directory.path());

    let (status, body) = get(port, "/api/schema");
    assert_eq!(status, 200);
    let schema: Value = serde_json::from_str(&body).unwrap();
    assert!(schema["tables"]
        .as_array()
        .unwrap()
        .iter()
        .any(|table| table["name"] == "snapshot"));

    let (status, body) = get(port, "/api/snapshots");
    assert_eq!(status, 200);
    let listing: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listing["snapshots"][0]["snapshot_id"], "test-snapshot");
    assert_eq!(listing["snapshots"][0]["hostname"], "test-host");

    let (status, body) = get(port, &format!("/api/snapshots/{file_name}"));
    assert_eq!(status, 200);
    let detail: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(detail["snapshot"]["status"], "complete");
    assert_eq!(detail["collector_outcomes"][0]["source"], "linux.identity");

    let (status, body) = get(
        port,
        &format!("/api/snapshots/{file_name}/tables/linux_identity"),
    );
    assert_eq!(status, 200);
    let rows: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rows["rows"][0]["hostname"], "test-host");
    assert!(rows["columns"]
        .as_array()
        .unwrap()
        .iter()
        .any(|column| column["name"] == "hostname"));

    let (status, body) = get(port, &format!("/api/snapshots/{file_name}/samples"));
    assert_eq!(status, 200);
    let samples: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(samples["samples"].as_array().unwrap().len(), 2);
    assert_eq!(
        samples["samples"][1]["taken_at_utc"],
        "2026-08-19T12:00:10Z"
    );

    let (status, body) = get(
        port,
        &format!("/api/snapshots/{file_name}/tables/linux_memory?sample_id=2"),
    );
    assert_eq!(status, 200);
    let rows: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rows["rows"].as_array().unwrap().len(), 1);
    assert_eq!(rows["rows"][0]["value_bytes"], 2048);
    assert_eq!(rows["truncated"], false);

    let (status, _) = get(
        port,
        &format!("/api/snapshots/{file_name}/tables/linux_memory?bogus=1"),
    );
    assert_eq!(status, 400, "a filter on an unknown column is rejected");

    // The built console or, without web/dist, the page that says how to
    // build it. A client-side route gets the same page.
    for path in ["/console/", "/console/test-snapshot/queries"] {
        let (status, body) = get(port, path);
        assert_eq!(status, 200, "{path}");
        assert!(body.contains("pg-probe"), "{path}");
    }
}

#[test]
fn analyze_returns_not_found_for_unknown_snapshot_and_table() {
    let _server_test = SERVER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = tempdir().unwrap();
    let file_name = seed_artifact(directory.path());
    let (_server, port) = start_server(directory.path());

    assert_eq!(get(port, "/api/snapshots/bogus").0, 404);
    assert_eq!(
        get(port, &format!("/api/snapshots/{file_name}/tables/bogus")).0,
        404
    );
}

#[test]
fn capture_is_explicit_and_bare_invocation_shows_help_as_an_error() {
    cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--domain"));

    cargo_bin_cmd!("pg-probe")
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("Usage:"))
        .stderr(predicate::str::contains("capture"))
        .stderr(predicate::str::contains("analyze"));
}

fn start_server_piped(
    directory: &std::path::Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> (Child, u16) {
    let port = available_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-probe"));
    cmd.arg("analyze")
        .arg("--data-directory")
        .arg(directory)
        .arg("--port")
        .arg(port.to_string())
        .args(extra_args)
        .env_remove("RUST_LOG")
        .env_remove("PG_PROBE_LOG_FORMAT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "analyze server did not become ready"
        );
        thread::sleep(Duration::from_millis(25));
    }
    (child, port)
}

fn get_with_headers(
    port: u16,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, headers.to_owned(), body.to_owned())
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    let lower = name.to_ascii_lowercase();
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim().to_ascii_lowercase() == lower).then(|| v.trim())
    })
}

fn stop_and_collect(mut child: Child) -> (String, String) {
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn analyze_defaults_to_flat_json_and_propagates_w3c_traceparent() {
    let _server_test = SERVER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = tempdir().unwrap();
    let _ = seed_artifact(directory.path());
    let (child, port) = start_server_piped(directory.path(), &[], &[]);

    let incoming_trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let incoming_parent = "00f067aa0ba902b7";
    let incoming_tp = format!("00-{incoming_trace}-{incoming_parent}-01");

    let (status, headers, body) = get_with_headers(
        port,
        "/api/snapshots?secret_token=do-not-log",
        &[("traceparent", &incoming_tp)],
    );
    assert_eq!(status, 200);
    let echoed_tp = header_value(&headers, "traceparent").expect("traceparent header missing");
    let echoed_req_id =
        header_value(&headers, "x-request-id").expect("x-request-id header missing");
    assert!(Uuid::parse_str(echoed_req_id).is_ok());

    let tp_parts: Vec<&str> = echoed_tp.split('-').collect();
    assert_eq!(tp_parts.len(), 4);
    assert_eq!(tp_parts[0], "00");
    assert_eq!(tp_parts[1], incoming_trace);
    assert_ne!(tp_parts[2], incoming_parent);
    assert_eq!(tp_parts[2].len(), 16);
    assert_eq!(tp_parts[3], "01");
    let expected_span_id = tp_parts[2].to_owned();

    let (status_404, headers_404, _) = get_with_headers(port, "/api/snapshots/bogus", &[]);
    assert_eq!(status_404, 404);
    let generated_tp =
        header_value(&headers_404, "traceparent").expect("generated traceparent missing");
    assert!(pg_probe::logging::parse_traceparent(generated_tp).is_some());
    assert!(header_value(&headers_404, "x-request-id")
        .and_then(|v| Uuid::parse_str(v).ok())
        .is_some());

    let (stdout, stderr) = stop_and_collect(child);
    assert!(stdout.is_empty(), "stdout must stay empty, got: {stdout}");
    assert!(
        !stderr.contains("secret_token") && !stderr.contains("do-not-log"),
        "query strings must never be logged: {stderr}"
    );

    let entries: Vec<Value> = stderr
        .lines()
        .map(|line| {
            let value: Value =
                serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON {line}: {e}"));
            assert!(
                value.get("fields").is_none(),
                "fields must be flattened: {value}"
            );
            value
        })
        .collect();

    assert!(
        entries
            .iter()
            .any(|e| e["message"] == "review console listening" && e["service.name"] == "pg-probe"),
        "expected startup log in {stderr}"
    );

    let ok_entry = entries
        .iter()
        .find(|e| e["message"] == "http request completed" && e["url.path"] == "/api/snapshots")
        .unwrap_or_else(|| panic!("expected 200 request log in {stderr}"));
    assert_eq!(ok_entry["level"], "INFO");
    assert_eq!(ok_entry["service.name"], "pg-probe");
    assert_eq!(ok_entry["trace_id"], incoming_trace);
    assert_eq!(ok_entry["span_id"], expected_span_id);
    assert_eq!(ok_entry["http.request.method"], "GET");
    assert_eq!(ok_entry["http.response.status_code"], 200);
    assert_eq!(ok_entry["http.response.body.size"], body.len() as u64);
    assert!(ok_entry["duration_ms"].is_number());

    let not_found_entry = entries
        .iter()
        .find(|e| {
            e["message"] == "http request completed" && e["url.path"] == "/api/snapshots/bogus"
        })
        .unwrap_or_else(|| panic!("expected 404 request log in {stderr}"));
    assert_eq!(not_found_entry["level"], "WARN");
    assert_eq!(not_found_entry["http.response.status_code"], 404);
}

#[test]
fn analyze_supports_pretty_log_format_via_flag_and_env() {
    let _server_test = SERVER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = tempdir().unwrap();
    let _ = seed_artifact(directory.path());

    for (args, env) in [
        (&["--log-format=pretty"][..], &[][..]),
        (&[][..], &[("PG_PROBE_LOG_FORMAT", "pretty")][..]),
    ] {
        let (child, port) = start_server_piped(directory.path(), args, env);
        let (status, _, _) = get_with_headers(port, "/api/schema", &[]);
        assert_eq!(status, 200);
        let (stdout, stderr) = stop_and_collect(child);
        assert!(stdout.is_empty(), "stdout must stay empty, got: {stdout}");
        assert!(
            stderr.contains("review console listening"),
            "missing startup line: {stderr}"
        );
        assert!(
            stderr.contains("http request completed"),
            "missing request line: {stderr}"
        );
        for line in stderr.lines() {
            assert!(
                serde_json::from_str::<Value>(line).is_err(),
                "pretty log line must not be JSON: {line}"
            );
        }
    }
}
