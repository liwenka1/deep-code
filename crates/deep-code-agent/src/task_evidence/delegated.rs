//! Observations returned by the built-in agent tool. The child's written
//! report is display content and does not participate in this projection.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCallSource {
    pub agent_id: String,
    pub entry_id: String,
    pub call_id: String,
    pub turn_id: Option<TurnId>,
}

impl CallSource {
    /// Locate a child call through the dispatch retained in the parent session.
    #[must_use]
    pub fn reference(&self) -> String {
        self.parent_agent_call.as_ref().map_or_else(
            || self.call_id.clone(),
            |parent| format!("{}/{}", parent.call_id, self.call_id),
        )
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ChildReceipts {
    edits: Vec<EditEvidence>,
    commands: Vec<CommandEvidence>,
    unknown_calls: Vec<CallSource>,
    had_edits: bool,
    limited: bool,
}

impl ChildReceipts {
    pub(crate) fn from_evidence(child: TaskEvidence) -> Self {
        Self {
            had_edits: !child.edits.is_empty(),
            limited: child.limited,
            edits: child.edits,
            commands: child.commands,
            unknown_calls: child.unknown_calls,
        }
    }

    /// Trim only the retained preview. The normal tool-details spill preserves
    /// the larger original. Keep the newest receipts in each category.
    pub(crate) fn compact(value: &Value) -> Value {
        const BUDGET: usize = 8 * 1024;
        let mut compact = value.clone();
        while crate::tool::details::storage_size(&compact) > BUDGET {
            let longest = ["commands", "edits", "unknown_calls"]
                .into_iter()
                .filter_map(|key| Some((key, compact[key].as_array()?.len())))
                .max_by_key(|&(_, len)| len);
            let Some((key, len @ 1..)) = longest else {
                return serde_json::json!({"edits":[],"commands":[],"unknown_calls":[],"had_edits":value["had_edits"] == true,"limited":true});
            };
            compact[key]
                .as_array_mut()
                .expect("selected array")
                .drain(..len.div_ceil(2));
            compact["limited"] = true.into();
        }
        compact
    }
}

impl TaskEvidence {
    pub(super) fn observe_agent(&mut self, details: &Value, dispatch: CallSource) {
        let Some(agent_id) = details["agent_id"].as_str() else {
            return;
        };
        let Some(value) = details.get("child_receipts") else {
            self.limited |= details["steps"].as_u64().unwrap_or_default() > 0;
            return;
        };
        let Ok(child) = ChildReceipts::deserialize(value) else {
            self.limited = true;
            return;
        };
        let parent = AgentCallSource {
            agent_id: agent_id.into(),
            entry_id: dispatch.entry_id,
            call_id: dispatch.call_id,
            turn_id: dispatch.turn_id,
        };
        if child.had_edits || !child.edits.is_empty() {
            for command in &mut self.commands {
                command.later_edit = true;
            }
        }
        self.limited |= child.limited;
        for mut edit in child.edits {
            edit.source.parent_agent_call = Some(parent.clone());
            push_recent(&mut self.edits, edit, &mut self.limited);
        }
        // The child has already ordered its own commands and marked earlier
        // checks stale when it edited. Preserve that ordering across dispatch.
        for mut command in child.commands {
            command.source.parent_agent_call = Some(parent.clone());
            push_recent(&mut self.commands, command, &mut self.limited);
        }
        for mut unknown in child.unknown_calls {
            unknown.parent_agent_call = Some(parent.clone());
            push_recent(&mut self.unknown_calls, unknown, &mut self.limited);
        }
    }
}
