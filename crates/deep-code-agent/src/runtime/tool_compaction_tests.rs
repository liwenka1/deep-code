use super::*;
use crate::execution_policy::{PermissionMode, SharedPermissionMode};
use crate::session_entry::EntryKind;
use tokio::sync::Notify;

const GOAL: &str = "Edit count.txt once, then inspect the sample windows.";
const STEER: &str = "Keep the sample file unchanged.";
const LAST_TOOL: usize = 12;

#[tokio::test]
async fn an_oversized_turn_handover_keeps_the_smaller_original_request() {
    let mut tools = ToolRegistry::default();
    tools.register(AutoEchoTool).unwrap();
    let args = serde_json::json!({"message": "x".repeat(5000)}).to_string();
    let mut scripts = Vec::new();
    for step in 1..=3 {
        scripts.push(vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(&format!("c{step}"), AutoEchoTool::NAME, &args),
            },
            AgentEvent::finish("tool_calls"),
        ]);
    }
    scripts.push(handover_reply(&"摘要".repeat(6000)));
    scripts.push(ok_turn());
    let runtime = AgentRuntime::with_config(
        ScriptedClient::new(scripts),
        tools,
        AgentConfig {
            compaction_threshold: Some(5000),
            ..AgentConfig::builtin()
        },
    );
    let events = drain(&mut runtime.submit_user(GOAL).await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEvent::Warning { message } if message.contains("token")))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, RuntimeEvent::CompactionApplied { .. }))
    );
    let history = runtime.session_messages().await;
    assert_eq!(
        history
            .iter()
            .filter(|m| m.role == crate::Role::Tool)
            .count(),
        3
    );
}

struct WindowClient {
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    started: Arc<Notify>,
    proceed: Arc<Notify>,
}

#[async_trait::async_trait]
impl LlmClient for WindowClient {
    fn provider_name(&self) -> &'static str {
        "test-window"
    }

    fn model(&self) -> &str {
        DEEPSEEK_FLASH
    }

    async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
        let events = if is_handover_request(&request) {
            handover_reply("count.txt was edited. Continue inspecting samples.")
        } else {
            if crate::estimate_token_count(&request.messages) > 10_000 {
                return Err(AgentError::Api {
                    status: reqwest::StatusCode::BAD_REQUEST,
                    message: "context length exceeded".into(),
                });
            }
            let step = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.messages);
                requests.len()
            };
            if step == 2 {
                self.started.notify_one();
                self.proceed.notified().await;
            }
            if step > LAST_TOOL {
                ok_turn()
            } else {
                let (tool, args) = if step == 1 {
                    (
                        "apply_patch",
                        r#"{"path":"count.txt","old":"END","new":"tick\nEND"}"#,
                    )
                } else {
                    ("read_file", r#"{"path":"sample.txt","max_lines":80}"#)
                };
                vec![
                    AgentEvent::ReasoningDelta {
                        text: format!("reason {step}"),
                    },
                    AgentEvent::ToolCallDelta {
                        delta: tool_call_delta(&format!("c{step}"), tool, args),
                    },
                    AgentEvent::finish("tool_calls"),
                ]
            }
        };
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

#[tokio::test]
async fn a_long_turn_keeps_its_goal_steer_recent_batches_and_original_round() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = crate::canonicalize(temp.path()).unwrap();
    let marker = workspace.join("count.txt");
    std::fs::write(&marker, "END\n").unwrap();
    std::fs::write(
        workspace.join("sample.txt"),
        "compatibility sample for numeric timing validation and input parsing\n".repeat(80),
    )
    .unwrap();
    let (started, proceed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let config = AgentConfig {
        compaction_threshold: Some(5_500),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        WindowClient {
            requests: requests.clone(),
            started: started.clone(),
            proceed: proceed.clone(),
        },
        crate::workspace_tools::workspace_tool_registry(workspace.as_path()).unwrap(),
        "system",
        &workspace,
        &config,
    )
    .unwrap()
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits))
    .with_checkpoints(&workspace, &mut Vec::new());

    let image = workspace.join("example.gif");
    std::fs::write(&image, b"GIF89a-sample").unwrap();
    let mut rx = runtime
        .submit_user(UserTurn::with_images(GOAL, vec![image]))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .expect("second request after the edit");
    assert!(runtime.steer(STEER).await);
    proceed.notify_one();
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    let folds = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                RuntimeEvent::CompactionApplied {
                    model_written: true,
                    ..
                }
            )
        })
        .count();
    assert!(
        (2..LAST_TOOL / 2).contains(&folds),
        "{folds} folds for {LAST_TOOL} batches"
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "tick\nEND\n");
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), LAST_TOOL + 1);
        for (step, messages) in requests.iter().enumerate().skip(2) {
            let users: Vec<_> = messages
                .iter()
                .filter(|m| m.role == crate::Role::User)
                .map(|m| m.content.text())
                .collect();
            assert_eq!(users, [GOAL, STEER]);
            for recent in [step - 1, step] {
                let id = format!("c{recent}");
                let index = messages
                    .iter()
                    .position(|m| m.tool_calls.iter().any(|call| call.id == id))
                    .unwrap();
                assert_eq!(
                    messages[index].reasoning_content,
                    Some(format!("reason {recent}"))
                );
                assert_eq!(
                    messages[index + 1].tool_call_id.as_deref(),
                    Some(id.as_str())
                );
            }
        }
    }

    let id = runtime.session_id().await.unwrap();
    runtime.shutdown().await;
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let record = store.load(&id).unwrap();
    let cancel = CancellationToken::new();
    let round = store.restore_round_entries(&id, 1, &cancel).unwrap();
    let restored = store.prepare_restore(&id, "1", &cancel).unwrap();
    assert_eq!(
        store.transcript_entries(&record, &cancel).unwrap()[1..],
        round
    );
    // Restoring rebases attachment and log paths into the copy.
    assert!(
        restored.record().entries[1..]
            .iter()
            .map(|e| &e.id)
            .eq(round.iter().map(|e| &e.id))
    );
    assert_eq!(
        std::fs::read(restored.record().workspace.join("count.txt")).unwrap(),
        b"tick\nEND\n"
    );
    let rounds = store.restore_rounds(&id, &cancel).unwrap();
    assert_eq!(rounds[0].prompt.as_deref(), Some(GOAL));
    assert_eq!(rounds[0].image_count, 1);
    let labels: Vec<_> = round
        .iter()
        .map(|entry| match &entry.kind {
            EntryKind::User { content } => content.text(),
            EntryKind::Assistant {
                content, exchanges, ..
            } => exchanges
                .first()
                .map_or_else(|| content.clone(), |x| x.call.id.clone()),
            _ => panic!("unexpected round entry"),
        })
        .collect();
    let mut expected = vec![GOAL.to_owned(), "c1".into(), "c2".into(), STEER.into()];
    expected.extend((3..=LAST_TOOL).map(|step| format!("c{step}")));
    expected.push("ok".into());
    assert_eq!(labels, expected);
}
