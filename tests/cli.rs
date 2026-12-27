use std::process::{Command, Stdio};

#[test]
fn no_room_specified() {
    let output = Command::new(env!("CARGO_BIN_EXE_pokem"))
        .arg("--config")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/empty-config.yaml"
        ))
        .stdin(Stdio::null())
        .output()
        .expect("run pokem");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, b"Error: No room specified\n");
}

const SENTINEL: &str = "synthetic-config-secret";

async fn expect_startup_error(config: &[u8], daemon: bool, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, config).unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_pokem"));
    cmd.arg("--config")
        .arg(&path)
        .current_dir(dir.path())
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if daemon {
        cmd.arg("--daemon");
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output())
        .await
        .expect("Pokem exited within timeout")
        .expect("run pokem");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains(expected), "{stderr}");
    for stream in [stdout, stderr] {
        for unexpected in [SENTINEL, "panicked", "Listening for HTTP pokes"] {
            assert!(!stream.contains(unexpected), "{stream}");
        }
    }
    assert!(!dir.path().join("matrix-state").exists());
}

#[tokio::test]
async fn malformed_yaml_is_reported_without_config_values() {
    // A non-numeric port is invalid YAML for this schema; serde's diagnostic
    // includes the offending value, so this exercises diagnostic sanitization.
    let config = format!("daemon:\n  port: {SENTINEL}\n");
    expect_startup_error(config.as_bytes(), false, "Invalid YAML configuration in ").await;
}

#[tokio::test]
async fn non_utf8_config_is_reported_as_a_read_error() {
    expect_startup_error(b"\xff", false, "Could not read configuration file ").await;
}

#[tokio::test]
async fn daemon_rejects_missing_matrix() {
    // An unparseable address also prevents the unfixed binary from binding.
    // Matrix is required regardless of the address, and should be checked first.
    expect_startup_error(
        b"daemon:\n  addr: not-an-ip\n",
        true,
        "Daemon mode requires a `matrix` section",
    )
    .await;
}

#[tokio::test]
async fn daemon_rejects_invalid_ip_without_logging_its_value() {
    let config = format!(
        "matrix:\n  homeserver_url: https://matrix.invalid\n  username: fixture\n  state_dir: matrix-state\ndaemon:\n  addr: {SENTINEL}\n"
    );
    expect_startup_error(
        config.as_bytes(),
        true,
        "`daemon.addr` must be an IPv4 or IPv6 address",
    )
    .await;
}
