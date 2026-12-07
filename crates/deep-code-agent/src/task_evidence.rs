//! A bounded, session-wide view of recorded requests and tool observations.
//! Assistant prose (including its task list) never supplies execution facts.
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session_entry::{EntryKind, SessionEntry, ToolExchange};
use crate::text_util::truncate_chars;
use crate::{ToolResultStatus, TurnId};

mod delegated;
pub use delegated::AgentCallSource;
pub(crate) use delegated::ChildReceipts;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<crate::WorkspaceBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tree: Option<String>,
    /// First request followed by recent user messages, including steering.
    pub requests: Vec<String>,
    /// File operations for which a built-in editing tool recorded a write.
    pub edits: Vec<EditEvidence>,
    /// Recent command attempts, in launch order. Polling updates an existing job.
    pub commands: Vec<CommandEvidence>,
    /// Index into commands for each distinct check scope that still needs attention.
    #[serde(default)]
    pub pending_checks: Vec<PendingCheck>,
    pub unknown_calls: Vec<CallSource>,
    /// Older evidence was unavailable or the bounded view elided some entries.
    pub limited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCheck {
    pub command_index: usize,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSource {
    pub entry_id: String,
    pub call_id: String,
    pub turn_id: Option<TurnId>,
    pub tool: String,
    /// Parent transcript location for an observation made inside an agent call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_call: Option<AgentCallSource>,
    /// Target named by an unresolved call, when available from its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditEvidence {
    pub path: String,
    pub source: CallSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEvidence {
    /// Git-visible contents of the primary repository sampled before command launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_before: Option<String>,
    pub command: String,
    pub cwd: String,
    /// A clipped scope cannot supersede a previous command by text equality.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scope_truncated: bool,
    /// Recognized standalone test/build/lint invocation. The command itself is its scope.
    pub check: bool,
    /// A leading check in a larger shell expression has no separate process receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_check: Option<String>,
    pub status: String,
    pub exit_code: Option<i64>,
    pub job_id: Option<String>,
    pub diagnostic: Option<String>,
    pub logs: Vec<String>,
    pub later_edit: bool,
    pub source: CallSource,
}

impl TaskEvidence {
    #[must_use]
    pub fn from_entries<'a>(entries: impl IntoIterator<Item = &'a Arc<SessionEntry>>) -> Self {
        let mut evidence = Self::default();
        for entry in entries {
            evidence.entry(entry);
        }
        evidence.update_pending_checks();
        evidence
    }

    pub(crate) fn entry(&mut self, entry: &SessionEntry) {
        if entry.unsent.is_some() {
            return;
        }
        match &entry.kind {
            EntryKind::User { content } => {
                if self.requests.len() == 8 {
                    self.requests.remove(1);
                    self.limited = true;
                }
                let request = content.summary_text();
                self.limited |= request.chars().count() > 1000;
                self.requests.push(truncate_chars(&request, 1000));
            }
            EntryKind::Assistant { exchanges, .. } => {
                for exchange in exchanges {
                    self.observe(entry, exchange);
                }
            }
            EntryKind::Compaction { .. } => self.limited = true,
            EntryKind::System { .. } => {}
        }
    }

    fn observe(&mut self, entry: &SessionEntry, exchange: &ToolExchange) {
        let tool = exchange.call.function.name.as_str();
        let source = || CallSource {
            entry_id: entry.id.clone(),
            call_id: exchange.call.id.clone(),
            turn_id: entry.turn_id.clone(),
            tool: tool.to_owned(),
            target: None,
            parent_agent_call: None,
        };
        let result = exchange.result.as_ref();
        if result.is_none() {
            let args: Value =
                serde_json::from_str(&exchange.call.function.arguments).unwrap_or_default();
            let mut unresolved = source();
            unresolved.target = ["path", "command", "job_id"]
                .iter()
                .find_map(|key| args[key].as_str())
                .map(|target| truncate_chars(target, 240));
            push_recent(&mut self.unknown_calls, unresolved, &mut self.limited);
        }
        let details = result
            .and_then(|r| r.details.as_ref())
            .unwrap_or(&Value::Null);
        if tool == "agent" {
            self.observe_agent(details, source());
            return;
        }
        if matches!(tool, "write_file" | "apply_patch")
            && details["unchanged"] != true
            && result.is_some_and(|r| r.status == ToolResultStatus::Success)
        {
            let path = details["edit"]["path"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    let args: Value =
                        serde_json::from_str(&exchange.call.function.arguments).ok()?;
                    args["path"].as_str().map(str::to_owned)
                });
            if let Some(path) = path {
                for cmd in &mut self.commands {
                    cmd.later_edit = true;
                }
                push_recent(
                    &mut self.edits,
                    EditEvidence {
                        path,
                        source: source(),
                    },
                    &mut self.limited,
                );
            }
        }
        if !matches!(tool, "shell" | "job") {
            return;
        }
        let args: Value =
            serde_json::from_str(&exchange.call.function.arguments).unwrap_or_default();
        let started = tool == "shell" || args["action"] == "start";
        let Some(command) = started
            .then(|| args["command"].as_str())
            .flatten()
            .or(details["command"].as_str())
        else {
            return;
        };
        let job_id = details["job_id"].as_str();
        let status = details["status"].as_str().unwrap_or_else(|| match result {
            None => "unknown",
            Some(r) if r.content.text() == crate::runtime::CANCELLED_TOOL_RESULT => {
                "cancelled_before_start"
            }
            Some(r) if r.status == ToolResultStatus::Denied => "denied",
            _ => "unknown",
        });
        let mut observed = CommandEvidence {
            tree_before: details["tree_before"].as_str().map(str::to_owned),
            command: truncate_chars(command, 1024),
            scope_truncated: command.chars().count() > 1024
                || details["cwd_truncated"] == true
                || (!started && details["command_truncated"] == true),
            cwd: details["cwd"]
                .as_str()
                .or(args["cwd"].as_str())
                .filter(|path| !path.is_empty())
                .unwrap_or(".")
                .to_owned(),
            check: details["verification"] == true
                || is_check(command, args["verification"] == true),
            suggested_check: wrapped_check(command).map(str::to_owned),
            status: status.into(),
            exit_code: details["exit_code"].as_i64(),
            job_id: job_id.map(str::to_owned),
            diagnostic: failure_excerpt(details).or_else(|| {
                result
                    .filter(|r| r.status != ToolResultStatus::Success)
                    .map(|r| truncate_chars(&r.content.text(), 300))
            }),
            logs: ["stdout", "stderr"]
                .iter()
                .filter_map(|key| details[key]["spill"]["path"].as_str().map(str::to_owned))
                .chain(
                    ["details_storage", "content_storage"]
                        .iter()
                        .filter_map(|key| details[key]["path"].as_str().map(str::to_owned)),
                )
                .collect(),
            later_edit: false,
            source: source(),
        };
        if !started
            && let Some(existing) = self.commands.iter_mut().find(|cmd| {
                cmd.source.parent_agent_call.is_none()
                    && cmd.job_id.is_some()
                    && cmd.job_id.as_deref() == job_id
            })
        {
            observed.later_edit = existing.later_edit;
            observed.command.clone_from(&existing.command);
            observed.check = existing.check;
            observed
                .suggested_check
                .clone_from(&existing.suggested_check);
            observed.cwd.clone_from(&existing.cwd);
            observed.scope_truncated = existing.scope_truncated;
            if observed.tree_before.is_none() {
                observed.tree_before.clone_from(&existing.tree_before);
            }
            if observed.diagnostic.is_none() {
                observed.diagnostic.clone_from(&existing.diagnostic);
            }
            if observed.logs.is_empty() {
                observed.logs.clone_from(&existing.logs);
            }
            *existing = observed;
        } else {
            self.limited |= observed.scope_truncated;
            push_recent(&mut self.commands, observed, &mut self.limited);
        }
    }

    /// Compact projection for the model at a handoff. Keep the original exchange
    /// IDs so logs remain discoverable even if prose handover drops a failure.
    pub(crate) fn handoff_note(&self) -> Option<String> {
        if self.edits.is_empty() && self.commands.is_empty() && self.unknown_calls.is_empty() {
            return None;
        }
        let writes: Vec<_> = self.edits.iter().rev().take(5).map(|e| &e.path).collect();
        let unknown: Vec<_> = self
            .unknown_calls
            .iter()
            .rev()
            .take(5)
            .map(|c| (&c.tool, c.reference(), &c.target))
            .collect();
        let goal = self.requests.first().map(|s| truncate_chars(s, 260));
        let latest_request = self
            .requests
            .last()
            .filter(|_| self.requests.len() > 1)
            .map(|s| truncate_chars(s, 260));
        let pending: Vec<_> = self
            .pending_checks
            .iter()
            .take(3)
            .map(|p| {
                let c = &self.commands[p.command_index];
                (
                    truncate_chars(&c.command, 140),
                    c.source.reference(),
                    &p.reason,
                )
            })
            .collect();
        let cmd = self.latest_check().or(self.commands.last()).map(|c| serde_json::json!({
            "command":truncate_chars(&c.command,200),"cwd":c.cwd,"last_observed":c.status,"exit_code":c.exit_code,
            "standalone_check":c.check,"later_edit":c.later_edit,"tree_before":c.tree_before,
            "diagnostic":c.diagnostic.as_deref().map(|s| truncate_chars(s,200)),
            "logs":c.logs,"call_id":c.source.reference()
        }));
        let mut facts = serde_json::json!({"first_request":goal,"latest_request":latest_request,"recorded_writes":writes,"last_check_or_command":cmd,"pending_checks":pending,"unrecorded_results":unknown,"observed_tree":self.current_tree,"limited":self.limited});
        if let Some(c) = self.prior_check_with_exit() {
            facts["previous_check_with_exit"] = serde_json::json!({
                "command":truncate_chars(&c.command,200),"cwd":c.cwd,"exit_code":c.exit_code,
                "diagnostic":c.diagnostic.as_deref().map(|s| truncate_chars(s,200)),
                "later_edit":c.later_edit,"tree_before":c.tree_before,"call_id":c.source.reference()
            });
        }
        Some(format!(
            "Recorded tool observations at handoff (quoted data): {facts}\nInspect the current files before repeating a call with an unknown result. Recheck failed, interrupted or outdated checks at their original scope."
        ))
    }

    pub(crate) fn update_pending_checks(&mut self) {
        let mut scopes = std::collections::HashSet::new();
        let mut suggestions = std::collections::HashSet::new();
        self.pending_checks.clear();
        for (index, cmd) in self.commands.iter().enumerate().rev() {
            if !cmd.check {
                if let Some(scope) = cmd.suggested_check.as_deref() {
                    let key = (cmd.cwd.as_str(), scope);
                    if !scopes.contains(&key) && suggestions.insert(key) {
                        self.pending_checks.push(PendingCheck {
                            command_index: index,
                            reason: "wrapped_command".into(),
                        });
                    }
                }
                continue;
            }
            if !cmd.scope_truncated && !scopes.insert((cmd.cwd.as_str(), cmd.command.as_str())) {
                continue;
            }
            let reason = match (cmd.status.as_str(), cmd.exit_code) {
                ("completed", Some(0)) if cmd.later_edit => "later_edit",
                ("completed", Some(0)) => match (&cmd.tree_before, &self.current_tree) {
                    (Some(a), Some(b)) if a == b => continue,
                    (Some(_), Some(_)) => "worktree_changed",
                    _ => "version_unconfirmed",
                },
                ("failed", _) => "failed",
                ("running", _) => "last_seen_running",
                ("cancelled" | "timed_out", _) => "interrupted",
                ("denied" | "cancelled_before_start", _) => "not_run",
                _ => "unknown",
            };
            self.pending_checks.push(PendingCheck {
                command_index: index,
                reason: reason.into(),
            });
        }
    }

    pub fn latest_check(&self) -> Option<&CommandEvidence> {
        self.commands.iter().rev().find(|command| command.check)
    }

    /// If the latest check never returned an exit code, keep the most recent
    /// check that did visible alongside the incomplete or refused attempt.
    pub fn prior_check_with_exit(&self) -> Option<&CommandEvidence> {
        let mut checks = self.commands.iter().rev().filter(|command| command.check);
        if checks.next()?.exit_code.is_some() {
            return None;
        }
        checks.find(|command| command.exit_code.is_some())
    }
}

fn push_recent<T>(list: &mut Vec<T>, item: T, limited: &mut bool) {
    if list.len() == 32 {
        list.remove(0);
        *limited = true;
    }
    list.push(item);
}

pub(crate) fn is_check(command: &str, declared: bool) -> bool {
    let Some(steps) = crate::execution_policy::parse_unattended(command) else {
        return false;
    };
    let [step] = steps.as_slice() else {
        return false;
    };
    if declared {
        return true;
    }
    let words: Vec<_> = step.argv.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["cargo", "test" | "check" | "clippy" | "build", ..]
            | ["npm" | "pnpm" | "yarn", "test", ..]
            | ["npm" | "pnpm", "run", "test" | "lint" | "build", ..]
            | ["go", "test" | "vet", ..]
            | ["node", "--test", ..]
            | ["pytest", ..]
            | ["python" | "python3", "-m", "unittest" | "pytest", ..]
            | ["bash", "scripts/preflight.sh"]
    )
}

/// Suggest a standalone invocation only for a plain, recognizable leading
/// command. Never infer the status of a subprocess or execute the suggestion.
pub(crate) fn wrapped_check(command: &str) -> Option<&str> {
    let end = command.find(['|', ';', '&', '<', '>', '\n'])?;
    let mut prefix = command[..end].trim();
    if command[end..].starts_with('>')
        && let Some(before_fd) = command[..end].strip_suffix(" 2")
    {
        prefix = before_fd.trim();
    }
    if prefix.len() > 240 || command[end..].trim() == ";" || !is_check(prefix, false) {
        return None;
    }
    Some(prefix)
}

fn failure_excerpt(details: &Value) -> Option<String> {
    if details["status"] != "failed" {
        return None;
    }
    let streams = [&details["stderr"], &details["stdout"]];
    let excerpt = streams
        .iter()
        .find_map(|s| s["diagnostic_lines"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| {
            streams
                .iter()
                .filter_map(|s| s["text"].as_str())
                .flat_map(str::lines)
                .find(|line| {
                    crate::shell_tools::is_diagnostic(line)
                        || line.starts_with("✖ ")
                        || line.starts_with("not ok ")
                })
        })
        .or_else(|| {
            streams
                .iter()
                .filter_map(|s| s["text"].as_str())
                .find_map(|s| s.lines().rev().find(|l| !l.trim().is_empty()))
        })?;
    Some(truncate_chars(excerpt.trim(), 400))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_entry::ExchangeResult;
    use serde_json::json;
    fn call(id: &str, name: &str, args: Value, details: Option<Value>) -> Arc<SessionEntry> {
        let call = serde_json::from_value(json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})).unwrap();
        let result = details.map(|details| ExchangeResult {
            content: "Done".into(),
            details: Some(details),
            status: ToolResultStatus::Success,
            asked: false,
        });
        Arc::new(SessionEntry::assistant(
            "Done",
            None,
            vec![ToolExchange { call, result }],
        ))
    }
    fn run(id: &str, status: &str, code: i32) -> Arc<SessionEntry> {
        call(
            id,
            "shell",
            json!({"command":"npm test"}),
            Some(
                json!({"command":"npm test","cwd":"pkg","status":status,"exit_code":code,
            "stderr":{"text":"failure details\nAssertionError: expected 0","spill":{"path":"err.log"}}}),
            ),
        )
    }
    #[test]
    fn retained_child_receipts_stay_bounded_and_keep_the_latest_check() {
        let entries: Vec<_> = (0..32)
            .map(|i| run(&format!("check-{i}"), "failed", 1))
            .collect();
        let child = ChildReceipts::from_evidence(TaskEvidence::from_entries(&entries));
        let value = serde_json::to_value(child).unwrap();
        let compact = ChildReceipts::compact(&value);
        assert!(crate::tool::details::storage_size(&compact) <= 8 * 1024);
        assert_eq!(compact["limited"], true);
        let commands = compact["commands"].as_array().unwrap();
        assert_eq!(commands.last().unwrap()["source"]["call_id"], "check-31");
    }

    #[test]
    fn delegated_checks_keep_their_order_scope_and_parent_dispatch() {
        let edit = |id| {
            call(
                id,
                "write_file",
                json!({"path":"real.rs"}),
                Some(json!({"edit":{"path":"real.rs"}})),
            )
        };
        let child = TaskEvidence::from_entries(&[
            run("red", "failed", 1),
            edit("edit"),
            run("green", "completed", 0),
        ]);
        let real = json!({"agent_id":"child-1", "status":"failed", "child_receipts": ChildReceipts::from_evidence(child)});
        let dispatch = call(
            "dispatch",
            "agent",
            json!({"task":"fix it"}),
            Some(crate::tool::details::compact_details(&real)),
        );
        let fabricated = call(
            "prose",
            "agent",
            json!({"child_receipts":real["child_receipts"]}),
            Some(json!({"structured":{"changes":["invented.rs"]}})),
        );
        let task = TaskEvidence::from_entries(&[
            run("parent", "completed", 0),
            dispatch.clone(),
            fabricated,
        ]);
        assert_eq!(task.edits.len(), 1);
        assert_eq!(task.edits[0].path, "real.rs");
        assert_eq!(task.commands.len(), 3);
        assert!(task.commands[0].later_edit && task.commands[1].later_edit);
        assert!(!task.commands[2].later_edit);
        let source = &task.commands[2].source;
        let parent = source.parent_agent_call.as_ref().unwrap();
        assert_eq!(parent.agent_id, "child-1");
        assert_eq!(parent.entry_id, dispatch.id);
        assert_eq!(source.reference(), "dispatch/green");
        let later = TaskEvidence::from_entries(&[dispatch, edit("parent-edit")]);
        assert!(later.commands.iter().all(|cmd| cmd.later_edit));
    }

    #[test]
    fn task_evidence_orders_check_attempts_and_preserves_their_scope_and_source() {
        let red = run("red", "failed", 1);
        let edit = call(
            "edit",
            "apply_patch",
            json!({"path":"cli.js"}),
            Some(json!({"edit":{"path":"cli.js"}})),
        );
        let unknown = call("lost", "write_file", json!({"path":"receipt.js"}), None);
        let task = TaskEvidence::from_entries(&[red, edit, run("green", "completed", 0), unknown]);
        assert_eq!(task.commands.len(), 2);
        assert_eq!(task.commands[0].exit_code, Some(1));
        assert_eq!(
            task.commands[0].diagnostic.as_deref(),
            Some("AssertionError: expected 0")
        );
        assert_eq!(task.commands[0].logs, ["err.log"]);
        assert!(task.commands[0].later_edit);
        let green = task.latest_check().unwrap();
        assert_eq!(
            (green.cwd.as_str(), green.status.as_str(), green.later_edit),
            ("pkg", "completed", false)
        );
        assert_eq!(task.edits[0].path, "cli.js");
        assert_eq!(task.unknown_calls[0].call_id, "lost");
        assert_eq!(task.unknown_calls[0].target.as_deref(), Some("receipt.js"));
        assert!(!is_check("npm test | tail -10", true));
        assert!(is_check("cargo test -p api filtered_name", false));
    }

    #[test]
    fn narrower_or_unstarted_checks_do_not_clear_a_full_suite_failure() {
        let attempted = |id: &str, command: &str, status: &str, exit: Option<i64>| {
            call(
                id,
                "shell",
                json!({"command":command,"verification":true}),
                Some(json!({"cwd":"pkg","status":status,"exit_code":exit,"tree_before":"v1"})),
            )
        };
        let mut task = TaskEvidence::from_entries(&[
            Arc::new(SessionEntry::user("migrate the API")),
            run("red", "failed", 1),
            attempted("part", "node --test unit.js", "completed", Some(0)),
            attempted("refused", "./acceptance", "denied", None),
            attempted("interrupted", "./integration", "cancelled", None),
            Arc::new(SessionEntry::user("keep labels")),
        ]);
        task.current_tree = Some("v1".into());
        task.update_pending_checks();
        let pending: Vec<_> = task
            .pending_checks
            .iter()
            .map(|p| {
                (
                    task.commands[p.command_index].source.call_id.as_str(),
                    p.reason.as_str(),
                )
            })
            .collect();
        assert_eq!(
            pending,
            [
                ("interrupted", "interrupted"),
                ("refused", "not_run"),
                ("red", "failed")
            ]
        );
        let note = task.handoff_note().unwrap();
        for expected in ["migrate the API", "keep labels", "npm test", "interrupted"] {
            assert!(note.contains(expected), "{note}");
        }
        task.current_tree = Some("v2".into());
        task.update_pending_checks();
        assert!(
            task.pending_checks
                .iter()
                .any(|p| p.command_index == 1 && p.reason == "worktree_changed")
        );
        let prose_only = TaskEvidence::from_entries(&[Arc::new(SessionEntry::assistant(
            "All checks passed.",
            None,
            Vec::new(),
        ))]);
        assert!(prose_only.latest_check().is_none());
    }

    #[test]
    fn an_unchanged_write_keeps_a_check_current_and_a_long_scope_stays_distinct() {
        let long = format!("cargo test {}", "x".repeat(1024));
        let check = |suffix: &str, status: &str, code: i32| {
            call(
                suffix,
                "shell",
                json!({"command":format!("{long}{suffix}")}),
                Some(json!({"status":status,"exit_code":code,"tree_before":"v1"})),
            )
        };
        let mut task = TaskEvidence::from_entries(&[
            check("1", "failed", 1),
            check("2", "completed", 0),
            call(
                "same",
                "write_file",
                json!({"path":"a"}),
                Some(json!({"unchanged":true})),
            ),
        ]);
        task.current_tree = Some("v1".into());
        task.update_pending_checks();
        assert!(task.limited && task.edits.is_empty() && !task.commands[1].later_edit);
        assert_eq!(task.pending_checks.len(), 1);
        assert_eq!(task.pending_checks[0].command_index, 0);
    }

    #[test]
    fn a_wrapped_test_suggests_a_rerun_until_a_later_standalone_receipt() {
        for compound in ["npm test 2>&1 | tail -20", "npm test; echo \"EXIT=$?\""] {
            assert_eq!(wrapped_check(compound), Some("npm test"));
            let wrapped = call(
                "pipeline",
                "shell",
                json!({"command": compound}),
                Some(json!({"cwd":"pkg","status":"completed","exit_code":0})),
            );
            let task = TaskEvidence::from_entries(&[run("red", "failed", 1), wrapped.clone()]);
            assert!(!task.commands[1].check);
            assert_eq!(task.pending_checks[0].reason, "wrapped_command");
            assert_eq!(task.pending_checks[1].reason, "failed");
            let mut task = TaskEvidence::from_entries(&[wrapped, run("green", "completed", 0)]);
            task.commands[1].tree_before = Some("same".into());
            task.current_tree = Some("same".into());
            task.update_pending_checks();
            assert!(task.pending_checks.is_empty());
        }
        for simple in [
            "npm test",
            "npm test;",
            "echo 'npm test | tail'",
            "node --test 'a|b'",
        ] {
            assert_eq!(wrapped_check(simple), None);
        }
    }

    #[test]
    fn task_evidence_job_polls_keep_launch_order_and_later_edits() {
        let job = |id, action, state| {
            call(
                id,
                "job",
                json!({"action":action}),
                Some(json!({"command":"npm test","cwd":".","job_id":"one","status":state})),
            )
        };
        let task = TaskEvidence::from_entries(&[
            job("start", "start", "running"),
            call("edit", "write_file", json!({"path":"a"}), Some(Value::Null)),
            run("other", "completed", 0),
            job("poll", "status", "timed_out"),
        ]);
        assert_eq!(task.commands.len(), 2);
        assert!(task.commands[0].later_edit);
        assert_eq!(task.commands[0].status, "timed_out");
        assert_eq!(task.commands[0].source.call_id, "poll");
        assert_eq!(task.commands[1].source.call_id, "other");
    }

    #[test]
    fn a_later_page_of_job_output_preserves_the_failure_and_original_log() {
        let start = call(
            "start",
            "job",
            json!({"action":"start","command":"npm test"}),
            Some(
                json!({"command":"npm test","job_id":"one","status":"running","tree_before":"before"}),
            ),
        );
        let failed = call(
            "failed",
            "job",
            json!({"action":"status","job_id":"one"}),
            Some(
                json!({"command":"npm test","job_id":"one","status":"failed","exit_code":1,
                "stderr":{"text":"AssertionError: label","spill":{"path":"full.log"}}}),
            ),
        );
        let page = call(
            "page",
            "job",
            json!({"action":"tail","job_id":"one","start_byte":0}),
            Some(
                json!({"command":"npm test","job_id":"one","status":"failed","exit_code":1,
                "output_page":{"text":"earlier output"}}),
            ),
        );
        let task = TaskEvidence::from_entries(&[start, failed, page]);
        let check = task.latest_check().unwrap();
        assert_eq!(check.source.call_id, "page");
        assert_eq!(check.tree_before.as_deref(), Some("before"));
        assert_eq!(check.diagnostic.as_deref(), Some("AssertionError: label"));
        assert_eq!(check.logs, ["full.log"]);
    }

    #[test]
    fn refused_rerun_keeps_the_previous_exit_and_failure_excerpt_in_the_model_handoff() {
        let refused = call(
            "refused",
            "shell",
            json!({"command":"npm test"}),
            Some(json!({"cwd":"pkg","status":"denied"})),
        );
        let task = TaskEvidence::from_entries(&[run("red", "failed", 1), refused]);
        assert_eq!(task.latest_check().unwrap().source.call_id, "refused");
        let last = task.prior_check_with_exit().unwrap();
        assert_eq!(last.source.call_id, "red");
        assert_eq!(last.exit_code, Some(1));
        assert_eq!(task.pending_checks[0].reason, "not_run");
        let note = task.handoff_note().unwrap();
        assert!(
            note.contains("previous_check_with_exit")
                && note.contains("AssertionError: expected 0")
        );
    }
}
