use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;

use assert_cmd::cargo::cargo_bin_cmd;
use flate2::read::GzDecoder;
use predicates::prelude::*;
use rusqlite::Connection;
use tempfile::tempdir;

fn sole_gzip(dir: &std::path::Path) -> std::path::PathBuf {
    let gz_files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "gz"))
        .collect();
    assert_eq!(
        gz_files.len(),
        1,
        "expected exactly one .gz file in {:?}",
        dir
    );
    gz_files[0].clone()
}

fn assert_mode_0600(path: &std::path::Path) {
    let mode = fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "file {} has mode {:o}, expected 0600",
        path.display(),
        mode & 0o777
    );
}

#[test]
fn help_flag_prints_usage() {
    cargo_bin_cmd!("pg-probe")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("capture"))
        .stdout(predicate::str::contains("analyze"));
}

#[test]
fn version_flag_prints_version() {
    cargo_bin_cmd!("pg-probe")
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("pg-probe"));
}

#[test]
fn data_directory_short_flag_is_uppercase_d() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("-D")
        .arg(directory.path())
        .args(["--domain", "linux"])
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    assert!(sole_gzip(directory.path()).is_file());
}

#[test]
fn lowercase_d_is_dbname_not_data_directory() {
    let directory = tempdir().unwrap();
    let missing = directory.path().join("definitely-not-a-data-directory");

    // `-d` is the database name (psql semantics), not the data directory.
    // With `--domain linux` PostgreSQL is never contacted, so a bogus
    // database name is harmless and the run still succeeds. If `-d` were
    // still the data directory, this run would exit 2.
    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .args(["--domain", "linux"])
        .arg("-d")
        .arg(&missing)
        .arg("-D")
        .arg(directory.path())
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    assert!(sole_gzip(directory.path()).is_file());
}

#[test]
fn database_long_option_is_removed() {
    let directory = tempdir().unwrap();

    cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--database")
        .arg("postgres")
        .arg("-D")
        .arg(directory.path())
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("unexpected argument"));
}

#[test]
fn a_successful_run_publishes_a_valid_gzip_artifact() {
    let directory = tempdir().unwrap();
    let canary = "postgres://private-user:private-password@example.test/database";

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .env("PGPASSWORD", canary)
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );
    output.stderr(predicate::str::contains(canary).not());

    let artifact = sole_gzip(directory.path());
    assert_mode_0600(&artifact);

    let partials: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".sqlite.partial"))
        })
        .collect();
    assert!(partials.is_empty(), "partial files remain after success");

    let mut decoder = GzDecoder::new(fs::File::open(&artifact).unwrap());
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).unwrap();
    assert!(!bytes.windows(canary.len()).any(|w| w == canary.as_bytes()));

    let sqlite_path = directory.path().join("decompressed.sqlite");
    fs::write(&sqlite_path, bytes).unwrap();
    let conn =
        Connection::open_with_flags(&sqlite_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        4
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM sample", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1,
        "a default run writes exactly one sample"
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM refinery_schema_history", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        1
    );
    let hostname: String = conn
        .query_row("SELECT hostname FROM linux_identity", [], |row| row.get(0))
        .unwrap();
    assert!(!hostname.is_empty());
}

#[test]
fn stdout_is_empty_and_artifact_path_is_logged() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--verbose")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    assert!(stdout.is_empty(), "stdout should be empty, got: {stdout}");
    assert!(
        stderr.contains(".sqlite.gz"),
        "the artifact path should appear on stderr, got stderr: {stderr}"
    );
}

#[test]
fn missing_data_directory_is_created_private() {
    let directory = tempdir().unwrap();
    let missing = directory.path().join("new").join("artifacts");

    cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .args(["--domain", "linux"])
        .arg("--data-directory")
        .arg(&missing)
        .assert()
        .success();

    let mode = fs::metadata(&missing).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(sole_gzip(&missing).is_file());
}

#[test]
fn data_directory_that_is_a_file_exits_2() {
    let directory = tempdir().unwrap();
    let file = directory.path().join("a-file");
    fs::write(&file, b"").unwrap();

    cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(&file)
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("data directory does not exist"));
}

#[test]
fn invalid_domain_exits_2() {
    let directory = tempdir().unwrap();

    cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .args(["--domain", "bogus"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("invalid --domain"));
}

#[test]
fn domain_linux_only_does_not_initialize_postgresql() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .args(["--domain", "linux"])
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let artifact = sole_gzip(directory.path());
    let mut decoder = GzDecoder::new(fs::File::open(&artifact).unwrap());
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).unwrap();
    let sqlite_path = directory.path().join("decompressed.sqlite");
    fs::write(&sqlite_path, bytes).unwrap();
    let conn =
        Connection::open_with_flags(&sqlite_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();

    let hostname: String = conn
        .query_row("SELECT hostname FROM linux_identity", [], |row| row.get(0))
        .unwrap();
    assert!(!hostname.is_empty());

    let count: i64 = conn
        .query_row("SELECT count(*) FROM collector_outcome", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(count > 0, "expected at least one collector outcome");
}

#[test]
fn domain_postgresql_only_does_not_initialize_linux() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .args(["--domain", "postgresql"])
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let artifact = sole_gzip(directory.path());
    let mut decoder = GzDecoder::new(fs::File::open(&artifact).unwrap());
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).unwrap();
    let sqlite_path = directory.path().join("decompressed.sqlite");
    fs::write(&sqlite_path, bytes).unwrap();
    let conn =
        Connection::open_with_flags(&sqlite_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();

    let count: i64 = conn
        .query_row("SELECT count(*) FROM linux_identity", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        count, 0,
        "linux_identity should be empty for postgresql-only"
    );

    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM collector_outcome WHERE source LIKE 'linux%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "no Linux collector outcomes expected for postgresql-only"
    );
}

#[test]
fn quiet_suppresses_stderr_warnings() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--quiet")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.is_empty(),
        "stderr should be empty with --quiet, got: {stderr}"
    );
}

#[test]
fn verbose_emits_colored_per_collector_progress_on_stderr() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--verbose")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    assert!(stdout.is_empty(), "stdout should be empty, got: {stdout}");
    assert!(
        stderr.contains("linux.uname"),
        "expected per-collector progress for linux.uname, got stderr: {stderr}"
    );
    assert!(
        stderr.contains("collected"),
        "expected a collected status line, got stderr: {stderr}"
    );
    assert!(
        stderr.contains("\u{1b}[32m"),
        "expected green ANSI status under --verbose even when piped, got stderr: {stderr}"
    );
}

#[test]
fn default_run_emits_no_per_collector_progress() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .assert();

    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    assert!(
        !stderr.contains("linux.uname"),
        "default run must not emit per-collector progress, got stderr: {stderr}"
    );
    assert!(
        !stderr.contains("\u{1b}[32m"),
        "default run must not emit ANSI colors, got stderr: {stderr}"
    );
}

#[test]
fn default_run_off_a_terminal_appends_a_progress_summary() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--domain")
        .arg("linux")
        .assert();

    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    assert!(
        stderr.contains("capture started"),
        "expected a start line, got stderr: {stderr}"
    );
    assert!(
        stderr.contains("snapshot collected="),
        "expected the snapshot counts, got stderr: {stderr}"
    );
    assert!(
        stderr.contains("capture finished"),
        "expected a finish line, got stderr: {stderr}"
    );
}

#[test]
fn verbose_reports_error_code_for_failed_collector() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--domain")
        .arg("postgresql")
        .arg("--dbname")
        .arg("host=127.0.0.1 port=1 user=postgres dbname=postgres connect_timeout=1")
        .arg("--verbose")
        .assert();

    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    assert!(
        stderr.contains("postgres.connection"),
        "expected a postgres.connection outcome, got stderr: {stderr}"
    );
    assert!(
        stderr.contains("connection_failed"),
        "expected the failure reason to be surfaced, got stderr: {stderr}"
    );
}

#[test]
fn cleanup_deletes_listed_partials_after_yes_and_captures() {
    let directory = tempdir().unwrap();
    let partial = directory
        .path()
        .join("oldhost-2026-01-01-00h00m00s.sqlite.partial");
    fs::write(&partial, b"pre-existing partial data").unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .arg("--domain")
        .arg("linux")
        .arg("--cleanup")
        .write_stdin("y\n")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected a capture, got exit {code}"
    );
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("oldhost-2026-01-01-00h00m00s.sqlite.partial"));
    assert!(stderr.contains("[y/N]"));
    assert!(!partial.exists());
    sole_gzip(directory.path());
}

#[test]
fn cleanup_aborts_without_deleting_unless_the_answer_is_yes() {
    let directory = tempdir().unwrap();
    let partial = directory
        .path()
        .join("oldhost-2026-01-01-00h00m00s.sqlite.partial");
    fs::write(&partial, b"pre-existing partial data").unwrap();

    for answer in ["n\n", ""] {
        cargo_bin_cmd!("pg-probe")
            .arg("capture")
            .arg("--data-directory")
            .arg(directory.path())
            .arg("--cleanup")
            .write_stdin(answer)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("no files were deleted"));
    }

    assert_eq!(fs::read(&partial).unwrap(), b"pre-existing partial data");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn existing_partial_files_are_warned_about_and_left_untouched() {
    let directory = tempdir().unwrap();
    let partial = directory
        .path()
        .join("oldhost-2026-01-01-00h00m00s.sqlite.partial");
    fs::write(&partial, b"pre-existing partial data").unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("existing .sqlite.partial"));
    assert!(stderr.contains("--cleanup"));

    assert_eq!(fs::read(&partial).unwrap(), b"pre-existing partial data");
}

#[test]
fn filename_uses_sanitized_hostname_and_utc_timestamp() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .arg("capture")
        .arg("--data-directory")
        .arg(directory.path())
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(
        code == 0 || code == 1,
        "expected exit 0 (complete) or 1 (partial), got {code}"
    );

    let artifact = sole_gzip(directory.path());
    let name = artifact.file_name().unwrap().to_string_lossy().to_string();
    assert!(name.ends_with(".sqlite.gz"));
    let stem = name.strip_suffix(".sqlite.gz").unwrap();
    assert!(
        regex_like_matches(stem),
        "filename stem '{stem}' does not match expected pattern"
    );
}

#[test]
fn filename_matcher_accepts_hostname_ending_in_digits() {
    assert!(regex_like_matches("runnervma9114-2026-08-13-03h40m20s"));
}

fn regex_like_matches(s: &str) -> bool {
    let ts_start = find_timestamp_start(s);
    if ts_start.is_none() {
        return false;
    }
    let ts_start = ts_start.unwrap();
    if ts_start + 20 > s.len() {
        return false;
    }
    let ts = &s[ts_start..ts_start + 20];
    let valid = ts.len() == 20
        && ts[0..4].chars().all(|c| c.is_ascii_digit())
        && &ts[4..5] == "-"
        && ts[5..7].chars().all(|c| c.is_ascii_digit())
        && &ts[7..8] == "-"
        && ts[8..10].chars().all(|c| c.is_ascii_digit())
        && &ts[10..11] == "-"
        && ts[11..13].chars().all(|c| c.is_ascii_digit())
        && &ts[13..14] == "h"
        && ts[14..16].chars().all(|c| c.is_ascii_digit())
        && &ts[16..17] == "m"
        && ts[17..19].chars().all(|c| c.is_ascii_digit())
        && &ts[19..20] == "s";
    if !valid {
        return false;
    }
    let hostname = &s[..ts_start];
    if hostname.is_empty() {
        return false;
    }
    let hostname = hostname.strip_suffix('-').unwrap_or(hostname);
    if hostname.is_empty() {
        return false;
    }
    hostname
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !hostname.starts_with('-')
        && !hostname.ends_with('-')
}

fn find_timestamp_start(s: &str) -> Option<usize> {
    s.len().checked_sub(20)
}

#[test]
fn a_sampling_session_writes_one_sample_per_interval() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .args([
            "capture",
            "--domain",
            "linux",
            "--duration",
            "2s",
            "--interval",
            "1s",
        ])
        .arg("--data-directory")
        .arg(directory.path())
        .assert();
    let code = output.get_output().status.code().unwrap();
    assert!(code == 0 || code == 1, "unexpected exit {code}");

    let mut decoder = GzDecoder::new(fs::File::open(sole_gzip(directory.path())).unwrap());
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).unwrap();
    let sqlite_path = directory.path().join("decompressed.sqlite");
    fs::write(&sqlite_path, bytes).unwrap();
    let conn = Connection::open(&sqlite_path).unwrap();
    let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();

    assert_eq!(
        count("SELECT count(*) FROM sample"),
        3,
        "samples at 0s, 1s and 2s"
    );
    assert_eq!(count("SELECT count(*) FROM linux_scheduler"), 3);
    assert_eq!(
        count("SELECT count(DISTINCT sample_id) FROM linux_cpu_time"),
        3
    );
    assert_eq!(
        count("SELECT count(*) FROM linux_identity"),
        1,
        "invariant observations are read once"
    );
}

#[test]
fn interval_without_duration_is_a_usage_error() {
    let directory = tempdir().unwrap();
    cargo_bin_cmd!("pg-probe")
        .args(["capture", "--interval", "5s", "--data-directory"])
        .arg(directory.path())
        .assert()
        .code(2);
}

#[test]
fn capture_log_format_json_emits_flat_ndjson_on_stderr() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .args(["capture", "--domain", "linux", "--log-format=json"])
        .arg("--data-directory")
        .arg(directory.path())
        .env_remove("RUST_LOG")
        .env_remove("PG_PROBE_LOG_FORMAT")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(code == 0 || code == 1, "unexpected exit {code}");

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stdout.is_empty(), "stdout must be empty, got: {stdout}");

    let lines: Vec<&str> = stderr.lines().collect();
    assert!(!lines.is_empty(), "expected NDJSON lines on stderr");

    let mut saw_outcome = false;
    let mut saw_published = false;
    for line in &lines {
        let parsed: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON line {line}: {e}"));
        assert!(parsed.get("timestamp").and_then(|v| v.as_str()).is_some());
        assert!(parsed.get("level").and_then(|v| v.as_str()).is_some());
        assert!(parsed.get("target").and_then(|v| v.as_str()).is_some());
        assert!(parsed.get("message").and_then(|v| v.as_str()).is_some());
        assert!(
            parsed.get("fields").is_none(),
            "fields must be flattened: {parsed}"
        );
        if parsed["message"] == "collector outcome" && parsed["source"] == "linux.uname" {
            saw_outcome = true;
        }
        if parsed["message"] == "complete snapshot published"
            || parsed["message"] == "partial snapshot published (one or more sources failed)"
        {
            assert!(parsed["artifact"]
                .as_str()
                .is_some_and(|p| p.ends_with(".sqlite.gz")));
            saw_published = true;
        }
    }
    assert!(
        saw_outcome,
        "expected linux.uname collector outcome in stderr:\n{stderr}"
    );
    assert!(
        saw_published,
        "expected snapshot published event in stderr:\n{stderr}"
    );
}

#[test]
fn capture_env_var_pg_probe_log_format_json_emits_ndjson() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .args(["capture", "--domain", "linux"])
        .arg("--data-directory")
        .arg(directory.path())
        .env_remove("RUST_LOG")
        .env("PG_PROBE_LOG_FORMAT", "json")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(code == 0 || code == 1, "unexpected exit {code}");

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stdout.is_empty(), "stdout must be empty, got: {stdout}");
    assert!(
        !stderr.trim().is_empty(),
        "expected NDJSON output on stderr"
    );

    for line in stderr.lines() {
        let parsed: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON line {line}: {e}"));
        assert!(parsed.get("fields").is_none());
    }
}

#[test]
fn capture_log_format_json_with_quiet_suppresses_info_logs() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .args([
            "capture",
            "--domain",
            "linux",
            "--log-format=json",
            "--quiet",
        ])
        .arg("--data-directory")
        .arg(directory.path())
        .env_remove("RUST_LOG")
        .env_remove("PG_PROBE_LOG_FORMAT")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(code == 0 || code == 1, "unexpected exit {code}");

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stdout.is_empty(), "stdout must be empty, got: {stdout}");
    assert!(
        stderr.is_empty(),
        "stderr should be empty with --log-format=json --quiet, got: {stderr}"
    );
}

#[test]
fn capture_log_format_pretty_emits_non_json_compact_logs() {
    let directory = tempdir().unwrap();

    let output = cargo_bin_cmd!("pg-probe")
        .args(["capture", "--domain", "linux", "--log-format=pretty"])
        .arg("--data-directory")
        .arg(directory.path())
        .env_remove("RUST_LOG")
        .env_remove("PG_PROBE_LOG_FORMAT")
        .assert();

    let code = output.get_output().status.code().unwrap();
    assert!(code == 0 || code == 1, "unexpected exit {code}");

    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stdout.is_empty(), "stdout must be empty, got: {stdout}");
    assert!(stderr.contains("linux.uname"), "got stderr: {stderr}");
    assert!(stderr.contains("collector outcome"), "got stderr: {stderr}");
    for line in stderr.lines() {
        assert!(
            serde_json::from_str::<serde_json::Value>(line).is_err(),
            "pretty log line must not be JSON: {line}"
        );
    }
}
