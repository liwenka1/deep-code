use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::compaction::{
    CompactionPlan, HANDOVER_CUT_SHORT_NOTE, HANDOVER_SYSTEM_PROMPT, MAX_HANDOVER_SUMMARY_CHARS,
    apply_compaction, effective_compaction_threshold, handover_request, mechanical_summary,
    plan_compaction, plan_tool_compaction, should_compact,
};
use crate::echo_client::EchoClient;
use crate::event::AgentEvent;
use crate::message::Message;
use crate::model::ChatRequest;
use crate::reasoning::ReasoningEffortSetting;
use crate::runtime::event::{RuntimeEvent, TurnId, emit};
use crate::runtime::streaming::GuardedStream;
use crate::runtime::{AgentRuntime, CompactNowOutcome, CompactionReport};
use crate::session_entry::{EntryKind, SessionEntry};
use crate::text_util::truncate_chars;

fn matches_prefix(entries: &[Arc<SessionEntry>], prefix: &[Arc<SessionEntry>]) -> bool {
    entries.get(..prefix.len()).is_some_and(|current| {
        current
            .iter()
            .zip(prefix)
            .all(|(now, then)| Arc::ptr_eq(now, then))
    })
}

/// Wall-clock bound on the handover request, retries included. Generous — the
/// summarizer reads up to a few hundred thousand characters — but finite: a
/// provider that accepts the connection and goes silent must not park a
/// compaction (and the turn behind it) forever. What running out costs depends
/// on who asked; see [`Trigger`].
const HANDOVER_DEADLINE: Duration = Duration::from_secs(180);

/// Room for the longest summary the prompt allows (about 3000 CJK characters)
/// and for the reasoning the model does before it: DeepSeek counts reasoning
/// inside the completion, so a cap sized for the text alone cut long summaries
/// off mid-section. The output is also capped by chars after the fact.
const HANDOVER_MAX_TOKENS: u32 = 12_000;

/// What asked for a compaction. They differ in what may happen when the model
/// cannot deliver a summary — and none of them folds anything once the cancel
/// token has fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    /// `/compact`. A failure leaves the history as it was and says why; the
    /// user can run it again.
    Manual,
    /// The context crossed `compaction_threshold` before a model step. The
    /// request still fits the window, so the fold is optional: a failure skips
    /// it for the rest of the turn instead of writing the lossy kind.
    Threshold,
    /// This turn already folded. Only a substantial new run of tool results
    /// can justify a second handover.
    GrowingTurn,
    /// The persisted record is approaching a JSON size or entry-count limit.
    /// Preserve room to save even when the summarizer is unavailable.
    StoragePressure,
}

impl Trigger {
    fn plan(
        self,
        entries: &[Arc<SessionEntry>],
        active: Option<&TurnId>,
        threshold: u32,
    ) -> Option<CompactionPlan> {
        let task = active.or_else(|| {
            entries
                .iter()
                .rev()
                .find(|entry| {
                    entry.unsent.is_none() && matches!(entry.kind, EntryKind::User { .. })
                })
                .and_then(|entry| entry.turn_id.as_ref())
        });
        // Leave room between paid handovers. A low configured threshold can
        // already be occupied by the prompt, previous handover and recent
        // results, so even there require substantial fresh work on a repeat.
        let min_tokens = match self {
            // Storage can chunk the active turn. Only context pressure or
            // an explicit user request should shorten its tool history.
            Self::StoragePressure => return plan_compaction(entries, active),
            Self::Threshold => (threshold / 4).max(1024),
            Self::GrowingTurn => (threshold / 2).max(4096),
            Self::Manual => 1024,
        };
        let tools = task.and_then(|turn| plan_tool_compaction(entries, turn, min_tokens));
        match self {
            Self::GrowingTurn => tools,
            _ => tools.or_else(|| plan_compaction(entries, active)),
        }
    }
}

#[derive(Debug)]
pub(super) enum ThresholdFold {
    Applied(TurnId),
    Skipped(TurnId),
}

/// One applied compaction.
pub(super) struct Folded {
    pub archived_count: usize,
    pub summary: String,
    /// The model's summary ran into a length cap; the text ends with
    /// [`HANDOVER_CUT_SHORT_NOTE`].
    pub cut_short: bool,
}

/// How a compaction attempt ended. Every answer but `Applied` left the history
/// untouched.
pub(super) enum FoldOutcome {
    Applied(Folded),
    /// Nothing to archive.
    Nothing,
    /// No model to write the summary (the offline backend).
    Offline,
    /// The summarizer could not deliver and the trigger may not fall back.
    Failed(String),
    /// The cancel token fired first.
    Cancelled,
}

/// Why the summarizer did not deliver.
enum HandoverError {
    Offline,
    Cancelled,
    Failed(String),
}

/// The summarizer's text, and whether a length cap cut it short.
struct Handover {
    text: String,
    cut_short: bool,
}

impl AgentRuntime {
    /// Compact before a model step when either context tokens or the persisted
    /// record approaches its limit. After a successful fold, more work in the
    /// same turn can fill the window again. A failed handover waits for the
    /// next turn; storage pressure has its own fallback.
    ///
    /// `cancel` is the turn's token: an Esc while the summarizer writes ends
    /// the turn with nothing folded.
    pub(super) async fn maybe_compact(
        &self,
        model: &str,
        tx: &mpsc::UnboundedSender<RuntimeEvent>,
        cancel: &CancellationToken,
        turn_id: &TurnId,
    ) {
        let storage_pressure = if let Some(persistence) = &self.persistence {
            persistence.record.lock().await.approaching_storage_limit()
        } else {
            false
        };
        let trigger = {
            let state = self.state.lock().await;
            if storage_pressure
                && state.storage_compaction_tried.as_ref() != Some(turn_id)
                && plan_compaction(state.session.entries(), Some(turn_id)).is_some()
            {
                Trigger::StoragePressure
            } else if matches!(&state.threshold_fold, Some(ThresholdFold::Skipped(id)) if id == turn_id)
            {
                return;
            } else if should_compact(
                model,
                &state.session.wire_messages_for(Some(turn_id)),
                self.config.compaction_threshold,
            ) {
                if matches!(&state.threshold_fold, Some(ThresholdFold::Applied(id)) if id == turn_id)
                {
                    Trigger::GrowingTurn
                } else {
                    Trigger::Threshold
                }
            } else {
                return;
            }
        };
        let outcome = self
            .compact_session(model, trigger, Some(tx), None, cancel)
            .await;
        let mut state = self.state.lock().await;
        if state.current_turn_id.as_ref() == Some(turn_id) {
            if trigger == Trigger::StoragePressure {
                state.storage_compaction_tried = Some(turn_id.clone());
            }
            match outcome {
                FoldOutcome::Applied(_) => {
                    state.threshold_fold = Some(ThresholdFold::Applied(turn_id.clone()))
                }
                FoldOutcome::Failed(_) | FoldOutcome::Offline => {
                    state.threshold_fold = Some(ThresholdFold::Skipped(turn_id.clone()))
                }
                FoldOutcome::Nothing | FoldOutcome::Cancelled => {}
            }
        }
    }

    /// Compact now, threshold or not, because the user ran `/compact` — they
    /// often know something the estimate does not (that the last twenty turns
    /// were a dead end, or that a big task is about to start). `focus` is their
    /// own steer for the summary (`/compact keep the sandbox decisions`), if
    /// they gave one; `cancel` is theirs to fire.
    ///
    /// Only a summary the model wrote is ever applied here. Every other answer
    /// leaves the history exactly as it was — see [`CompactNowOutcome`].
    pub async fn compact_now(
        &self,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> CompactNowOutcome {
        let model = match self.config.resolved_model() {
            Ok(model) => model,
            Err(error) => return CompactNowOutcome::Failed(error.user_message(self.ui_lang())),
        };
        // Measured around the fold, and only here: the automatic path fires on
        // a threshold (so "did it buy anything" is not in question) and its
        // event carries no numbers to report them with.
        let tokens_before = self.context_tokens().await;
        match self
            .compact_session(model, Trigger::Manual, None, focus, cancel)
            .await
        {
            FoldOutcome::Applied(folded) => CompactNowOutcome::Folded(CompactionReport {
                archived_entries: folded.archived_count,
                summary: folded.summary,
                tokens_before,
                tokens_after: self.context_tokens().await,
                cut_short: folded.cut_short,
            }),
            FoldOutcome::Nothing => CompactNowOutcome::NothingToFold,
            FoldOutcome::Offline => CompactNowOutcome::Offline,
            FoldOutcome::Failed(reason) => CompactNowOutcome::Failed(reason),
            FoldOutcome::Cancelled => CompactNowOutcome::Cancelled,
        }
    }

    /// Estimated tokens in the model-visible context right now.
    async fn context_tokens(&self) -> u32 {
        let wire = self.state.lock().await.session.wire_messages();
        crate::compaction::estimate_token_count(&wire)
    }

    /// Fold history: ask the model for a handover summary of the archived
    /// range and replace the range with it. Storage pressure can also fold
    /// mechanically when the model cannot deliver.
    ///
    /// `tx` is `None` for a compaction no turn is running (`/compact`): its
    /// events have no turn stream to ride, so the caller renders the outcome
    /// itself rather than events nobody is listening for. With a stream, the
    /// start of the summarizer's wait, a fallback and a skipped fold are all
    /// announced on it.
    async fn compact_session(
        &self,
        model: &str,
        trigger: Trigger,
        tx: Option<&mpsc::UnboundedSender<RuntimeEvent>>,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> FoldOutcome {
        let (entries, active_turn) = {
            let state = self.state.lock().await;
            (
                state.session.entries().to_vec(),
                state.current_turn_id.clone(),
            )
        };
        let threshold = effective_compaction_threshold(model, self.config.compaction_threshold);
        let Some(plan) = trigger.plan(&entries, active_turn.as_ref(), threshold) else {
            return FoldOutcome::Nothing;
        };
        // The offline backend answers every request with its setup hint, and
        // taken for a summary that hint replaced the archived history.
        let handover = if self.client.provider_name() == EchoClient::PROVIDER {
            Err(HandoverError::Offline)
        } else {
            if let Some(tx) = tx {
                emit(tx, RuntimeEvent::CompactionStarted);
            }
            let owner = active_turn.as_ref().filter(|_| trigger != Trigger::Manual);
            self.handover_summary(model, &plan, &entries, focus, cancel, owner)
                .await
        };
        let (summary, cut_short, mut fallback_reason) = match handover {
            Ok(Handover { text, cut_short }) => (text, cut_short, None),
            // The turn is ending, or the user changed their mind: either way
            // nothing is folded, and a later compaction has the originals.
            Err(HandoverError::Cancelled) => return FoldOutcome::Cancelled,
            Err(error) if matches!(trigger, Trigger::StoragePressure) => {
                let reason = match error {
                    HandoverError::Failed(reason) => reason,
                    HandoverError::Offline | HandoverError::Cancelled => "offline".to_string(),
                };
                (mechanical_summary(&plan, &entries), false, Some(reason))
            }
            Err(HandoverError::Offline) => return FoldOutcome::Offline,
            Err(HandoverError::Failed(reason)) => {
                self.announce_skipped_fold(tx, &reason);
                return FoldOutcome::Failed(reason);
            }
        };

        let (current, plan, summary) = {
            let state = self.state.lock().await;
            // A cancel that landed while the summary was finishing — or while
            // this waited for the lock — still means "stop": nothing is folded
            // once it has fired, whatever came back. Checked under the lock,
            // with no await between here and the write.
            if cancel.is_cancelled() {
                return FoldOutcome::Cancelled;
            }
            let current = state.session.entries().to_vec();
            // The summary describes the snapshot's archived range. Inside this
            // runtime's own turn loop nothing rewrites the session while a fold
            // runs, but a hand-run compaction runs beside whatever else its
            // front-end allows, and a turn may have appended meanwhile. Appends
            // are harmless: the plan's indices still name the same entries and
            // the new ones land in the kept tail. Anything else — another fold,
            // a swapped session — and the summary is about a range that no
            // longer exists as such.
            let kept_from = plan.tail_start();
            if matches_prefix(&current, &entries[..kept_from]) {
                (current, plan, summary)
            } else if matches!(trigger, Trigger::StoragePressure) {
                let Some(plan) = trigger.plan(&current, state.current_turn_id.as_ref(), threshold)
                else {
                    return FoldOutcome::Nothing;
                };
                fallback_reason =
                    Some("the transcript changed while the summary was being written".to_string());
                let summary = mechanical_summary(&plan, &current);
                (current, plan, summary)
            } else {
                drop(state);
                let reason = "the history changed while the summary was being written".to_string();
                self.announce_skipped_fold(tx, &reason);
                return FoldOutcome::Failed(reason);
            }
        };
        let mut summary = summary;
        let facts = crate::TaskEvidence::from_entries(plan.archived(&current));
        if let Some(note) = facts.handoff_note() {
            summary.push_str(&format!("\n\n{note}"));
        }
        let mut result = apply_compaction(&current, &plan, summary);
        let kept_from = plan.tail_start();
        let archived = plan.archived(&current);
        let replacement = &mut result.entries[kept_from - archived.len()];
        if matches!(trigger, Trigger::Threshold | Trigger::GrowingTurn)
            && let Some((before, after)) = plan.nonshrinking_turn_handover(&current, replacement)
        {
            if cancel.is_cancelled() {
                return FoldOutcome::Cancelled;
            }
            let reason = crate::tr_with(
                self.ui_lang(),
                crate::TextId::CompactionNoSpaceSaved,
                &[
                    ("before", &before.to_string()),
                    ("after", &after.to_string()),
                ],
            );
            self.announce_skipped_fold(tx, &reason);
            return FoldOutcome::Failed(reason);
        }
        let archive = if let Some(store) = self.persistence.as_ref().and_then(|p| p.store.clone()) {
            let summary_entry = Arc::make_mut(replacement);
            let (worker_store, summary_id) = (store.clone(), summary_entry.id.clone());
            let entries = archived
                .iter()
                .filter(|entry| entry.unsent.is_none())
                .cloned()
                .collect();
            let saved = tokio::task::spawn_blocking(move || {
                worker_store.save_compaction_archive(&summary_id, entries)
            })
            .await;
            let error = match saved {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = error {
                let reason = format!("could not archive the original transcript: {error}");
                self.announce_skipped_fold(tx, &reason);
                return FoldOutcome::Failed(reason);
            }
            let EntryKind::Compaction { has_archive, .. } = &mut summary_entry.kind else {
                unreachable!("new compaction entry");
            };
            *has_archive = true;
            Some((store, summary_entry.id.clone()))
        } else {
            None
        };
        let aborted = {
            let mut state = self.state.lock().await;
            let updated = state.session.entries();
            if cancel.is_cancelled() {
                Some(FoldOutcome::Cancelled)
            } else if !matches_prefix(updated, &current[..kept_from]) {
                let reason = "the history changed before compaction could be applied".to_string();
                self.announce_skipped_fold(tx, &reason);
                Some(FoldOutcome::Failed(reason))
            } else {
                // Keep entries appended or updated while the archive was written.
                result
                    .entries
                    .truncate(result.entries.len() - (current.len() - kept_from));
                result.entries.extend_from_slice(&updated[kept_from..]);
                state.session.replace_entries(result.entries.clone());
                None
            }
        };
        if let Some(outcome) = aborted {
            if let Some((store, id)) = archive {
                tokio::task::spawn_blocking(move || store.discard_compaction_archive(&id));
            }
            return outcome;
        }
        let cut_short = cut_short && fallback_reason.is_none();
        // One save for the whole fold: the summary and the archived count
        // describe exactly the entry list written with them, and that save
        // carries the summarizer's spend in the session totals. Hand-building
        // the record here instead dropped the spend from the file — a
        // `/compact` followed by a quit lost it — and could put back an entry
        // list another front-end had appended to since the snapshot above.
        self.persist_with(|record| {
            if let Some((summary, count)) =
                record
                    .entries
                    .iter()
                    .rev()
                    .find_map(|entry| match &entry.kind {
                        EntryKind::Compaction {
                            summary,
                            archived_count,
                            ..
                        } => Some((summary, archived_count)),
                        _ => None,
                    })
            {
                record.summary = Some(summary.clone());
                record.compaction = Some(format!("archived={count}"));
            }
        })
        .await;
        if let Some(tx) = tx {
            if let Some(reason) = &fallback_reason {
                emit(
                    tx,
                    RuntimeEvent::Warning {
                        message: crate::tr_with(
                            self.ui_lang(),
                            crate::TextId::CompactionFallback,
                            &[("reason", reason)],
                        ),
                    },
                );
            }
            if cut_short {
                emit(
                    tx,
                    RuntimeEvent::Warning {
                        message: crate::tr(self.ui_lang(), crate::TextId::CompactionCutShort)
                            .to_string(),
                    },
                );
            }
            emit(
                tx,
                RuntimeEvent::CompactionApplied {
                    archived_count: result.archived_count,
                    summary: result.summary.clone(),
                    model_written: fallback_reason.is_none(),
                },
            );
        }
        FoldOutcome::Applied(Folded {
            archived_count: result.archived_count,
            summary: result.summary,
            cut_short,
        })
    }

    /// Tell a running turn that its threshold fold did not happen, and why.
    /// The history is as it was, and the turn goes on with it.
    fn announce_skipped_fold(
        &self,
        tx: Option<&mpsc::UnboundedSender<RuntimeEvent>>,
        reason: &str,
    ) {
        if let Some(tx) = tx {
            emit(
                tx,
                RuntimeEvent::Warning {
                    message: crate::tr_with(
                        self.ui_lang(),
                        crate::TextId::CompactionSkipped,
                        &[("reason", reason)],
                    ),
                },
            );
        }
    }

    /// Ask the model for the handover summary of `plan`'s archived range.
    ///
    /// The tool-less request uses the session model with low reasoning effort.
    /// It observes [`HANDOVER_DEADLINE`] and the caller's cancellation token.
    /// `/compact` has its own token so an earlier cancelled turn cannot stop it.
    async fn handover_summary(
        &self,
        model: &str,
        plan: &CompactionPlan,
        entries: &[Arc<SessionEntry>],
        focus: Option<&str>,
        cancel: &CancellationToken,
        owner: Option<&TurnId>,
    ) -> Result<Handover, HandoverError> {
        let mut request = ChatRequest::streaming(
            model,
            vec![
                Message::system(HANDOVER_SYSTEM_PROMPT),
                Message::user(handover_request(
                    plan,
                    entries,
                    focus,
                    self.compact_instructions.as_deref(),
                )),
            ],
        );
        request.max_tokens = Some(HANDOVER_MAX_TOKENS);
        request = request.with_reasoning_effort(ReasoningEffortSetting::Low.as_setting());
        // Keep the opened request outside the cancellable future so even an
        // Esc or deadline after a usage frame settles that request's bill.
        let mut stream = None;
        let summarize = async {
            let opened = self
                .open_stream(request)
                .await
                .map_err(|error| error.to_string())?;
            Self::collect_handover(stream.insert(opened)).await
        };
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HandoverError::Cancelled),
            outcome = tokio::time::timeout(HANDOVER_DEADLINE, summarize) => {
                outcome
                    .unwrap_or_else(|_| {
                        Err(format!("no reply within {}s", HANDOVER_DEADLINE.as_secs()))
                    })
                    .map_err(HandoverError::Failed)
            }
        };
        if let Some(usage) = stream.as_mut().and_then(GuardedStream::take_usage) {
            self.accumulate_request_usage(owner, model, &usage).await;
        }
        outcome
    }

    /// Only a normal stop or an explicitly length-limited summary can be folded.
    /// Drain the transport to include trailing usage and detect conflicting frames.
    async fn collect_handover(stream: &mut GuardedStream) -> Result<Handover, String> {
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.map_err(|error| error.to_string())? {
                AgentEvent::TextDelta { text: delta } => text.push_str(&delta),
                AgentEvent::Error { message } => return Err(message),
                _ => {}
            }
        }
        let hit_token_cap = match stream.finish_reason()? {
            "stop" => false,
            "length" => true,
            reason => return Err(format!("summary ended with finish_reason={reason}")),
        };
        let text = text.trim();
        if text.is_empty() {
            return Err("empty reply".to_string());
        }
        let cut_short = hit_token_cap || text.chars().count() > MAX_HANDOVER_SUMMARY_CHARS;
        if !cut_short {
            return Ok(Handover {
                text: text.to_string(),
                cut_short,
            });
        }
        // The note goes inside the cap, not past it: the next fold carries
        // the summary clipped to that cap, and the note it would cut off is
        // the one telling the reader the summary is incomplete.
        let room = MAX_HANDOVER_SUMMARY_CHARS - HANDOVER_CUT_SHORT_NOTE.chars().count() - 3;
        let mut text = truncate_chars(text, room);
        text.push_str("\n\n");
        text.push_str(HANDOVER_CUT_SHORT_NOTE);
        Ok(Handover { text, cut_short })
    }
}
