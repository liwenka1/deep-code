//! Terminal projection of the same session evidence returned to scripts.
use deep_code_agent::{CommandEvidence, Lang, TaskEvidence};

pub(crate) fn resumed(
    record: &deep_code_agent::SessionRecord,
    lang: Lang,
) -> Option<crate::history::HistoryCell> {
    let task = TaskEvidence::from_entries(&record.entries);
    if task.edits.is_empty()
        && task.commands.is_empty()
        && task.unknown_calls.is_empty()
        && !task.limited
    {
        return None;
    }
    Some(crate::history::HistoryCell::system(render(
        &task, lang, false,
    )))
}

pub(crate) fn render(task: &TaskEvidence, lang: Lang, full: bool) -> String {
    let zh = lang == Lang::Zh;
    let mut lines = Vec::new();
    if full {
        if let Some(base) = &task.baseline {
            lines.push(format!(
                "{} {} · tree {}",
                if zh { "会话起点" } else { "Session start" },
                base.head.as_deref().unwrap_or("unborn"),
                base.tree
            ));
            lines.push(format!(
                "{} {}",
                if zh {
                    "起点已有改动"
                } else {
                    "Initially dirty"
                },
                if base.dirty_paths.is_empty() {
                    "∅".into()
                } else {
                    base.dirty_paths.join(", ")
                }
            ));
            if base.paths_truncated {
                lines.push("…".into());
            }
        } else {
            lines.push(
                if zh {
                    "起点工作树未记录。"
                } else {
                    "Initial worktree unavailable."
                }
                .into(),
            );
        }

        lines.push(if zh { "用户要求" } else { "User requests" }.into());
        lines.extend(task.requests.iter().map(|r| format!("  {r}")));
        lines.push(
            if zh {
                "文件工具记录的写入"
            } else {
                "Recorded file writes"
            }
            .into(),
        );
        lines.extend(
            task.edits
                .iter()
                .map(|e| format!("  {} · {}", e.path, e.source.reference())),
        );
        lines.extend(
            task.commands
                .iter()
                .map(|cmd| command_line(cmd, task.current_tree.as_deref(), zh, true)),
        );
    } else if let Some(cmd) = task.latest_check().or(task.commands.last()) {
        lines.push(command_line(cmd, task.current_tree.as_deref(), zh, false));
        if let Some(previous) = task.prior_check_with_exit() {
            lines.push(
                if zh {
                    "上一次取得退出码的检查"
                } else {
                    "Previous check with an exit code"
                }
                .into(),
            );
            lines.push(command_line(
                previous,
                task.current_tree.as_deref(),
                zh,
                false,
            ));
        }
    }
    if !task.pending_checks.is_empty() {
        lines.push(
            if zh {
                "待核实的检查范围"
            } else {
                "Checks needing follow-up"
            }
            .into(),
        );
        let visible = if full { task.pending_checks.len() } else { 3 };
        for pending in task.pending_checks.iter().take(visible) {
            let cmd = &task.commands[pending.command_index];
            lines.push(format!(
                "  {} · {} · {}",
                cmd.cwd,
                cmd.suggested_check.as_deref().unwrap_or(&cmd.command),
                follow_up(&pending.reason, zh)
            ));
        }
        if task.pending_checks.len() > visible {
            lines.push(format!(
                "  +{} · /handoff",
                task.pending_checks.len() - visible
            ));
        }
    }
    if task.latest_check().is_none() {
        lines.push(
            if zh {
                "当前记录中没有识别到独立运行的检查命令。"
            } else {
                "No standalone check identified in the available record."
            }
            .into(),
        );
    }
    for call in &task.unknown_calls {
        lines.push(format!(
            "{} · {} {} · {}",
            if zh {
                "结果未知，先核实工作区再重试"
            } else {
                "Outcome unknown. Inspect the workspace before retrying"
            },
            call.tool,
            call.reference(),
            call.target.as_deref().unwrap_or("?")
        ));
    }
    if task.limited {
        lines.push(
            if zh {
                "此视图只含部分记录。完整工具记录见会话导出。"
            } else {
                "Partial view. See the session export for original exchanges."
            }
            .into(),
        );
    }
    if !full {
        lines.push("/handoff".into());
    }
    lines.join("\n")
}

fn follow_up(reason: &str, zh: bool) -> &str {
    match reason {
        "wrapped_command" if zh => "只取得组合命令的退出码，单独运行此检查",
        "wrapped_command" => "run this check alone to obtain its exit status",
        "failed" if zh => "查看失败行，修复后重跑",
        "failed" => "inspect the failure and rerun",
        "not_run" if zh => "未启动，核对执行条件",
        "not_run" => "did not start. Check execution conditions",
        "interrupted" if zh => "已中断，需重跑",
        "interrupted" => "interrupted. Rerun the check",
        "last_seen_running" if zh => "上次仍在运行，核实作业状态",
        "last_seen_running" => "last seen running. Inspect the job",
        "later_edit" | "worktree_changed" if zh => "工作区有后续改动，需复验",
        "later_edit" | "worktree_changed" => "workspace changed. Rerun the check",
        "version_unconfirmed" if zh => "版本未核实，确认当前工作区",
        "version_unconfirmed" => "inspect current source version",
        _ if zh => "结果未知，先核实执行记录",
        _ => "inspect the original exchange",
    }
}

fn command_line(cmd: &CommandEvidence, current: Option<&str>, zh: bool, full: bool) -> String {
    let mut line = format!(
        "{} · {} · {} · {}",
        if cmd.check {
            if zh { "检查" } else { "Check" }
        } else if zh {
            "命令"
        } else {
            "Command"
        },
        cmd.status,
        cmd.cwd,
        cmd.command
    );
    if let Some(code) = cmd.exit_code {
        line.push_str(&format!(" · exit {code}"));
    }
    if full {
        line.push_str(&format!(" · call {}", cmd.source.reference()));
    }
    if let Some(tree) = &cmd.tree_before {
        line.push_str(&format!(
            " · tree {}",
            tree.chars().take(12).collect::<String>()
        ));
    }
    if cmd.later_edit
        || matches!((cmd.tree_before.as_deref(), current), (Some(a), Some(b)) if a != b)
    {
        line.push_str(if zh {
            " · 后来有编辑，需复验"
        } else {
            " · edited afterwards. Recheck"
        });
    }
    if cmd.check && (cmd.tree_before.is_none() || current.is_none()) && cmd.exit_code.is_some() {
        line.push_str(if zh {
            " · 版本未核实"
        } else {
            " · source version unconfirmed"
        });
    }
    if let Some(diagnostic) = &cmd.diagnostic {
        line.push_str(&format!("\n  {diagnostic}"));
    }
    for log in &cmd.logs {
        line.push_str(&format!("\n  {log}"));
    }
    line
}
