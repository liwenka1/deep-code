//! Terminal projection of the same session evidence returned to scripts.
use deep_code_agent::{CommandEvidence, Lang, TaskEvidence};

pub(crate) fn render(task: &TaskEvidence, lang: Lang, full: bool) -> String {
    let zh = lang == Lang::Zh;
    let mut lines = Vec::new();
    if full {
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
                .map(|e| format!("  {} · {}", e.path, e.source.call_id)),
        );
        lines.extend(task.commands.iter().map(|cmd| command_line(cmd, zh)));
    } else if let Some(cmd) = task.latest_check().or(task.commands.last()) {
        lines.push(command_line(cmd, zh));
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
            "{} · {} {}",
            if zh {
                "结果未知，先核实工作区再重试"
            } else {
                "Outcome unknown; inspect workspace before retry"
            },
            call.tool,
            call.call_id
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

fn command_line(cmd: &CommandEvidence, zh: bool) -> String {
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
    if cmd.later_edit {
        line.push_str(if zh {
            " · 后来有编辑，需复验"
        } else {
            " · edited afterwards; recheck"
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
