use std::process::{Command, Stdio};

use serde_json::Value;

#[test]
fn unknown_model_reports_an_error_before_launch_in_every_output_format() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let model = "unrecognized-model-test-value";

    for format in ["json", "stream-json", "text"] {
        let output = Command::new(env!("CARGO_BIN_EXE_deep-code"))
            .args(["-p", "check configuration", "--output-format", format])
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("DEEP_CODE_MODEL", model)
            .env_remove("DEEPSEEK_API_KEY")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{format}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("unknown model"), "{format}: {stderr}");
        assert!(!stderr.contains(model), "{format}: {stderr}");
        assert!(!workspace.path().join(".deep-code").exists(), "{format}");

        if format == "text" {
            assert!(output.stdout.is_empty());
            continue;
        }
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let report = if format == "stream-json" {
            assert_eq!(value["item"]["kind"], "print.result");
            assert_eq!(value["seq"], 1);
            &value["item"]["payload"]
        } else {
            &value
        };
        assert_eq!(report["status"], "error");
        assert_eq!(report["result"], "");
        assert!(report.get("session_id").is_none());
        let error = report["error"].as_str().unwrap();
        assert!(error.contains("unknown model"), "{format}: {error}");
        assert!(!error.contains(model), "{format}: {error}");
    }
}

#[test]
fn startup_failures_return_one_report_without_submitting_a_turn() {
    let home = tempfile::tempdir().unwrap();
    for (extra, expected, code) in [
        (vec!["inspect"], "DeepSeek API key", 1),
        (
            vec!["inspect", "--resume", "missing_session"],
            "cannot resume",
            1,
        ),
        (vec![], "nothing to run", 2),
    ] {
        for format in ["json", "stream-json", "text"] {
            let workspace = tempfile::tempdir().unwrap();
            let output = Command::new(env!("CARGO_BIN_EXE_deep-code"))
                .arg("-p")
                .args(&extra)
                .args(["--output-format", format])
                .current_dir(workspace.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env_remove("DEEP_CODE_MODEL")
                .env_remove("DEEPSEEK_API_KEY")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "{output:?}"
            );
            if format == "text" {
                assert!(output.stdout.is_empty());
                continue;
            }
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let report = if format == "stream-json" {
                assert_eq!(value["item"]["kind"], "print.result");
                assert_eq!(value["seq"], 1);
                &value["item"]["payload"]
            } else {
                &value
            };
            assert_eq!(report["status"], "error");
            assert!(report["error"].as_str().unwrap().contains(expected));
            assert!(report.get("session_id").is_none());
        }
    }
}

#[test]
fn timeout_includes_a_pipe_that_delivers_data_without_eof() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args([
            "-p",
            "inspect",
            "--timeout",
            "1",
            "--output-format",
            "stream-json",
        ])
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"partial input").unwrap();
    let limit = Instant::now() + Duration::from_secs(6);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= limit {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("headless process waited for EOF beyond its deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(124), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["item"]["kind"], "print.result");
    assert_eq!(value["item"]["payload"]["status"], "timeout");
    assert!(value["item"]["payload"]["duration_ms"].as_u64().unwrap() >= 950);
    assert!(!workspace.path().join(".deep-code").exists());
}

#[test]
fn an_unwritable_session_store_fails_before_contacting_the_provider() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = home.path().join(".deep-code");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[provider]\nbase_url = \"http://{}\"\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let state = workspace.path().join(".deep-code");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(state.join("sessions"), "occupied").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args(["-p", "inspect", "--output-format", "json", "--timeout", "5"])
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("DEEPSEEK_API_KEY", "local-test-key")
        .env("DEEP_CODE_MODEL", "deepseek-flash")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert_eq!(report["status"], "error");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("session persistence unavailable")
    );
    assert!(report.get("session_id").is_none());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_positional_prompt_waits_for_the_first_piped_byte() {
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // An offline startup error immediately after stdin is enough to tell
    // whether the CLI advanced to configuration before the producer was ready.
    let mut child = Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args([
            "-p",
            "inspect the data",
            "--output-format",
            "json",
            "--timeout",
            "10",
        ])
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("DEEP_CODE_MODEL", "unknown-test-model")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert!(child.try_wait().unwrap().is_none());
    child.stdin.take().unwrap().write_all(b"late data").unwrap();
    let output = child.wait_with_output().unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(report["error"].as_str().unwrap().contains("unknown model"));
}

#[cfg(unix)]
#[test]
fn stdin_read_errors_are_reported_before_running_the_positional_prompt() {
    let workspace = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args(["-p", "inspect", "--output-format", "json"])
        .current_dir(workspace.path())
        .env("DEEP_CODE_MODEL", "unknown-test-model")
        .stdin(std::fs::File::open(workspace.path()).unwrap())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("cannot read stdin")
    );
}

#[test]
fn flag_errors_use_the_selected_report_format_in_any_argument_order() {
    let workspace = tempfile::tempdir().unwrap();
    for (args, format, error) in [
        (
            vec!["--output-format", "json", "--timeout", "0"],
            "json",
            "Invalid --timeout",
        ),
        (
            vec!["-r", "--output-format", "stream-json"],
            "stream-json",
            "explicit session id",
        ),
        (
            vec!["--add-dir", "./missing-root", "--output-format", "json"],
            "json",
            "cannot be resolved",
        ),
        (
            vec!["--permission-mode", "--output-format", "json"],
            "json",
            "Missing value",
        ),
        (vec!["--bogus"], "text", "Unknown print argument"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_deep-code"))
            .arg("-p")
            .arg("inspect")
            .args(args)
            .current_dir(workspace.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(error));
        if format == "text" {
            assert!(output.stdout.is_empty());
        } else {
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let report = if format == "stream-json" {
                assert_eq!(value["item"]["kind"], "print.result");
                &value["item"]["payload"]
            } else {
                &value
            };
            assert_eq!(report["status"], "error");
            assert!(report["error"].as_str().unwrap().contains(error));
            assert!(report.get("session_id").is_none());
        }
    }
    assert!(!workspace.path().join(".deep-code").exists());
}
