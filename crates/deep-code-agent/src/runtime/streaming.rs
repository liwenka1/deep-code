//! Provider stream acquisition and robustness guards.
//!
//! This module owns everything between "we want a model stream" and "the turn
//! loop consumes `AgentEvent`s": open-phase retry with
//! exponential backoff, transparent re-open before any content arrived,
//! per-chunk stall timeout, a total stream deadline, and a cumulative size
//! guard. The turn loop only calls [`AgentRuntime::open_turn_stream`] and then
//! drives [`GuardedStream::next`].
//!
//! Opening retries transient API and transport errors with backoff.
//! Transient errors can re-open the same request before the first content arrives.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::time::Instant;

use crate::client::{AgentEventStream, LlmClient};
use crate::error::{AgentError, AgentResult};
use crate::event::AgentEvent;
use crate::model::{ChatRequest, Usage};
use crate::model_registry::supports_vision_for_model;
use crate::runtime::AgentRuntime;

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(4);

/// A provider stream wrapped with the turn's robustness guards.
///
/// `next()` is an inherent method (not the `Stream` trait) so the turn loop
/// keeps its `stream.next().await` shape. The returned future is drop-safe:
/// the caller's select-on-cancel aborts chunk waits and retry backoffs alike.
pub(super) struct GuardedStream {
    client: Arc<dyn LlmClient>,
    request: ChatRequest,
    images: Vec<crate::image::ImageDelivery>,
    inner: AgentEventStream,
    chunk_timeout: Duration,
    total_timeout: Duration,
    deadline: Instant,
    max_bytes: u64,
    bytes_seen: u64,
    retries_left: u32,
    retries_used: u32,
    backoff: Duration,
    any_content: bool,
    end: RequestEnd,
    finished: bool,
}

/// Metadata belongs to one request, including any frames between its finish
/// reason and the end of the transport.
#[derive(Default)]
struct RequestEnd {
    reason: Option<String>,
    conflict: Option<String>,
    has_tool_calls: bool,
    usage: Option<Usage>,
}

impl RequestEnd {
    fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Usage { usage } => {
                self.usage.get_or_insert_default().update_from(usage);
            }
            AgentEvent::Finish { reason } => match &self.reason {
                Some(first) if first != reason => {
                    self.conflict.get_or_insert_with(|| {
                        format!("conflicting finish_reason values: {first} and {reason}")
                    });
                }
                None => self.reason = Some(reason.clone()),
                _ => {}
            },
            AgentEvent::TextDelta { .. }
            | AgentEvent::ReasoningDelta { .. }
            | AgentEvent::ToolCallDelta { .. } => {
                self.has_tool_calls |= matches!(event, AgentEvent::ToolCallDelta { .. });
                if let Some(reason) = &self.reason {
                    self.conflict.get_or_insert_with(|| {
                        format!("model sent content after finish_reason={reason}")
                    });
                }
            }
            AgentEvent::InvalidResponse { detail } => {
                self.conflict.get_or_insert_with(|| detail.clone());
            }
            AgentEvent::Error { .. } => {}
        }
    }
}

impl GuardedStream {
    pub(super) fn has_finish_signal(&self) -> bool {
        self.end.reason.is_some() || self.end.conflict.is_some()
    }

    pub(super) fn finish_reason(&self) -> Result<&str, String> {
        if let Some(conflict) = &self.end.conflict {
            return Err(conflict.clone());
        }
        match (self.end.reason.as_deref(), self.end.has_tool_calls) {
            (None, _) => Err("the reply ended before the model sent finish_reason".into()),
            (Some("stop"), true) => Err("finish_reason=stop with pending tool calls".into()),
            (Some("tool_calls"), false) => Err("finish_reason=tool_calls without any calls".into()),
            (Some(reason), _) => Ok(reason),
        }
    }

    pub(super) fn take_usage(&mut self) -> Option<Usage> {
        self.end.usage.take()
    }

    pub(super) fn prepared_request(&self) -> &ChatRequest {
        &self.request
    }

    pub(super) fn image_deliveries(&self) -> &[crate::image::ImageDelivery] {
        &self.images
    }

    pub(super) async fn next(&mut self) -> Option<AgentResult<AgentEvent>> {
        if self.finished {
            return None;
        }
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                self.finished = true;
                return Some(Err(AgentError::StreamDeadlineExceeded {
                    seconds: self.total_timeout.as_secs(),
                }));
            }
            let until_deadline = self.deadline - now;
            let wait = self.chunk_timeout.min(until_deadline);

            match tokio::time::timeout(wait, self.inner.next()).await {
                Err(_elapsed) => {
                    self.finished = true;
                    // Classify by what actually expired: the total deadline
                    // wins ties so the message points at the right knob.
                    let error = if Instant::now() >= self.deadline {
                        AgentError::StreamDeadlineExceeded {
                            seconds: self.total_timeout.as_secs(),
                        }
                    } else {
                        AgentError::StreamStalled {
                            seconds: self.chunk_timeout.as_secs(),
                        }
                    };
                    return Some(Err(error));
                }
                Ok(None) => {
                    self.finished = true;
                    return None;
                }
                Ok(Some(Ok(event))) => {
                    self.any_content = true;
                    self.end.observe(&event);
                    self.bytes_seen += event_content_len(&event) as u64;
                    if self.bytes_seen > self.max_bytes {
                        self.finished = true;
                        return Some(Err(AgentError::StreamOverflow {
                            limit_bytes: self.max_bytes,
                        }));
                    }
                    return Some(Ok(event));
                }
                Ok(Some(Err(error))) => {
                    if self.any_content || !open_error_retriable(&error) {
                        self.finished = true;
                        return Some(Err(error));
                    }
                    match self.reopen(error).await {
                        Ok(()) => {}
                        Err(error) => {
                            self.finished = true;
                            return Some(Err(error));
                        }
                    }
                }
            }
        }
    }

    /// Total transparent retries used by this stream (open phase included).
    #[must_use]
    pub(super) fn retries_used(&self) -> u32 {
        self.retries_used
    }

    async fn reopen(&mut self, original: AgentError) -> AgentResult<()> {
        let mut last_error = original;
        while self.retries_left > 0 {
            self.retries_left -= 1;
            self.retries_used += 1;
            tokio::time::sleep(self.backoff).await;
            self.backoff = self.backoff.saturating_mul(2).min(MAX_BACKOFF);
            match self.client.stream_chat(self.request.clone()).await {
                Ok(stream) => {
                    self.inner = stream;
                    return Ok(());
                }
                Err(error) if !open_error_retriable(&error) => return Err(error),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }
}

impl AgentRuntime {
    /// Prepare images for the selected model and retry the prepared request.
    pub(super) async fn open_turn_stream(
        &self,
        request: ChatRequest,
        submissions: &[usize],
        cancel: &tokio_util::sync::CancellationToken,
    ) -> AgentResult<GuardedStream> {
        if !request
            .messages
            .iter()
            .any(|message| message.content.has_images())
        {
            return self.open_stream(request).await;
        }
        let accepted = supports_vision_for_model(&request.model).unwrap_or(true);
        let detail = self.config.vision_detail;
        let submissions = submissions.to_vec();
        let worker_cancel = cancel.child_token();
        let _cancel_on_drop = worker_cancel.clone().drop_guard();
        let prepared = tokio::task::spawn_blocking(move || {
            crate::image::prepare_request_images_cancellable(
                request,
                Some(detail),
                accepted,
                &submissions,
                &worker_cancel,
            )
        })
        .await
        .map_err(|error| AgentError::Attachment(error.to_string()))?
        .map_err(AgentError::Attachment)?;
        let mut stream = self.open_stream(prepared.request).await?;
        stream.images = prepared.images;
        Ok(stream)
    }

    /// Open a prepared turn or handover request, carrying the remaining retry
    /// budget into the stream. Dropping the future aborts any pending backoff.
    pub(super) async fn open_stream(&self, request: ChatRequest) -> AgentResult<GuardedStream> {
        let mut retries_left = self.config.stream_max_retries;
        let mut retries_used = 0u32;
        let mut backoff = INITIAL_BACKOFF;
        let inner = loop {
            match self.client.stream_chat(request.clone()).await {
                Ok(stream) => break stream,
                Err(error) if retries_left > 0 && open_error_retriable(&error) => {
                    retries_left -= 1;
                    retries_used += 1;
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
                }
                Err(error) => return Err(error),
            }
        };
        Ok(GuardedStream {
            client: Arc::clone(&self.client),
            request,
            images: Vec::new(),
            inner,
            chunk_timeout: self.config.stream_chunk_timeout,
            total_timeout: self.config.stream_total_timeout,
            deadline: Instant::now() + self.config.stream_total_timeout,
            max_bytes: self.config.stream_max_bytes,
            bytes_seen: 0,
            retries_left,
            retries_used,
            backoff,
            any_content: false,
            end: RequestEnd::default(),
            finished: false,
        })
    }
}

fn event_content_len(event: &AgentEvent) -> usize {
    match event {
        AgentEvent::TextDelta { text } | AgentEvent::ReasoningDelta { text } => text.len(),
        AgentEvent::ToolCallDelta { delta } => delta
            .function
            .as_ref()
            .and_then(|function| function.arguments.as_ref())
            .map_or(0, String::len),
        AgentEvent::Finish { reason } => reason.len(),
        AgentEvent::InvalidResponse { detail } => detail.len(),
        AgentEvent::Usage { .. } | AgentEvent::Error { .. } => 0,
    }
}

fn api_error_retriable(error: &AgentError) -> bool {
    match error {
        // DeepSeek recommends retrying HTTP 500 after a brief wait.
        AgentError::Api { status, .. } => matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504),
        _ => false,
    }
}

fn open_error_retriable(error: &AgentError) -> bool {
    api_error_retriable(error)
        || matches!(
            error,
            AgentError::Http(_) | AgentError::RequestTimeout { .. }
        )
}

#[cfg(test)]
#[path = "api_retriable_tests.rs"]
mod api_retriable_tests;
