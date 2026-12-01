use super::*;
use crate::execution_policy::{PermissionMode, SharedPermissionMode};
use serde_json::{Value, json};

fn frame(choices: serde_json::Value, usage: serde_json::Value) -> Vec<AgentEvent> {
    crate::client::parse_sse_data(&json!({"choices": choices, "usage": usage}).to_string()).unwrap()
}

fn marker_call(index: u32) -> ToolCallDelta {
    indexed_tool_call_delta(
        index,
        &format!("write_{index}"),
        "write_file",
        r#"{"path":"marker.txt","content":"written"}"#,
    )
}

#[tokio::test]
async fn only_tool_calls_dispatches_the_same_complete_write_once() {
    for reason in [
        Some("tool_calls"),
        Some("length"),
        Some("content_filter"),
        Some("insufficient_system_resource"),
        Some("aborted"),
        Some("future_reason"),
        Some("stop"),
        None,
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("marker.txt");
        let writes = reason == Some("tool_calls");
        let mut events = frame(
            json!([{"delta": {"content": "partial reply", "reasoning_content": "partial reasoning", "tool_calls": [marker_call(0)]},
            "finish_reason": reason}]),
            json!({"prompt_cache_hit_tokens": 7, "prompt_tokens": 8}),
        );
        // A repeated counter and a new field on a trailing usage-only frame.
        events.extend(frame(
            json!([]),
            json!({"prompt_cache_hit_tokens":7, "completion_tokens":3}),
        ));
        let runtime = AgentRuntime::new(
            ScriptedClient::new(vec![events, ok_turn()]),
            crate::workspace_tools::workspace_tool_registry(workspace.path()).unwrap(),
        )
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));
        let mut rx = runtime.submit_user("write once").await;
        let events = drain(&mut rx).await;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, RuntimeEvent::ToolCallFinished { .. }))
                .count(),
            usize::from(writes),
            "{reason:?}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, RuntimeEvent::ToolCallStarted { .. }))
                .count(),
            usize::from(writes)
        );
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, RuntimeEvent::ApprovalRequired { .. }))
        );
        assert_eq!(runtime.state.lock().await.session_cache_hit_tokens, 7);
        assert_eq!(marker.exists(), writes);
        let history = runtime.session_messages().await;
        let reply = history
            .iter()
            .find(|m| m.content.text() == "partial reply")
            .unwrap();
        assert_eq!(
            reply.reasoning_content.as_deref(),
            Some("partial reasoning")
        );
        assert_eq!(reply.tool_calls.len(), usize::from(writes));
        assert_eq!(
            history
                .iter()
                .filter(|m| m.role == crate::Role::Tool)
                .count(),
            usize::from(writes)
        );
        if writes {
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "written");
            assert!(matches!(
                events.last(),
                Some(RuntimeEvent::TurnFinished { .. })
            ));
        } else {
            assert!(
                matches!(events.last(), Some(RuntimeEvent::Error {
                kind: RuntimeFailureKind::Incomplete, message, usage: Some(usage), ..
            }) if message.contains(reason.unwrap_or("finish_reason"))
                && usage.prompt_tokens == Some(8) && usage.completion_tokens == Some(3)),
                "{events:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_truncated_or_malformed_second_call_discards_the_entire_batch() {
    let mut invalid = marker_call(1);
    invalid.function.as_mut().unwrap().arguments = Some(r#"{"path":"half"#.into());
    let mut duplicate = marker_call(1);
    duplicate.id = marker_call(0).id;
    let mut missing_id = marker_call(1);
    missing_id.id = None;
    let mut empty_args = marker_call(1);
    empty_args.function.as_mut().unwrap().arguments = None;
    for (reason, second) in [
        ("length", invalid.clone()),
        ("tool_calls", invalid),
        ("tool_calls", duplicate),
        ("tool_calls", missing_id),
        ("tool_calls", empty_args),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let script = vec![
            AgentEvent::ToolCallDelta {
                delta: marker_call(0),
            },
            AgentEvent::ToolCallDelta { delta: second },
            AgentEvent::finish(reason),
        ];
        let runtime = AgentRuntime::new(
            ScriptedClient::new(vec![script]),
            crate::workspace_tools::workspace_tool_registry(workspace.path()).unwrap(),
        )
        .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));
        let mut rx = runtime.submit_user("write markers").await;
        let events = drain(&mut rx).await;
        assert!(
            matches!(
                events.last(),
                Some(RuntimeEvent::Error {
                    kind: RuntimeFailureKind::Incomplete,
                    ..
                })
            ),
            "{events:?}"
        );
        assert!(events.iter().all(|e| !matches!(
            e,
            RuntimeEvent::ApprovalRequired { .. }
                | RuntimeEvent::ToolCallStarted { .. }
                | RuntimeEvent::ToolCallFinished { .. }
        )));
        assert!(!workspace.path().join("marker.txt").exists());
        assert!(
            runtime
                .session_messages()
                .await
                .iter()
                .all(|m| m.tool_calls.is_empty())
        );
    }
}

#[tokio::test]
async fn usage_alone_conflicting_reasons_and_content_after_finish_are_incomplete() {
    let usage = AgentEvent::Usage {
        usage: Usage {
            total_tokens: Some(9),
            ..Usage::default()
        },
    };
    for script in [
        vec![usage.clone()],
        vec![AgentEvent::finish("tool_calls"), usage.clone()],
        vec![
            AgentEvent::finish("stop"),
            AgentEvent::finish("length"),
            usage.clone(),
        ],
        vec![
            AgentEvent::finish("stop"),
            AgentEvent::ToolCallDelta {
                delta: marker_call(0),
            },
            usage,
        ],
    ] {
        let runtime = AgentRuntime::new(ScriptedClient::new(vec![script]), ToolRegistry::default());
        let mut turn = runtime.start_turn("test").await;
        while let Some(event) = turn.recv().await {
            assert!(!matches!(
                event,
                RuntimeEvent::TurnFinished { .. } | RuntimeEvent::ToolCallStarted { .. }
            ));
        }
        let outcome = turn.outcome().unwrap();
        assert_eq!(outcome.reason, FinishReason::Incomplete);
        assert_eq!(outcome.usage.as_ref().unwrap().total_tokens, Some(9));
    }
}

#[tokio::test]
async fn another_choice_cannot_finish_a_pending_write() {
    let workspace = tempfile::tempdir().unwrap();
    let mut script = frame(
        json!([{"index":0,"delta":{"tool_calls":[marker_call(0)]}}]),
        Value::Null,
    );
    script.extend(frame(
        json!([{"index":1,"finish_reason":"tool_calls"}]),
        Value::Null,
    ));
    script.extend(frame(json!([]), json!({"total_tokens":12})));
    let runtime = AgentRuntime::new(
        ScriptedClient::new(vec![script, ok_turn()]),
        crate::workspace_tools::workspace_tool_registry(workspace.path()).unwrap(),
    )
    .with_permission_mode(SharedPermissionMode::new(PermissionMode::AcceptEdits));
    let mut rx = runtime.submit_user("write once").await;
    let events = drain(&mut rx).await;
    assert!(!workspace.path().join("marker.txt").exists());
    assert!(
        matches!(events.last(), Some(RuntimeEvent::Error { kind:RuntimeFailureKind::Incomplete, usage:Some(usage), .. }) if usage.total_tokens == Some(12))
    );
}

#[tokio::test]
async fn a_late_stream_error_does_not_hide_the_provider_finish_or_dispatch_tools() {
    for reason in ["length", "tool_calls"] {
        let script = vec![
            AgentEvent::ToolCallDelta {
                delta: marker_call(0),
            },
            AgentEvent::finish(reason),
            AgentEvent::Error {
                message: "connection failed".into(),
            },
        ];
        let runtime = AgentRuntime::new(ScriptedClient::new(vec![script]), ToolRegistry::default());
        let mut turn = runtime.start_turn("write once").await;
        while let Some(event) = turn.recv().await {
            assert!(!matches!(
                event,
                RuntimeEvent::ToolCallStarted { .. } | RuntimeEvent::ApprovalRequired { .. }
            ));
        }
        let outcome = turn.outcome().unwrap();
        assert_eq!(outcome.reason, FinishReason::Incomplete);
        let message = outcome.error.as_deref().unwrap();
        assert!(message.contains(reason) && message.contains("connection failed"));
    }
}
