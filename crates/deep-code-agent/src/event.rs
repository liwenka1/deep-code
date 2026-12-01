use serde::{Deserialize, Serialize};

use crate::model::{StreamChunk, ToolCallDelta, Usage};

/// Provider-stream events. These are produced by an [`crate::LlmClient`] and
/// represent only what comes back from the model API. Approval requests and
/// tool results are *not* provider events; they are synthesized by the agent
/// runtime — see [`crate::runtime::RuntimeEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolCallDelta {
        delta: ToolCallDelta,
    },
    /// One choice reported its provider finish_reason.
    Finish {
        reason: String,
    },
    /// A usage snapshot for the request, possibly sent after its finish reason.
    Usage {
        usage: Usage,
    },
    /// Malformed response metadata. Drain the remaining frames for usage.
    InvalidResponse {
        detail: String,
    },
    Error {
        message: String,
    },
}

impl AgentEvent {
    #[must_use]
    pub fn finish(reason: impl Into<String>) -> Self {
        Self::Finish {
            reason: reason.into(),
        }
    }
}

#[must_use]
pub fn chunk_to_events(chunk: StreamChunk) -> Vec<AgentEvent> {
    let mut events = Vec::new();

    // This client requests one choice. A finish from an alternative must
    // never authorize calls accumulated for choice zero.
    if chunk.choices.len() > 1 || chunk.choices.iter().any(|choice| choice.index != 0) {
        events.push(AgentEvent::InvalidResponse {
            detail: "expected a single model choice at index 0".into(),
        });
    }
    for choice in chunk.choices.into_iter().filter(|choice| choice.index == 0) {
        if let Some(delta) = choice.delta {
            if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
                events.push(AgentEvent::TextDelta { text });
            }

            if let Some(text) = delta.reasoning_content.filter(|text| !text.is_empty()) {
                events.push(AgentEvent::ReasoningDelta { text });
            }

            if let Some(tool_calls) = delta.tool_calls {
                events.extend(
                    tool_calls
                        .into_iter()
                        .map(|delta| AgentEvent::ToolCallDelta { delta }),
                );
            }
        }

        if let Some(reason) = choice.finish_reason {
            events.push(AgentEvent::finish(reason));
        }
    }
    if let Some(usage) = chunk.usage {
        events.push(AgentEvent::Usage { usage });
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChatChoice, ChoiceDelta};

    #[test]
    fn chunk_preserves_text_finish_and_usage() {
        let chunk = StreamChunk {
            choices: vec![ChatChoice {
                index: 0,
                delta: Some(ChoiceDelta {
                    content: Some("hello".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                }),
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(Usage {
                total_tokens: Some(3),
                ..Usage::default()
            }),
        };

        assert_eq!(
            chunk_to_events(chunk),
            vec![
                AgentEvent::TextDelta {
                    text: "hello".to_string()
                },
                AgentEvent::finish("stop"),
                AgentEvent::Usage {
                    usage: Usage {
                        total_tokens: Some(3),
                        ..Usage::default()
                    }
                }
            ]
        );
    }

    #[test]
    fn conflicting_reasons_survive_the_decoder_with_one_request_usage() {
        let finished = |reason: &str| ChatChoice {
            index: 0,
            delta: None,
            finish_reason: Some(reason.into()),
        };
        let usage = Usage {
            total_tokens: Some(5),
            ..Usage::default()
        };
        let chunk = StreamChunk {
            choices: vec![finished("stop"), finished("length")],
            usage: Some(usage.clone()),
        };
        assert_eq!(
            chunk_to_events(chunk),
            [
                AgentEvent::InvalidResponse {
                    detail: "expected a single model choice at index 0".into()
                },
                AgentEvent::finish("stop"),
                AgentEvent::finish("length"),
                AgentEvent::Usage { usage }
            ]
        );
    }
}
