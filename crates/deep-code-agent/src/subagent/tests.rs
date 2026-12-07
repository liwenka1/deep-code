#[cfg(test)]
mod integration {
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use async_stream::try_stream;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::client::{AgentEventStream, LlmClient};
    use crate::config::AgentConfig;
    use crate::error::AgentResult;
    use crate::event::AgentEvent;
    use crate::model::{ChatRequest, FunctionCallDelta, ToolCallDelta};
    use crate::runtime::AgentRuntime;
    use crate::subagent::registry::attach_subagent_tools;
    use crate::subagent::roles::SubAgentRole;
    use crate::subagent::types::SubAgentStatus;
    use crate::tool::{ApprovalDecision, ApprovalRequest, ToolCall, ToolCx, ToolRegistry};

    #[derive(Clone)]
    struct SummaryClient;

    #[async_trait::async_trait]
    impl LlmClient for SummaryClient {
        fn provider_name(&self) -> &'static str {
            "summary"
        }

        fn model(&self) -> &str {
            "summary-model"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            let text = r#"### SUMMARY
Mapped the crate root.

### EVIDENCE
- src/lib.rs:1-10

### CHANGES
None.

### RISKS
None observed.

### BLOCKERS
None.
"#;
            let stream = try_stream! {
                for token in text.split_inclusive('\n') {
                    yield AgentEvent::TextDelta { text: token.to_string() };
                }
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    /// Streams a report and records the requests sent by the child runtime.
    struct RequestRecordingClient {
        requests: StdMutex<Vec<ChatRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for RequestRecordingClient {
        fn provider_name(&self) -> &'static str {
            "request-recording"
        }

        fn model(&self) -> &str {
            "request-recording"
        }

        async fn stream_chat(&self, request: ChatRequest) -> AgentResult<AgentEventStream> {
            self.requests.lock().unwrap().push(request);
            let stream = try_stream! {
                yield AgentEvent::TextDelta {
                    text: "### SUMMARY\nok\n\n### EVIDENCE\nNone.\n\n### CHANGES\nNone.\n\n### RISKS\nNone.\n\n### BLOCKERS\nNone.\n".to_string(),
                };
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    /// A child that performs one tool call and then reports the configured finish reason.
    struct OneCallThenReportClient {
        calls: AtomicUsize,
        tool: &'static str,
        arguments: &'static str,
        finish: &'static str,
    }

    #[async_trait::async_trait]
    impl LlmClient for OneCallThenReportClient {
        fn provider_name(&self) -> &'static str {
            "one-call"
        }

        fn model(&self) -> &str {
            "one-call"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let (tool, arguments, finish) = (self.tool, self.arguments, self.finish);
            let stream = try_stream! {
                if first {
                    yield AgentEvent::ToolCallDelta {
                        delta: ToolCallDelta {
                            index: Some(0),
                            id: Some("probe_call_1".to_string()),
                            call_type: Some("function".to_string()),
                            function: Some(FunctionCallDelta {
                                name: Some(tool.into()),
                                arguments: Some(arguments.into()),
                            }),
                        },
                    };
                } else {
                    yield AgentEvent::TextDelta {
                        text: "### SUMMARY\nok\n\n### EVIDENCE\nNone.\n\n### CHANGES\nNone.\n\n### RISKS\nNone.\n\n### BLOCKERS\nNone.\n".to_string(),
                    };
                }
                yield AgentEvent::finish(if first { "tool_calls" } else { finish });
            };
            Ok(Box::pin(stream))
        }
    }

    /// Panics while streaming — the child's run_loop task dies and the
    /// runner must map the broken event channel to a Failed record.
    #[derive(Clone)]
    struct PanicClient;

    #[async_trait::async_trait]
    impl LlmClient for PanicClient {
        fn provider_name(&self) -> &'static str {
            "panic"
        }

        fn model(&self) -> &str {
            "panic-model"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            panic!("synthetic client panic");
        }
    }

    #[derive(Clone)]
    struct SlowClient;

    #[async_trait::async_trait]
    impl LlmClient for SlowClient {
        fn provider_name(&self) -> &'static str {
            "slow"
        }

        fn model(&self) -> &str {
            "slow-model"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let stream = try_stream! {
                yield AgentEvent::TextDelta { text: "late".to_string() };
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    /// Never produces anything: exercises the wall-clock timeout path.
    #[derive(Clone)]
    struct StuckClient;

    #[async_trait::async_trait]
    impl LlmClient for StuckClient {
        fn provider_name(&self) -> &'static str {
            "stuck"
        }

        fn model(&self) -> &str {
            "stuck-model"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            let stream = try_stream! {
                futures_util::future::pending::<()>().await;
                yield AgentEvent::finish("stop");
            };
            Ok(Box::pin(stream))
        }
    }

    /// Emits a read-only tool call on every turn, so an uninterrupted child
    /// loops until max_steps. Counts model calls to prove that cancellation
    /// halts the child's own loop, not merely the parent's wait.
    #[derive(Clone)]
    struct LoopingClient {
        model_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl LlmClient for LoopingClient {
        fn provider_name(&self) -> &'static str {
            "looping"
        }

        fn model(&self) -> &str {
            "looping-model"
        }

        async fn stream_chat(&self, _request: ChatRequest) -> AgentResult<AgentEventStream> {
            let n = self.model_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let stream = try_stream! {
                // A small per-call delay opens a window for the test to cancel
                // mid-loop instead of the loop finishing in one logical instant.
                tokio::time::sleep(Duration::from_millis(50)).await;
                yield AgentEvent::ToolCallDelta {
                    delta: ToolCallDelta {
                        index: Some(0),
                        id: Some(format!("loop_call_{n}")),
                        call_type: Some("function".to_string()),
                        function: Some(FunctionCallDelta {
                            name: Some("list_dir".to_string()),
                            arguments: Some(r#"{"path":"."}"#.to_string()),
                        }),
                    },
                };
                yield AgentEvent::finish("tool_calls");
            };
            Ok(Box::pin(stream))
        }
    }

    fn agent_call(id: &str, task: &str, role: &str) -> ToolCall {
        ToolCall::new(id, "agent", json!({"task": task, "role": role}))
    }

    #[tokio::test]
    async fn agent_call_blocks_until_report_and_finalizes_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(SummaryClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );

        let result = registry
            .run_tool_call(agent_call("call_1", "summarize lib.rs", "explore"), None)
            .await
            .unwrap()
            .into_result()
            .unwrap();

        assert_eq!(result.status, crate::tool::ToolResultStatus::Success);
        assert!(
            result.content.text().contains("Mapped the crate root"),
            "tool result must be the child's report, got: {}",
            result.content
        );

        let manager = services.manager.read().unwrap();
        let records = manager.list_current_session();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, SubAgentStatus::Completed);
        assert!(
            records[0]
                .structured
                .as_ref()
                .is_some_and(|report| report.summary.contains("Mapped")),
            "ledger must hold the parsed structured report"
        );
    }

    #[tokio::test]
    async fn all_child_roles_inherit_the_parent_model_and_reasoning_effort() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(RequestRecordingClient {
            requests: StdMutex::new(Vec::new()),
        });
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let _services = attach_subagent_tools(
            &mut registry,
            client.clone(),
            AgentConfig {
                model: crate::model_registry::DEEPSEEK_V4_PRO.into(),
                reasoning_effort: crate::reasoning::ReasoningEffortSetting::Max,
                ..AgentConfig::builtin()
            },
            dir.path().to_path_buf(),
            cancel,
        );

        for role in [
            "general",
            "explore",
            "plan",
            "review",
            "implementer",
            "verifier",
        ] {
            let call = agent_call(role, "inspect the crate", role);
            let approval = registry
                .evaluate_tool(&call)
                .requires_approval()
                .then_some(ApprovalDecision::Approved);
            let result = registry
                .run_tool_call(call, approval)
                .await
                .unwrap()
                .into_result()
                .unwrap();
            assert_eq!(
                result.status,
                crate::tool::ToolResultStatus::Success,
                "{role}"
            );

            let requests = std::mem::take(&mut *client.requests.lock().unwrap());
            let [request] = requests.as_slice() else {
                panic!("expected one request for {role}, got {}", requests.len());
            };
            assert_eq!(
                request.model,
                crate::model_registry::DEEPSEEK_V4_PRO,
                "{role}"
            );
            assert_eq!(request.reasoning_effort.as_deref(), Some("max"), "{role}");
        }
    }

    #[tokio::test]
    async fn child_edit_receipts_survive_both_success_and_incomplete_reports() {
        for finish in ["stop", "length"] {
            let dir = tempfile::tempdir().unwrap();
            let mut registry = ToolRegistry::new();
            let client = Arc::new(OneCallThenReportClient {
                calls: AtomicUsize::new(0),
                tool: "write_file",
                arguments: r#"{"path":"receipt.txt","content":"observed"}"#,
                finish,
            });
            let config = AgentConfig {
                default_permission_mode: crate::PermissionMode::AcceptEdits,
                ..AgentConfig::builtin()
            };
            let services = attach_subagent_tools(
                &mut registry,
                client,
                config,
                dir.path().to_path_buf(),
                CancellationToken::new(),
            );
            services
                .permission_mode
                .set(crate::PermissionMode::AcceptEdits);
            let result = registry
                .run_tool_call(
                    agent_call("dispatch", "write a file", "implementer"),
                    Some(ApprovalDecision::Approved),
                )
                .await
                .unwrap()
                .into_result()
                .unwrap();
            let details = result.details.unwrap();
            assert_eq!(
                std::fs::read(dir.path().join("receipt.txt")).unwrap(),
                b"observed"
            );
            assert_eq!(
                details["status"],
                if finish == "stop" {
                    "completed"
                } else {
                    "failed"
                }
            );
            assert_eq!(details["child_receipts"]["edits"][0]["path"], "receipt.txt");
            assert_eq!(
                details["child_receipts"]["edits"][0]["source"]["call_id"],
                "probe_call_1"
            );
        }
    }

    /// A child's tool calls stream one progress line each into the parent's
    /// ToolCallProgress channel, so a long child run shows live activity.
    #[tokio::test]
    async fn child_tool_calls_stream_progress_to_parent() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(OneCallThenReportClient {
            calls: AtomicUsize::new(0),
            tool: "list_dir",
            arguments: r#"{"path":"."}"#,
            finish: "stop",
        });
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let _services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );

        let updates: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let update_fn: crate::tool::ToolUpdateFn = {
            let updates = Arc::clone(&updates);
            Arc::new(move |update| updates.lock().unwrap().push(update.text))
        };
        let call = agent_call("call_1", "list the workspace", "explore");
        let plan = registry.evaluate_tool(&call);
        let result = registry
            .run_tool_call_with_plan(&call, None, plan, ToolCx::new().with_update_fn(update_fn))
            .await
            .unwrap()
            .into_result()
            .unwrap();

        assert_eq!(result.status, crate::tool::ToolResultStatus::Success);
        let updates = updates.lock().unwrap().clone();
        assert!(
            updates.iter().any(|line| {
                line.starts_with("[explore] +")
                    && line.contains(" step 1/")
                    && line.ends_with(": list_dir")
            }),
            "child tool call must stream a role/elapsed/step progress line, got: {updates:?}"
        );
    }

    #[tokio::test]
    async fn panicking_child_returns_soft_error_and_finalizes_failed() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(PanicClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );

        let result = registry
            .run_tool_call(agent_call("call_1", "explode", "explore"), None)
            .await
            .unwrap()
            .into_result()
            .unwrap();

        assert_eq!(result.status, crate::tool::ToolResultStatus::Error);
        assert!(
            result.content.text().contains("sub-agent failed"),
            "model must read the failure, got: {}",
            result.content
        );
        let manager = services.manager.read().unwrap();
        assert_eq!(
            manager.list_current_session()[0].status,
            SubAgentStatus::Failed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_calls_beyond_cap_error_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(SlowClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );
        {
            let mut manager = services.manager.write().unwrap();
            manager.set_max_concurrent(1);
        }

        // Both calls poll concurrently: the first inserts its Running record
        // before its first await; the second hits the cap.
        let (first, second) = tokio::join!(
            registry.run_tool_call(agent_call("call_1", "slow one", "explore"), None),
            registry.run_tool_call(agent_call("call_2", "slow two", "explore"), None),
        );
        assert!(first.is_ok(), "first child must run: {first:?}");
        let error = second.expect_err("second child must hit the cap");
        assert!(
            error.to_string().contains("concurrency limit"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn session_shutdown_cancels_inflight_child() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(SlowClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );

        let call = registry.run_tool_call(agent_call("call_1", "slow", "explore"), None);
        tokio::pin!(call);
        // Let the child start, then pull the session-wide plug.
        tokio::select! {
            biased;
            _ = &mut call => panic!("child must still be running"),
            () = tokio::task::yield_now() => {}
        }
        services.cancel_all_running();

        let result = call.await.unwrap().into_result().unwrap();
        assert_eq!(result.status, crate::tool::ToolResultStatus::Error);
        assert!(result.content.text().contains("cancelled"));
        let manager = services.manager.read().unwrap();
        assert_eq!(
            manager.list_current_session()[0].status,
            SubAgentStatus::Cancelled
        );
    }

    #[tokio::test(start_paused = true)]
    async fn turn_cancel_token_cancels_child() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(SlowClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        let services = attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            cancel,
        );

        let turn_cancel = CancellationToken::new();
        let call = agent_call("call_1", "slow", "explore");
        let plan = registry.evaluate_tool(&call);
        let cx = ToolCx::new().with_cancel(turn_cancel.clone());
        let run = registry.run_tool_call_with_plan(&call, None, plan, cx);
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut run => panic!("child must still be running"),
            () = tokio::task::yield_now() => {}
        }
        turn_cancel.cancel();

        let result = run.await.unwrap().into_result().unwrap();
        assert!(result.content.text().contains("cancelled"));
        let manager = services.manager.read().unwrap();
        assert_eq!(
            manager.list_current_session()[0].status,
            SubAgentStatus::Cancelled
        );
    }

    /// Regression pin for the orphan bug (F1): cancelling the parent turn must
    /// stop the child's own run_loop, not merely abandon the wait. An
    /// uninterrupted `LoopingClient` child would run to max_steps; a properly
    /// cancelled one freezes its model-call count. Real time (not paused) so
    /// the per-call delay creates a genuine mid-loop cancel window.
    #[tokio::test]
    async fn cancel_halts_child_loop_not_just_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let model_calls = Arc::new(AtomicUsize::new(0));
        let client = Arc::new(LoopingClient {
            model_calls: Arc::clone(&model_calls),
        });
        let mut registry = ToolRegistry::new();
        attach_subagent_tools(
            &mut registry,
            client,
            AgentConfig::builtin(),
            dir.path().to_path_buf(),
            CancellationToken::new(),
        );

        let turn_cancel = CancellationToken::new();
        let call = agent_call("call_1", "loop over the workspace", "explore");
        let plan = registry.evaluate_tool(&call);
        let cx = ToolCx::new().with_cancel(turn_cancel.clone());

        let canceller = {
            let token = turn_cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                token.cancel();
            })
        };

        let result = registry
            .run_tool_call_with_plan(&call, None, plan, cx)
            .await
            .unwrap()
            .into_result()
            .unwrap();
        canceller.await.unwrap();

        assert!(
            result.content.text().contains("cancelled"),
            "expected cancellation, got: {}",
            result.content
        );
        // It did start working before the cancel...
        let at_cancel = model_calls.load(Ordering::SeqCst);
        assert!(at_cancel >= 1, "child never ran before cancel");
        assert!(
            at_cancel < 25,
            "child ran to near max_steps despite cancel: {at_cancel} model calls"
        );
        // ...and — the real orphan detector — a killed run_loop makes no
        // further model calls. A surviving orphan would keep calling every
        // ~50ms, so the count would climb across this window.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            model_calls.load(Ordering::SeqCst),
            at_cancel,
            "model calls kept climbing after cancel — child run_loop is an orphan"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stuck_child_hits_wall_clock_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(StuckClient);
        let cancel = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        // Widen the stream guards past the agent wall clock so this test
        // exercises the tool's own ceiling, not the transport watchdog.
        let config = AgentConfig {
            stream_chunk_timeout: Duration::from_secs(7200),
            stream_total_timeout: Duration::from_secs(7200),
            ..AgentConfig::builtin()
        };
        let services = attach_subagent_tools(
            &mut registry,
            client,
            config,
            dir.path().to_path_buf(),
            cancel,
        );

        let result = registry
            .run_tool_call(agent_call("call_1", "hang forever", "explore"), None)
            .await
            .unwrap()
            .into_result()
            .unwrap();

        assert_eq!(result.status, crate::tool::ToolResultStatus::Error);
        assert!(
            result.content.text().contains("timeout"),
            "must surface the wall-clock timeout, got: {}",
            result.content
        );
        let manager = services.manager.read().unwrap();
        assert_eq!(
            manager.list_current_session()[0].status,
            SubAgentStatus::Failed
        );
    }

    /// Inheriting the session's mode is not inheriting its capability.
    ///
    /// A child's gated calls are decided by the unattended policy, which never
    /// reads the mode, and its shell wall admits no approval path in any mode. So
    /// `yolo` makes the PARENT able to `git push` while a dispatched child still
    /// cannot — the recovery stays what the denial note says (report the need;
    /// the parent, which has the human, runs it). Pinned because the README and
    /// the model-facing parameter docs both claimed the opposite, and because
    /// "children inherit the mode" is exactly the kind of sentence that gets
    /// re-read as "children inherit what the mode grants".
    #[tokio::test]
    async fn an_inherited_mode_does_not_lift_the_childs_shell_wall() {
        use crate::execution_policy::{PermissionMode, SharedPermissionMode};

        let runtime = AgentRuntime::new(SummaryClient, ToolRegistry::new())
            .with_permission_mode(SharedPermissionMode::new(PermissionMode::Yolo));
        // The same decider under the strictest mode, so the assertions below pin
        // that the child's wall is INDEPENDENT of the parent mode — not merely
        // that one decision happened under yolo. `subagent_approval_decision`
        // must return the same verdict for both, or an inherited mode is leaking
        // into a child's gate (the regression this test's name claims to catch,
        // which a single-mode call could never fail on).
        let default_runtime = AgentRuntime::new(SummaryClient, ToolRegistry::new())
            .with_permission_mode(SharedPermissionMode::new(PermissionMode::Default));
        let request = |command: &str, network: bool| ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network,
            call_id: "call_1".to_string(),
            tool_name: "shell".to_string(),
            description: "run".to_string(),
            arguments: json!({ "command": command, "network": network }),
            risk_level: crate::execution_policy::RiskLevel::High,
            requires_sandbox: true,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };

        // The network grant AND an inherited yolo, and it is still refused.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git push origin main", true),
            SubAgentRole::Implementer,
            true,
        );
        assert_eq!(
            decision,
            ApprovalDecision::Denied,
            "an inherited yolo must not make a child able to push"
        );
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow-list")),
            "the denial must name the wall rather than the missing grant: {note:?}"
        );
        // The strict-mode runtime reaches the identical verdict: the wall does
        // not read the inherited mode, so yolo cannot lift it.
        assert_eq!(
            default_runtime.subagent_approval_decision(
                &request("git push origin main", true),
                SubAgentRole::Implementer,
                true,
            ),
            (decision, note),
            "the child's wall must be independent of the parent mode"
        );

        // …while the same runtime still approves what the wall admits, so the
        // assertion above is about the wall and not about a dead runtime.
        assert_eq!(
            runtime.subagent_approval_decision(
                &request("cargo build", false),
                SubAgentRole::Implementer,
                false
            ),
            (ApprovalDecision::Approved, None)
        );

        // An IRREVERSIBLE command gets its own denial, not the wall's: the two
        // remedies differ ("authorize that class of command" against "work within
        // the allow-list"), and a dispatch-level `allow_commands` lifts the wall
        // but not this. Checked here rather than in the floor's own tests because
        // what is being pinned is which NOTE a child receives.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git push --force origin main", true),
            SubAgentRole::Implementer,
            true,
        );
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow_irreversible")),
            "the note must name the floor's remedy, not the allow-list: {note:?}"
        );

        // And in an UNGRANTED child the floor note still wins over the
        // network-grant note: a networked re-dispatch cannot authorize an
        // irreversible command, so telling the child to re-dispatch with network
        // would be a remedy that can never work.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git push --force origin main", true),
            SubAgentRole::Implementer,
            false,
        );
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow_irreversible")),
            "an ungranted irreversible command must get the floor note, not \
             re-dispatch-with-network: {note:?}"
        );
    }

    #[tokio::test]
    async fn approval_posture_allows_writes_only_for_writing_roles() {
        let runtime = AgentRuntime::new(SummaryClient, ToolRegistry::new());
        let write_request = ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: "write_file".to_string(),
            description: "write".to_string(),
            arguments: json!({"path": "a.txt", "content": "x"}),
            risk_level: crate::execution_policy::RiskLevel::Medium,
            requires_sandbox: false,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };
        // Explicitly dispatching `implementer` is the write authorization.
        assert_eq!(
            runtime.subagent_approval_decision(&write_request, SubAgentRole::Implementer, false),
            (ApprovalDecision::Approved, None)
        );
        // The default role (general) and every read-only role stay read-only,
        // so a bare `agent(task=...)` call cannot write unattended.
        let (decision, note) =
            runtime.subagent_approval_decision(&write_request, SubAgentRole::General, false);
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref().is_some_and(|note| note.contains("no user")),
            "an unattended denial must say no user saw it: {note:?}"
        );
        assert_eq!(
            runtime
                .subagent_approval_decision(&write_request, SubAgentRole::Explore, false)
                .0,
            ApprovalDecision::Denied
        );
        // The posture never extends past file writes: untrusted shell is
        // denied even for implementer.
        let shell_request = ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_2".to_string(),
            tool_name: "shell".to_string(),
            description: "run".to_string(),
            arguments: json!({"command": "curl https://example.com"}),
            risk_level: crate::execution_policy::RiskLevel::High,
            requires_sandbox: false,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };
        let (decision, note) =
            runtime.subagent_approval_decision(&shell_request, SubAgentRole::Implementer, false);
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow-list")),
            "a plain shell denial names the allow-list wall: {note:?}"
        );
        // A root grant is auto-denied for every role — widening the boundary
        // is a parent-loop conversation with the human, and a child's
        // approvals never reach one.
        let grant_request = ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_3".to_string(),
            tool_name: "request_write_root".to_string(),
            description: "widen".to_string(),
            arguments: json!({"path": "/tmp/x", "justification": "y"}),
            risk_level: crate::execution_policy::RiskLevel::High,
            requires_sandbox: false,
            read_only: false,
            matched_rule: None,
            justification: Some("y".to_string()),
            resolved_target: Some("/tmp/x".to_string()),
            preview: None,
            safety_notes: Vec::new(),
        };
        let (decision, note) =
            runtime.subagent_approval_decision(&grant_request, SubAgentRole::Implementer, false);
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("/add-dir")),
            "a root-grant denial points at the parent-session path: {note:?}"
        );
    }

    /// A network-declaring command denied in an UNGRANTED child must name the
    /// missing grant and the re-dispatch path — the command may be perfectly
    /// legitimate, the dispatch just lacked network. In a GRANTED child the
    /// same prompt can only mean the command is outside the allow-list
    /// (granted egress is ambient and never prompts), so the note must be the
    /// allow-list one, not a false "you have no network".
    #[tokio::test]
    async fn network_denial_note_matches_the_dispatch_grant() {
        let runtime = AgentRuntime::new(SummaryClient, ToolRegistry::new());
        let networked_shell = ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network: true,
            call_id: "call_1".to_string(),
            tool_name: "shell".to_string(),
            description: "run".to_string(),
            arguments: json!({"command": "git fetch origin", "network": true}),
            risk_level: crate::execution_policy::RiskLevel::High,
            requires_sandbox: true,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };

        let (decision, note) =
            runtime.subagent_approval_decision(&networked_shell, SubAgentRole::General, false);
        assert_eq!(decision, ApprovalDecision::Denied);
        let note = note.expect("ungranted network denial carries a note");
        assert!(
            note.contains("network=true") && note.contains("no user"),
            "must name the re-dispatch path and the unattended fact: {note}"
        );

        let (decision, note) =
            runtime.subagent_approval_decision(&networked_shell, SubAgentRole::General, true);
        assert_eq!(decision, ApprovalDecision::Denied);
        let note = note.expect("granted-child denial still carries a note");
        assert!(
            note.contains("allow-list") && !note.contains("WITHOUT network"),
            "a granted child must not be told it has no network: {note}"
        );
    }

    /// A granted child may actually USE the web tools its grant mounted.
    ///
    /// This is the half of the network grant that had no implementation.
    /// `child_tool_registry` mounts `fetch_url`/`web_search` on a
    /// `network: true` dispatch and `NETWORK_GRANTED_BLOCK` tells the child
    /// "You have fetch_url and web_search" — but a network tool is
    /// `NeedsApproval` under every network mode, a child's permission mode is
    /// always `Default`, and `subagent_approval_decision` had no `Network`
    /// arm, so every call fell through to the generic unattended denial. The
    /// capability was present in the registry, the tool description, the
    /// README and the child's own prompt, and absent from the one place that
    /// decides.
    ///
    /// The sibling test below checks that the grant MOUNTS the tools; only
    /// this one checks that a call to them survives the gate, which is why
    /// the gap shipped.
    #[tokio::test]
    async fn a_granted_child_may_call_the_web_tools_it_was_given() {
        let runtime = AgentRuntime::new(SummaryClient, ToolRegistry::new());
        let fetch = |call_id: &str, tool_name: &str, arguments| ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network: false, // network-native tools carry no declaration
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            description: "reach a host".to_string(),
            arguments,
            risk_level: crate::execution_policy::RiskLevel::Medium,
            requires_sandbox: false,
            read_only: true,
            matched_rule: Some("builtin:network_tool".to_string()),
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };
        for (tool, arguments) in [
            ("fetch_url", json!({"url": "https://docs.rs/serde"})),
            ("web_search", json!({"query": "serde derive"})),
        ] {
            let request = fetch("call_1", tool, arguments);
            // Dispatched WITH network: the human approved egress at the
            // dispatch prompt, so reaching execution is the consent.
            assert_eq!(
                runtime.subagent_approval_decision(&request, SubAgentRole::Explore, true),
                (ApprovalDecision::Approved, None),
                "{tool} must run in a child dispatched with network=true"
            );
            // Dispatched WITHOUT: unreachable today (the tools are not
            // mounted), but the note must name the missing grant rather than
            // the generic "calls that need approval are auto-denied".
            let (decision, note) =
                runtime.subagent_approval_decision(&request, SubAgentRole::Explore, false);
            assert_eq!(decision, ApprovalDecision::Denied);
            assert!(
                note.as_deref()
                    .is_some_and(|note| note.contains("network=true")),
                "{tool} denied without a grant must name the re-dispatch path: {note:?}"
            );
        }
        // The grant covers egress, not everything: a writing tool in a
        // read-only role is still refused with network=true.
        let write = fetch(
            "call_2",
            "write_file",
            json!({"path": "a.txt", "content": "x"}),
        );
        assert_eq!(
            runtime
                .subagent_approval_decision(&write, SubAgentRole::Explore, true)
                .0,
            ApprovalDecision::Denied,
            "a network grant must not widen the write posture"
        );
    }

    /// The dispatch-time network grant is what separates an online child from
    /// an offline one: a granted child gets the web tools and ambient egress
    /// for allow-listed commands; an ungranted child gets neither. The
    /// trusted-command wall must not widen either way — network changes
    /// whether allow-listed commands get egress, never which commands run.
    #[test]
    fn network_grant_changes_child_tools_and_egress_only() {
        let workspace = tempfile::tempdir().unwrap();
        let boundary =
            crate::workspace_policy::WorkspacePolicy::new(workspace.path().to_path_buf())
                .expect("test workspace must resolve");
        let lang = crate::i18n::SharedLang::new(crate::i18n::Lang::En);
        let build = |network: bool| {
            // The store handle is for the runtime to shut down; this test only
            // inspects the registry.
            crate::subagent::registry::child_tool_registry(
                &boundary,
                SubAgentRole::Explore,
                crate::execution_policy::ExecPolicy::default(),
                network,
                &[],
                &lang,
                &crate::web_tools::WebBackend::local_only(),
            )
            .0
        };
        let tool_names = |registry: &ToolRegistry| -> Vec<String> {
            registry
                .specs()
                .iter()
                .map(|spec| spec.name.clone())
                .collect()
        };
        let trusted = ToolCall::new("c1", "shell", json!({"command": "cargo build"}));
        let untrusted = ToolCall::new("c2", "shell", json!({"command": "curl https://x.dev"}));

        let offline = build(false);
        let names = tool_names(&offline);
        assert!(
            !names.contains(&"fetch_url".to_string()),
            "offline child must have no web tools: {names:?}"
        );
        assert!(
            !offline.evaluate_tool(&trusted).network,
            "offline child commands run without egress"
        );

        let online = build(true);
        let names = tool_names(&online);
        assert!(
            names.contains(&"fetch_url".to_string()) && names.contains(&"web_search".to_string()),
            "granted child gets the web tools: {names:?}"
        );
        let plan = online.evaluate_tool(&trusted);
        assert!(
            plan.network && !plan.requires_approval(),
            "granted child's allow-listed commands run with ambient egress: {plan:?}"
        );
        assert!(
            online.evaluate_tool(&untrusted).requires_approval(),
            "the network grant must not widen which commands may run"
        );
    }

    /// A child dispatched WITHOUT network must not inherit ambient `Always`
    /// egress from a global `[sandbox] network = "always"`: its allow-listed
    /// commands run offline (capped to Prompt), matching its "no network" system
    /// prompt and keeping egress behind the network:true dispatch gate. The cap
    /// must not widen a stricter parent — a `never` parent stays `never`.
    #[test]
    fn non_network_child_does_not_inherit_ambient_always_egress() {
        use crate::execution_policy::{ExecPolicy, NetworkMode, PolicyVerdict};
        let workspace = tempfile::tempdir().unwrap();
        let boundary =
            crate::workspace_policy::WorkspacePolicy::new(workspace.path().to_path_buf())
                .expect("test workspace must resolve");
        let lang = crate::i18n::SharedLang::new(crate::i18n::Lang::En);
        let child = |mode: NetworkMode| {
            crate::subagent::registry::child_tool_registry(
                &boundary,
                SubAgentRole::Explore,
                ExecPolicy::default().with_network_mode(mode),
                false, // NOT dispatched with network
                &[],   // and no allow_commands
                &lang,
                &crate::web_tools::WebBackend::local_only(),
            )
            .0
        };

        // Global Always → a non-network child's trusted command runs WITHOUT
        // egress (the old code inherited Always and set network=true here).
        let trusted = ToolCall::new("c1", "shell", json!({"command": "cargo build"}));
        assert!(
            !child(NetworkMode::Always).evaluate_tool(&trusted).network,
            "a non-network child must not get ambient egress under global Always"
        );

        // Never parent stays Never (the cap must not widen never→prompt): a
        // network-declaring command is refused outright, not merely prompted.
        let net_cmd = ToolCall::new(
            "c2",
            "shell",
            json!({"command": "curl https://x.dev", "network": true}),
        );
        assert!(
            matches!(
                child(NetworkMode::Never).evaluate_tool(&net_cmd).verdict,
                PolicyVerdict::Deny { .. }
            ),
            "a never parent must stay never for a child, not widen to prompt"
        );
    }

    /// Real end-to-end smoke: a live DeepSeek child runs the `agent` tool
    /// against a scratch workspace and must return the structured report.
    /// Confirms the machinery (child runtime, workspace tools, output
    /// contract) works against the actual model. Whether the *parent* chooses
    /// to delegate given the system-prompt guidance is a prompt-quality
    /// question for dogfooding, not an assertion. Run manually:
    /// `DEEPSEEK_API_KEY=... cargo test -p deep-code-agent subagent -- --ignored`
    #[tokio::test]
    #[ignore = "requires DEEPSEEK_API_KEY and network"]
    async fn real_deepseek_child_returns_structured_report() {
        struct SmokeClient(crate::client::DeepSeekClient);

        #[async_trait::async_trait]
        impl LlmClient for SmokeClient {
            fn provider_name(&self) -> &'static str {
                self.0.provider_name()
            }

            fn model(&self) -> &str {
                self.0.model()
            }

            async fn stream_chat(&self, mut request: ChatRequest) -> AgentResult<AgentEventStream> {
                // A live canary exercises the loop, not the provider's maximum
                // output. Pin cost even if failure routing changes the model.
                request.model = crate::model_registry::DEEPSEEK_FLASH.to_string();
                request.max_tokens = Some(512);
                request.reasoning_effort = Some("none".to_string());
                self.0.stream_chat(request).await
            }
        }

        let api_key = std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
            .expect("set DEEPSEEK_API_KEY to run this smoke test");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();
        let config = AgentConfig {
            api_key: Some(api_key),
            model: crate::model_registry::DEEPSEEK_FLASH.to_string(),
            reasoning_effort: crate::reasoning::ReasoningEffortSetting::None,
            turn_steps: 4,
            stream_max_retries: 0,
            stream_chunk_timeout: Duration::from_secs(30),
            stream_total_timeout: Duration::from_secs(45),
            ..AgentConfig::builtin()
        };
        let client = Arc::new(SmokeClient(
            crate::client::DeepSeekClient::new(config.clone()).expect("client"),
        ));
        let mut registry = ToolRegistry::new();
        attach_subagent_tools(
            &mut registry,
            client,
            config,
            dir.path().to_path_buf(),
            CancellationToken::new(),
        );

        let result = tokio::time::timeout(
            Duration::from_secs(120),
            registry.run_tool_call(
                agent_call(
                    "call_1",
                    "Read lib.rs in the workspace and report what its single function does. Read-only.",
                    "explore",
                ),
                None,
            ),
        )
            .await
            .expect("real sub-agent smoke exceeded 120 seconds")
            .unwrap()
            .into_result()
            .unwrap();

        assert_eq!(
            result.status,
            crate::tool::ToolResultStatus::Success,
            "child run failed: {}",
            result.content
        );
        assert!(
            result.content.text().contains("SUMMARY"),
            "report must carry the structured contract, got: {}",
            result.content
        );
    }

    trait ToolOutcomeExt {
        fn into_result(self) -> Option<crate::tool::ToolResult>;
    }

    impl ToolOutcomeExt for crate::tool::ToolRunOutcome {
        fn into_result(self) -> Option<crate::tool::ToolResult> {
            match self {
                crate::tool::ToolRunOutcome::Result { result } => Some(result),
                _ => None,
            }
        }
    }

    /// The half of `allow_commands` that matters: the command is then actually
    /// APPROVED for the child, not merely asked about at dispatch. Pinned here
    /// because the dispatch-side test only proves a prompt appears — a feature
    /// that asks and then denies anyway would pass that one.
    ///
    /// Three boundaries ride along, each a claim made elsewhere in comments:
    /// the match is a command IDENTITY (the sibling subcommand is not covered),
    /// the floor outranks the declaration (checked before trust, so a declared
    /// `git push` still cannot force-push), and a declaration grants REACH, not
    /// egress (a network-declaring command in an ungranted child is still denied).
    #[tokio::test]
    async fn allow_commands_grants_that_identity_and_nothing_more() {
        use crate::execution_policy::ExecPolicy;

        let workspace = tempfile::tempdir().unwrap();
        let boundary =
            crate::workspace_policy::WorkspacePolicy::new(workspace.path().to_path_buf())
                .expect("test workspace must resolve");
        let lang = crate::i18n::SharedLang::new(crate::i18n::Lang::En);
        let (registry, _jobs) = crate::subagent::registry::child_tool_registry(
            &boundary,
            SubAgentRole::General,
            ExecPolicy::default(),
            false, // no network grant
            &["git push".to_string()],
            &lang,
            &crate::web_tools::WebBackend::local_only(),
        );
        let runtime = AgentRuntime::new(SummaryClient, registry);
        let request = |command: &str, network: bool| ApprovalRequest {
            approval_id: crate::ApprovalId::new(),
            authority: crate::ApprovalAuthority::AutomaticAllowed,
            network,
            call_id: "call_1".to_string(),
            tool_name: "shell".to_string(),
            description: "run".to_string(),
            arguments: json!({ "command": command, "network": network }),
            risk_level: crate::execution_policy::RiskLevel::Medium,
            requires_sandbox: true,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };

        // Declared identity → approved without asking anyone.
        assert_eq!(
            runtime.subagent_approval_decision(
                &request("git push origin main", false),
                SubAgentRole::General,
                false
            ),
            (ApprovalDecision::Approved, None),
            "a declared identity must actually run"
        );

        // Identity, not prefix: the neighbouring subcommand is not covered.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git commit -m x", false),
            SubAgentRole::General,
            false,
        );
        assert_eq!(decision, ApprovalDecision::Denied);
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow-list")),
            "the sibling command faces the ordinary wall: {note:?}"
        );

        // The floor outranks the declaration.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git push --force origin main", false),
            SubAgentRole::General,
            false,
        );
        assert_eq!(
            decision,
            ApprovalDecision::Denied,
            "a declared identity must not carry the force flag through"
        );
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("allow_irreversible")),
            "and it is the floor that stopped it: {note:?}"
        );

        // Reach is not egress.
        let (decision, note) = runtime.subagent_approval_decision(
            &request("git push origin main", true),
            SubAgentRole::General,
            false,
        );
        assert_eq!(decision, ApprovalDecision::Denied, "no network grant");
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("network=true")),
            "the note points at the missing grant: {note:?}"
        );
    }
}

/// A child never gets `todo_write`: its work is one task, and the list is the
/// parent's statement of the plan to the user.
#[test]
fn a_child_registry_has_no_todo_tool() {
    let workspace = tempfile::tempdir().unwrap();
    let boundary = crate::workspace_policy::WorkspacePolicy::new(workspace.path().to_path_buf())
        .expect("test workspace must resolve");
    for role in [
        crate::subagent::SubAgentRole::Implementer,
        crate::subagent::SubAgentRole::Explore,
    ] {
        let (registry, _jobs) = crate::subagent::registry::child_tool_registry(
            &boundary,
            role,
            crate::execution_policy::ExecPolicy::default(),
            true,
            &[],
            &crate::i18n::SharedLang::default(),
            &crate::web_tools::WebBackend::local_only(),
        );
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert!(
            !names.iter().any(|name| name == "todo_write"),
            "{role:?}: {names:?}"
        );
    }
}
