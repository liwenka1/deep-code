use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, http::header, routing::post};
use serde_json::{Value, json};

fn patch(id: &str, line: &str) -> Value {
    json!({"index":0,"id":id,"type":"function","function":{
        "name":"apply_patch","arguments":json!({"path":"count.txt","old":"END","new":format!("{line}\nEND")}).to_string()
    }})
}

async fn model(
    State(requests): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let mut requests = requests.lock().unwrap();
    requests.push(body);
    let (delta, reason) = match requests.len() {
        1 => (
            json!({"tool_calls":[patch("executed", "tick")]}),
            "tool_calls",
        ),
        2 => (
            json!({"content":"partial report","tool_calls":[patch("discarded", "duplicate")]}),
            "length",
        ),
        3 => (json!({"content":"resumed"}), "stop"),
        4 => (json!({"reasoning_content":"thinking only"}), "stop"),
        _ => panic!("unexpected request"),
    };
    let reply = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    let usage = json!({"choices":[],"usage":{"completion_tokens":8,"prompt_cache_hit_tokens":10}});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {reply}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
    )
}

fn run(home: &Path, workspace: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args(args)
        .args([
            "--output-format",
            "json",
            "--permission-mode",
            "accept_edits",
            "--timeout",
            "15",
        ])
        .current_dir(workspace)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("DEEPSEEK_API_KEY", "local-test-key")
        .env("DEEP_CODE_MODEL", "deepseek-flash")
        .env_remove("DEEP_CODE_DISABLE_TOOLS")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_resumes_preserve_a_single_edit_and_report_each_turns_own_answer() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/chat/completions", post(model))
        .with_state(requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".deep-code");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!("[provider]\nbase_url = \"http://{addr}\"\n"),
    )
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("count.txt");
    std::fs::write(&marker, "END\n").unwrap();

    let first = run(home.path(), workspace.path(), &["-p", "apply the edit"]);
    let report: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first.status.code(), Some(1), "{report}");
    assert_eq!(report["status"], "incomplete", "{report}");
    assert!(report["error"].as_str().unwrap().contains("length"));
    assert_eq!(report["usage"]["completion_tokens"], 8);
    assert_eq!(report["result"], "");
    assert_eq!(report["denied_approvals"], 0);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "tick\nEND\n");
    assert_eq!(requests.lock().unwrap().len(), 2);
    let id = report["session_id"].as_str().unwrap();
    let saved = workspace
        .path()
        .join(".deep-code/sessions")
        .join(format!("{id}.json"));
    let record: deep_code_agent::SessionRecord =
        serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
    assert!(
        record.entries.iter().all(|e| e.unsent.is_none()),
        "accepted draft was marked for /retry"
    );
    assert_eq!(record.session_cache_hit_tokens, 20);
    assert!(
        record
            .turns
            .last()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("length")
    );

    let second = run(
        home.path(),
        workspace.path(),
        &["-c", "-p", "check the prior edit"],
    );
    let resumed: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert!(second.status.success(), "{resumed}");
    assert_eq!(resumed["status"], "finished");
    assert_eq!(resumed["session_id"], id);
    assert_eq!(resumed["result"], "resumed");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "tick\nEND\n");

    let third = run(
        home.path(),
        workspace.path(),
        &["--resume", id, "-p", "respond with reasoning only"],
    );
    let empty: Value = serde_json::from_slice(&third.stdout).unwrap();
    assert!(third.status.success(), "{empty}");
    assert_eq!(empty["session_id"], id);
    assert_eq!(empty["status"], "finished");
    assert_eq!(empty["reasoning"], "thinking only");
    assert_eq!(empty["result"], "");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let history = requests[2]["messages"].as_array().unwrap();
    let calls: Vec<_> = history
        .iter()
        .filter_map(|m| m["tool_calls"].as_array())
        .flatten()
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], "executed");
    let results: Vec<_> = history.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "executed");
    assert!(
        history
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "partial report")
    );
    assert_eq!(
        history
            .iter()
            .filter(|m| m["role"] == "user" && m["content"] == "apply the edit")
            .count(),
        1
    );
    server.abort();
}

/// Kill the CLI after a real sandboxed process made its first write and before
/// it could return an exchange result. A graceful cancellation would not test
/// this boundary.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_after_effect_reopens_with_unknown_outcome_and_checks_before_retry() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let app = Router::new().route("/chat/completions", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let mut seen = seen.lock().unwrap();
            seen.push(body);
            let tool = |id: &str, name: &str, args: Value| json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]});
            let (delta,reason) = match seen.len() {
                1 => (tool("effect","shell",json!({"command":"printf 'tick\\n' >> marker; sleep 3"})),"tool_calls"),
                2 => (tool("inspect","read_file",json!({"path":"marker"})),"tool_calls"),
                _ => (json!({"content":"Done"}),"stop"),
            };
            let reply = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
            ([(header::CONTENT_TYPE,"text/event-stream")],format!("data: {reply}\n\ndata: [DONE]\n\n"))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".deep-code");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("config.toml"),format!("[provider]\nbase_url=\"http://{addr}\"\n[approval]\nauto_allow=[\"shell\"]\n[sandbox]\nnetwork=\"never\"\n")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_deep-code"))
        .args(["-p", "append one tick"])
        .env("HOME", home.path())
        .env("DEEPSEEK_API_KEY", "local-test-key")
        .env_remove("DEEP_CODE_DISABLE_TOOLS")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let marker = workspace.path().join("marker");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::fs::read_to_string(&marker).unwrap_or_default() != "tick\n" {
        assert!(
            std::time::Instant::now() < deadline && child.try_wait().unwrap().is_none(),
            "effect never occurred"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let resumed = run(
        home.path(),
        workspace.path(),
        &["-c", "-p", "inspect what happened"],
    );
    let report: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert!(resumed.status.success(), "{report}");
    assert_eq!(report["task"]["commands"][0]["status"], "unknown");
    assert_eq!(report["task"]["unknown_calls"][0]["call_id"], "effect");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "tick\n");
    let seen = requests.lock().unwrap();
    let history = seen[1]["messages"].as_array().unwrap();
    assert!(history.iter().any(|m| {
        m["tool_call_id"] == "effect"
            && m["content"]
                .as_str()
                .unwrap()
                .contains("Tool outcome unknown")
    }));
    assert!(
        history[0]["content"]
            .as_str()
            .unwrap()
            .contains("unrecorded_results")
    );
    assert_eq!(seen.len(), 3);
    server.abort();
}
