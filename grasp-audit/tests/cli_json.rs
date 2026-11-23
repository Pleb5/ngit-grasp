use std::process::Command;

fn run_invalid_audit(args: &[&str]) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_grasp-audit"))
        .args(args)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1);
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn missing_required_argument_uses_audit_json_schema() {
    let report = run_invalid_audit(&["audit", "--json"]);

    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["outcome"], "error");
    assert_eq!(report["relay_url"], "");
    assert_eq!(report["specs"], serde_json::json!([]));
    assert!(report["error"]
        .as_str()
        .unwrap()
        .contains("MissingRequiredArgument"));
}

#[test]
fn unknown_argument_uses_audit_json_schema() {
    let report = run_invalid_audit(&[
        "audit",
        "--json",
        "--service",
        "wss://relay.example",
        "--unknown",
    ]);

    assert_eq!(report["outcome"], "error");
    assert_eq!(report["relay_url"], "wss://relay.example");
    assert!(report["error"]
        .as_str()
        .unwrap()
        .contains("UnknownArgument"));
}

#[test]
fn invalid_audit_spec_uses_audit_json_schema() {
    let report = run_invalid_audit(&[
        "audit",
        "--json",
        "--service",
        "wss://relay.example",
        "--spec",
        "not-an-audit",
    ]);

    assert_eq!(report["outcome"], "error");
    assert!(report["error"].as_str().unwrap().contains("InvalidValue"));
}

#[test]
fn invalid_mode_uses_audit_json_schema_without_connecting() {
    let report = run_invalid_audit(&[
        "audit",
        "--json",
        "--service",
        "wss://relay.example",
        "--mode",
        "invalid",
    ]);

    assert_eq!(report["outcome"], "error");
    assert_eq!(report["relay_url"], "wss://relay.example");
    assert!(report["error"].as_str().unwrap().contains("Invalid mode"));
}

#[test]
fn both_commands_enforce_network_policy_before_connecting() {
    for (service, local) in [("http://127.0.0.1:9", false), ("https://192.168.1.1", true)] {
        for command in ["probe", "audit"] {
            let mut cli = Command::new(env!("CARGO_BIN_EXE_grasp-audit"));
            cli.args([command, "--service", service, "--json"]);
            if local {
                cli.arg("--local");
            }
            let result = cli.output().unwrap();
            assert!(!result.status.success());
            let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            let error = if command == "probe" {
                assert_eq!(report["checks"][0]["name"], "prepare");
                &report["checks"][0]["error"]
            } else {
                assert_eq!(report["outcome"], "error");
                &report["error"]
            };
            assert!(error.as_str().unwrap().contains("--local"), "{report}");
        }
    }
}

#[test]
fn connection_failure_releases_the_audit_git_home() {
    let scratch = tempfile::tempdir().unwrap();
    // Retain the listener so this address cannot be reused. Without a
    // WebSocket handshake, the audit client must hit its connection deadline.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let service = format!("ws://{}", listener.local_addr().unwrap());
    let result = Command::new(env!("CARGO_BIN_EXE_grasp-audit"))
        .args([
            "audit",
            "--json",
            "--local",
            "--spec",
            "nip11",
            "--service",
            &service,
        ])
        .env("TMPDIR", scratch.path())
        .env_remove("GRASP_AUDIT_NSEC")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(report["error"].as_str().unwrap().contains("connect"));
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
}
