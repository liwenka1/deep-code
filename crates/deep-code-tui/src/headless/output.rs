//! Result rendering for headless runs — the `--output-format` surface.
//!
//! Three formats, three consumers:
//! - `text`: humans and shell pipes; stdout carries the answer, nothing else.
//! - `json`: automation that wants one summary object (the bot workflow reads
//!   `.result` / `.reasoning`). The README documents the current field set.
//! - `stream-json`: NDJSON of the same envelopes the SSE server sends, so jq
//!   paths (`.item.kind`, `.item.payload.text`) work unchanged against both.
//!   Observation `content` fields are ordered text/image arrays; execution
//!   details contain separate `stdout`/`stderr` stream snapshots. The final
//!   report's `result` remains the assistant's text answer. Print-mode input
//!   accepts text only; image assets in events come from tool observations.

use std::io::Write;

use deep_code_agent::{CostEstimate, RuntimeEvent, TurnTelemetry, Usage, now_ms};
use deep_code_runtime::EnvelopeStream;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

impl OutputFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            "stream-json" => Some(Self::StreamJson),
            _ => None,
        }
    }
}

/// Final machine-readable summary of a headless run. Also emitted as the
/// last `print.result` envelope in `stream-json`, so streaming consumers get
/// the same totals without re-deriving them from deltas.
#[derive(Debug, Serialize)]
pub(crate) struct PrintReport {
    /// Observations from the session's recorded exchanges.
    pub task: deep_code_agent::TaskEvidence,
    /// `finished` | `incomplete` | `cancelled` | `timeout` | `error`.
    pub status: &'static str,
    /// The turn's answer (empty unless `status == "finished"`).
    pub result: String,
    /// Whole-turn reasoning text ("" when the model emitted none).
    pub reasoning: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Gated calls auto-denied by the autonomous posture.
    pub denied_approvals: u32,
    pub duration_ms: u64,
    /// Turn cost, duplicated out of `telemetry` because it is the one number
    /// every consumer wants and the telemetry blob is large.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TurnTelemetry>,
}

pub(crate) fn report_to_json(report: &PrintReport) -> String {
    serde_json::to_string(report).unwrap_or_else(|error| {
        format!(r#"{{"status":"error","error":"report serialization failed: {error}"}}"#)
    })
}

pub(super) fn encode_report(
    report: &PrintReport,
    format: OutputFormat,
    emitter: Option<NdjsonEmitter<Vec<u8>>>,
) -> Vec<u8> {
    match format {
        OutputFormat::Json => format!("{}\n", report_to_json(report)).into_bytes(),
        OutputFormat::StreamJson => {
            let mut emitter = emitter.unwrap_or_else(NdjsonEmitter::for_print);
            if let Ok(payload) = serde_json::to_value(report) {
                emitter.manual("print.result", payload);
                emitter.take_pending()
            } else {
                Vec::new()
            }
        }
        OutputFormat::Text if !report.result.is_empty() => {
            format!("{}\n", report.result).into_bytes()
        }
        OutputFormat::Text => Vec::new(),
    }
}

/// NDJSON emitter: one SSE-shaped envelope per line, flushed per line so a
/// piped consumer sees events as they happen rather than on process exit.
pub(crate) struct NdjsonEmitter<W: Write> {
    envelopes: EnvelopeStream,
    out: W,
}

impl<W: Write> NdjsonEmitter<W> {
    pub(crate) fn new(thread_id: String, out: W) -> Self {
        Self {
            envelopes: EnvelopeStream::new(thread_id),
            out,
        }
    }

    pub(crate) fn event(&mut self, event: &RuntimeEvent) {
        let envelope = self.envelopes.event(event);
        self.write_line(serde_json::to_string(&envelope));
    }

    pub(crate) fn manual(&mut self, kind: &str, payload: Value) {
        let envelope = self.envelopes.manual(kind.to_string(), payload);
        self.write_line(serde_json::to_string(&envelope));
    }

    fn write_line(&mut self, line: Result<String, serde_json::Error>) {
        // A broken pipe here means the consumer went away; there is nowhere
        // better to report it, and the drive loop finishes regardless.
        if let Ok(line) = line {
            let _ = writeln!(self.out, "{line}");
            let _ = self.out.flush();
        }
    }
}

impl NdjsonEmitter<Vec<u8>> {
    pub(super) fn for_print() -> Self {
        Self::new(format!("print_{}", now_ms()), Vec::new())
    }

    pub(crate) fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deep_code_agent::{RuntimeEvent, TurnId};
    use deep_code_runtime::RuntimeEnvelope;

    #[test]
    fn output_format_parses_exact_labels_only() {
        assert_eq!(OutputFormat::parse("text"), Some(OutputFormat::Text));
        assert_eq!(OutputFormat::parse("json"), Some(OutputFormat::Json));
        assert_eq!(
            OutputFormat::parse("stream-json"),
            Some(OutputFormat::StreamJson)
        );
        assert_eq!(OutputFormat::parse("JSON"), None);
        assert_eq!(OutputFormat::parse("ndjson"), None);
    }

    #[test]
    fn ndjson_lines_are_sse_envelopes_with_monotonic_seq() {
        let mut buffer = Vec::new();
        {
            let mut emitter = NdjsonEmitter::new("print_test".to_string(), &mut buffer);
            emitter.manual("user.message", serde_json::json!({
                "content": deep_code_agent::Content::<deep_code_agent::ImageAsset>::from_text("hi")
            }));
            emitter.event(&RuntimeEvent::AssistantDelta {
                turn_id: TurnId("turn_test_0".to_string()),
                text: "hello".to_string(),
            });
        }

        let text = String::from_utf8(buffer).unwrap();
        let envelopes: Vec<RuntimeEnvelope> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("every line is one envelope"))
            .collect();
        assert_eq!(envelopes.len(), 2);
        assert_eq!(envelopes[0].item.kind, "user.message");
        assert_eq!(envelopes[0].seq, 1);
        assert_eq!(envelopes[0].item.payload["content"][0]["text"], "hi");
        // Same contract the bot's jq depends on for SSE: `.item.payload.text`.
        assert_eq!(envelopes[1].item.kind, "assistant.delta");
        assert_eq!(envelopes[1].seq, 2);
        assert_eq!(
            envelopes[1]
                .item
                .payload
                .get("text")
                .and_then(Value::as_str),
            Some("hello")
        );
    }

    #[test]
    fn report_serializes_contract_fields_and_omits_absent_ones() {
        let report = PrintReport {
            status: "finished",
            task: Default::default(),
            result: "answer".to_string(),
            reasoning: String::new(),
            error: None,
            session_id: Some("session_1_0".to_string()),
            denied_approvals: 2,
            duration_ms: 1234,
            cost: None,
            usage: None,
            telemetry: None,
        };
        let value: Value = serde_json::from_str(&report_to_json(&report)).unwrap();
        assert_eq!(value["status"], "finished");
        assert_eq!(value["result"], "answer");
        assert_eq!(value["reasoning"], "");
        assert_eq!(value["denied_approvals"], 2);
        assert_eq!(value["session_id"], "session_1_0");
        assert!(value.get("error").is_none(), "absent error must be omitted");
        assert!(value.get("cost").is_none());
    }

    #[test]
    fn ndjson_keeps_content_arrays_execution_details_and_image_omission_reports() {
        use deep_code_agent::{
            Content, ContentBlock, ImageAsset, ImageDelivery, ImageFormat, ToolCallId, ToolResult,
        };
        let mut emitter = NdjsonEmitter::new("print_test".into(), Vec::new());
        let mut result = ToolResult::success(
            "call",
            "read_file",
            Content::new(vec![
                ContentBlock::Text {
                    text: "screenshot".into(),
                },
                ContentBlock::Image {
                    image: ImageAsset {
                        workspace: "/workspace".into(),
                        digest: "a".repeat(64),
                        format: ImageFormat::Png,
                        bytes: 70,
                    },
                },
            ]),
        );
        result.details = Some(serde_json::json!({
            "stdout": { "text": "out", "capture_complete": true },
            "stderr": { "text": "err", "capture_complete": false, "read_error": "read failed" }
        }));
        emitter.event(&RuntimeEvent::ToolCallFinished {
            turn_id: Some(TurnId("turn".into())),
            tool_call_id: ToolCallId("call".into()),
            result,
        });
        emitter.event(&RuntimeEvent::ImageRequestPrepared {
            turn_id: TurnId("turn".into()),
            model: "text-only".into(),
            images: vec![ImageDelivery {
                observation_id: Some("fixture-observation".into()),
                message_index: 2,
                block_index: 1,
                call_id: Some("call".into()),
                image: "asset.png".into(),
                included: false,
                reason: Some("image not sent".into()),
            }],
        });
        let text = String::from_utf8(emitter.take_pending()).unwrap();
        let envelopes: Vec<RuntimeEnvelope> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let result = &envelopes[0].item.payload["result"];
        assert!(result["content"].is_array());
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(result["details"]["stderr"]["read_error"], "read failed");
        assert_eq!(envelopes[1].item.kind, "image.request_prepared");
        assert_eq!(envelopes[1].item.payload["images"][0]["included"], false);
        assert!(!text.contains("base64"));
    }
}
