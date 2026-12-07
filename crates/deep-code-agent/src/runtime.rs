//! Agent runtime: orchestrates the model loop, tool calls, and approvals.
//!
//! The runtime owns the [`Session`], an [`LlmClient`], and a [`ToolRegistry`],
//! and produces [`RuntimeEvent`]s for UIs. UIs are expected to render events
//! and forward approval decisions back via [`AgentRuntime::submit_approval`].
//!
//! Design notes
//! - [`crate::AgentEvent`] is intentionally kept narrow (provider-stream
//!   only). The
//!   runtime synthesizes higher-level events such as approval requests and
//!   tool results into [`RuntimeEvent`].
//! - Multi tool-call turns run as an ordered batch: auto-approved calls
//!   execute immediately, approval-gated calls park the rest of the batch
//!   until the decision arrives (one approval prompt at a time).

mod approval_flow;
pub use approval_flow::{is_network_tool, session_consent_recordable};
mod checkpoints;
mod compaction_flow;
mod diagnostics;
pub(crate) use tool_result::CANCELLED_TOOL_RESULT;
mod event;
mod failure_class;
mod persistence;
mod persistence_actor;
mod state;
use state::{Steered, TurnBudget};
mod streaming;
mod telemetry;
/// Crate-visible for `TOOL_OUTPUT_BUDGET`: the shell layer's spill decisions
/// have to be keyed to the same ceiling this module enforces on tool results.
pub(crate) mod tool_result;
mod turn_handle;
pub use turn_handle::{FinishReason, TurnHandle, TurnOutcome};
mod turn_loop;
pub use turn_loop::MAX_TURN_STEPS;
pub(crate) use turn_loop::budget_wrap_up_due;

use crate::content::{Content, ContentBlock};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::checkpoint::CheckpointStore;
use crate::client::LlmClient;
use crate::config::AgentConfig;
use crate::error::{AgentError, AgentResult};
use crate::execution_policy::SharedPermissionMode;
use crate::image::ImageAsset;
use crate::lsp::LspManager;
use crate::message::Message;
use crate::session::Session;
use crate::session_entry::{SessionEntry, UnsentMessage};
use crate::session_store::{TurnRecord, now_ms};
use crate::tool::{ApprovalDecision, ApprovalRequest, ToolCall, ToolRegistry};
use event::emit;
pub use event::{RuntimeEvent, RuntimeEventReceiver, RuntimeFailureKind, ToolCallId, TurnId};

/// Owns a registered turn until its caller or driver takes over.
struct PreparedTurn<'a> {
    id: TurnId,
    runtime: &'a AgentRuntime,
    cancel_on_drop: Option<CancellationToken>,
    executor: tokio::runtime::Handle,
}

impl PreparedTurn<'_> {
    fn claim(mut self) -> TurnId {
        self.cancel_on_drop = None;
        self.id.clone()
    }
}

impl Drop for PreparedTurn<'_> {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel_on_drop.take() {
            cancel.cancel();
            let runtime = self.runtime.clone();
            let id = self.id.clone();
            self.executor
                .spawn(async move { runtime.finish_turn(&id).await });
        }
    }
}

/// User input to admit: text followed by local image attachments.
///
/// Admission snapshots user-selected files before requests reach the model.
/// Text-only input can be supplied directly via `Into`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserTurn {
    pub text: String,
    images: Vec<(UserImage, String)>,
    retry_of: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserImage {
    File(PathBuf),
    Saved(ImageAsset),
}

impl UserImage {
    #[must_use]
    pub fn path(&self) -> PathBuf {
        match self {
            Self::File(path) => path.clone(),
            Self::Saved(image) => image.path(),
        }
    }
}

impl UserTurn {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_images(text: impl Into<String>, images: Vec<PathBuf>) -> Self {
        Self::with_labeled_images(
            text,
            images
                .into_iter()
                .map(|path| (UserImage::File(path), String::new()))
                .collect(),
        )
    }

    #[must_use]
    pub fn with_labeled_images(text: impl Into<String>, images: Vec<(UserImage, String)>) -> Self {
        Self {
            text: text.into(),
            images,
            ..Self::default()
        }
    }

    /// Associate an edited prompt with the saved drafts it retries.
    #[must_use]
    pub fn with_retry_drafts(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.retry_of = ids.into_iter().collect();
        self
    }

    #[must_use]
    pub fn retry_drafts(&self) -> &[String] {
        &self.retry_of
    }

    #[must_use]
    pub fn has_images(&self) -> bool {
        !self.images.is_empty()
    }

    fn pending_content(&self) -> (Content, UnsentMessage) {
        let mut content = Content::from(self.text.clone());
        let mut unsent = UnsentMessage {
            retry_of: self.retry_of.clone(),
            ..UnsentMessage::default()
        };
        for (image, label) in &self.images {
            match image {
                UserImage::Saved(asset) => {
                    content.push_image(asset.clone());
                    unsent.image_labels.push(label.clone());
                }
                UserImage::File(_) if !label.is_empty() => {
                    unsent.missing_image_labels.push(label.clone());
                }
                UserImage::File(_) => {}
            }
        }
        (content, unsent)
    }
}

impl From<String> for UserTurn {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for UserTurn {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}
pub use persistence::LiveSessionSnapshot;
pub(crate) use persistence::LiveSessionState;
use state::{Persistence, RuntimeState};
pub use telemetry::{PrefixStatus, TurnTelemetry};

/// How long [`AgentRuntime::shutdown`] waits for a cancelled live turn to
/// finalize before proceeding anyway. Sized to cover the foreground-shell
/// cancel arm's process-group kill plus its bounded output drain (500ms);
/// nested sub-agent bookkeeping can lag past it, but its own group kill has
/// fired by then too, which is all shutdown needs.
const LIVE_TURN_CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Poll interval for [`AgentRuntime::shutdown`]'s bounded wait above.
const LIVE_TURN_CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Agent runtime tying together [`LlmClient`], [`ToolRegistry`], and [`Session`].
///
/// Cheap to clone: state is behind an [`Arc`]/[`Mutex`].
#[derive(Clone)]
pub struct AgentRuntime {
    client: Arc<dyn LlmClient>,
    config: AgentConfig,
    is_subagent: bool,
    tools: Arc<ToolRegistry>,
    state: Arc<Mutex<RuntimeState>>,
    turn_start: Arc<Mutex<()>>,
    checkpoints: Option<Arc<CheckpointStore>>,
    workspace: Option<PathBuf>,
    workspace_baseline: Option<crate::WorkspaceBaseline>,
    /// The session's live write boundary — the same shared policy instance
    /// every fs/shell tool holds. The approval preview reads it, and a
    /// user-approved `request_write_root` widens it in place (the ONLY
    /// mid-session mutation; see `apply_root_grant`). Every anchor role
    /// (checkpoints, LSP, session store) stays on the primary `workspace`
    /// above. `None` for bare test runtimes without fs tools.
    boundary: Option<crate::workspace_policy::WorkspacePolicy>,
    /// The project's `Compact Instructions` (from AGENTS.md), handed to the
    /// handover summarizer with every compaction. Read at launch with the
    /// rest of the instructions; `None` when no file has the section.
    compact_instructions: Option<String>,
    lsp: Option<Arc<LspManager>>,
    jobs: Option<crate::JobStore>,
    persistence: Option<Arc<Persistence>>,
    /// Session permission mode, shared (lock-free) with the TUI so it can show
    /// the current mode and flip it on Shift+Tab. The approval gate reads it
    /// per gated call.
    permission_mode: SharedPermissionMode,
    /// UI language for runtime-rendered user-facing text. Shared (lock-free) so
    /// `/lang` can flip it live through the runtime handle without a relaunch
    /// (see [`Self::ui_lang`] / [`Self::set_ui_lang`]).
    ui_lang: crate::i18n::SharedLang,
}

/// What a compaction actually did, for a caller that has to show it.
///
/// `CompactionResult` (in the private `compaction` module) carries the rebuilt
/// entry list, which never leaves the runtime; this is the slice of it a UI
/// needs. `archived_entries` counts SessionEntries, not messages — one assistant
/// entry carries a whole tool batch, and the two counts diverge exactly on the
/// sessions where compaction fires.
///
/// The token estimates are here for the same reason the count alone is not
/// enough: a summary can come out longer than the few short messages it
/// replaced, so `archived_entries > 0` does not imply the context shrank.
///
/// Always the model's summary: a hand-run compaction never falls back to the
/// mechanical fold (see [`CompactNowOutcome`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReport {
    pub archived_entries: usize,
    pub summary: String,
    /// Estimated model-visible context tokens either side of the fold.
    pub tokens_before: u32,
    pub tokens_after: u32,
    /// The model ran into the output cap mid-summary, so the later sections
    /// may be missing. The summary itself says so too.
    pub cut_short: bool,
}

/// How a hand-run compaction ([`AgentRuntime::compact_now`]) ended.
///
/// Only [`Self::Folded`] changed the history. Every other answer leaves it
/// exactly as it was: the archived entries are what a later compaction would
/// summarize, and a fold the user did not get to see succeed — a lossy
/// one-line-per-message digest written because the summarizer failed — could
/// not be undone once the originals were gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactNowOutcome {
    Folded(CompactionReport),
    /// Nothing to archive: the history is already short.
    NothingToFold,
    /// No model to write the summary (the offline backend).
    Offline,
    /// The summarizer could not deliver; the reason is for display.
    Failed(String),
    /// The caller's cancel token fired while the summary was being written.
    Cancelled,
}

impl AgentRuntime {
    pub fn new<C: LlmClient + 'static>(client: C, tools: ToolRegistry) -> Self {
        Self::with_config(client, tools, AgentConfig::default())
    }

    pub fn with_config<C: LlmClient + 'static>(
        client: C,
        tools: ToolRegistry,
        config: AgentConfig,
    ) -> Self {
        Self {
            client: Arc::new(client),
            config: config.clone(),
            is_subagent: false,
            tools: Arc::new(tools),
            state: Arc::new(Mutex::new(RuntimeState::default())),
            turn_start: Arc::new(Mutex::new(())),
            checkpoints: None,
            workspace: None,
            workspace_baseline: None,
            boundary: None,
            compact_instructions: None,
            lsp: None,
            jobs: None,
            persistence: None,
            permission_mode: SharedPermissionMode::default(),
            ui_lang: crate::i18n::SharedLang::new(crate::i18n::Lang::from_env(&config.language)),
        }
    }

    pub fn with_system_prompt<C: LlmClient + 'static>(
        client: C,
        tools: ToolRegistry,
        system: impl Into<String>,
        config: AgentConfig,
        is_subagent: bool,
    ) -> Self {
        Self::with_system_prompt_shared(Arc::new(client), tools, system, config, is_subagent)
    }

    /// Like [`Self::with_system_prompt`] but from an already-shared client, so a
    /// child agent reuses the parent's `Arc<dyn LlmClient>` rather than cloning
    /// the concrete client.
    pub fn with_system_prompt_shared(
        client: Arc<dyn LlmClient>,
        tools: ToolRegistry,
        system: impl Into<String>,
        config: AgentConfig,
        is_subagent: bool,
    ) -> Self {
        let mut session = Session::new();
        let system_text = system.into();
        if !system_text.is_empty() {
            session.push_system(system_text);
        }
        Self {
            client,
            config: config.clone(),
            is_subagent,
            tools: Arc::new(tools),
            state: Arc::new(Mutex::new(RuntimeState {
                session,
                ..Default::default()
            })),
            turn_start: Arc::new(Mutex::new(())),
            checkpoints: None,
            workspace: None,
            workspace_baseline: None,
            boundary: None,
            compact_instructions: None,
            lsp: None,
            jobs: None,
            persistence: None,
            permission_mode: SharedPermissionMode::default(),
            ui_lang: crate::i18n::SharedLang::new(crate::i18n::Lang::from_env(&config.language)),
        }
    }

    /// Configure where explicitly supplied user images are snapshotted.
    /// This does not grant filesystem access to tools.
    #[must_use]
    pub fn with_image_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    async fn admit_user_content(
        &self,
        prompt: &UserTurn,
        cancel: &CancellationToken,
    ) -> Option<(Content, UnsentMessage)> {
        if cancel.is_cancelled() {
            return None;
        }
        let mut content = Content::from(prompt.text.clone());
        let mut unsent = UnsentMessage {
            retry_of: prompt.retry_of.clone(),
            ..UnsentMessage::default()
        };
        if prompt.images.is_empty() {
            return Some((content, unsent));
        }
        let labels = || {
            prompt
                .images
                .iter()
                .filter_map(|(_, label)| (!label.is_empty()).then_some(label.clone()))
                .collect()
        };
        let Some(workspace) = self.workspace.clone() else {
            unsent.error = Some("未配置图片存储目录 / no image workspace configured".into());
            unsent.missing_image_labels = labels();
            return Some((content, unsent));
        };
        let images = prompt.images.clone();
        let worker_cancel = cancel.child_token();
        let _cancel_on_drop = worker_cancel.clone().drop_guard();
        let worker = tokio::task::spawn_blocking(move || {
            images
                .into_iter()
                .map(|(source, label)| {
                    let image = match source {
                        UserImage::File(path) => crate::image::snapshot_path_cancellable(
                            &workspace,
                            &path,
                            &worker_cancel,
                        ),
                        UserImage::Saved(image) => Ok(image),
                    };
                    (image, label)
                })
                .collect::<Vec<_>>()
        });
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            result = worker => result,
        };
        match result {
            Ok(images) => {
                let mut errors = Vec::new();
                for (image, label) in images {
                    match image {
                        Ok(image) => {
                            content.blocks.push(ContentBlock::Image { image });
                            unsent.image_labels.push(label);
                        }
                        Err(error) => {
                            errors.push(error);
                            if !label.is_empty() {
                                unsent.missing_image_labels.push(label);
                            }
                        }
                    }
                }
                if !errors.is_empty() {
                    unsent.error = Some(errors.join("\n"));
                }
            }
            Err(error) => {
                unsent.error = Some(format!("图片读取失败 / image admission failed: {error}"));
                unsent.missing_image_labels = labels();
            }
        }
        Some((content, unsent))
    }

    /// Attach a shared permission-mode handle (created at launch and shared
    /// with the TUI). Builder-style so the constructors stay unchanged.
    #[must_use]
    pub fn with_permission_mode(mut self, mode: SharedPermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    /// Attach the session's live write boundary — the same shared
    /// [`crate::workspace_policy::WorkspacePolicy`] the launch threaded
    /// through every fs/shell tool group. Builder-style, launch-only.
    #[must_use]
    pub(crate) fn with_boundary(
        mut self,
        boundary: Option<crate::workspace_policy::WorkspacePolicy>,
    ) -> Self {
        self.boundary = boundary;
        self
    }

    /// Attach the project's compaction instructions (see
    /// [`crate::ProjectInstructions::compact_instructions`]). Builder-style,
    /// launch-only.
    #[must_use]
    pub(crate) fn with_compact_instructions(mut self, instructions: Option<String>) -> Self {
        self.compact_instructions = instructions;
        self
    }

    /// Attach the launch-created shared UI language (see [`Self::set_ui_lang`]).
    /// Builder-style, mirroring [`Self::with_permission_mode`]; lets the offline
    /// echo client and the runtime share one language atomic so `/lang` reaches
    /// both.
    #[must_use]
    pub fn with_ui_lang(mut self, ui_lang: crate::i18n::SharedLang) -> Self {
        self.ui_lang = ui_lang;
        self
    }

    /// What the summarizer will be handed as standing instructions.
    #[cfg(test)]
    pub(crate) fn compact_instructions_for_test(&self) -> Option<String> {
        self.compact_instructions.clone()
    }

    /// The runtime's current session permission mode.
    #[must_use]
    pub fn permission_mode(&self) -> crate::execution_policy::PermissionMode {
        self.permission_mode.get()
    }

    /// Update the cached UI language live (the TUI calls this on `/lang` via the
    /// runtime handle). A lock-free store, so the next user-facing string the
    /// runtime renders picks it up without a relaunch.
    pub fn set_ui_lang(&self, lang: crate::i18n::Lang) {
        self.ui_lang.set(lang);
    }

    /// Shut down background resources: cancel any live turn (so its tools tear
    /// their child processes down, see `cancel_live_turn`), then flush
    /// persistence and stop spawned LSP servers.
    pub async fn shutdown(&self) {
        self.cancel_live_turn().await;
        if let Some(jobs) = &self.jobs {
            jobs.shutdown();
        }
        self.persist().await;
        if let Some(persistence) = self.persistence.as_ref() {
            persistence.actor.shutdown().await;
        }
        if let Some(lsp) = self.lsp.as_ref() {
            lsp.shutdown_all().await;
        }
    }

    /// Retire background resources without another persistence request. Use
    /// for an idle runtime that was flushed and no longer accepts input, or a
    /// prepared replacement that never accepted input.
    pub async fn shutdown_after_flush(&self) {
        self.cancel_live_turn().await;
        if let Some(jobs) = &self.jobs {
            jobs.shutdown();
        }
        if let Some(persistence) = self.persistence.as_ref() {
            persistence.actor.shutdown().await;
        }
        if let Some(lsp) = self.lsp.as_ref() {
            lsp.shutdown_all().await;
        }
    }

    /// Cancel the in-flight turn, if any, and wait — bounded — for its loop to
    /// observe the token and finalize. The loop runs as its own task, so it is
    /// still polled while this waits; on cancel the foreground-shell arm kills
    /// the child's whole process group, which the `kill_on_drop` backstop at
    /// process exit cannot do (it signals only the group leader, so
    /// grandchildren — a foreground-run dev server, say — would survive and
    /// keep their port). Idle runtimes return on the first check. Best-effort:
    /// on grace expiry the shutdown proceeds anyway — the group kill fires on
    /// the tool's first poll after cancel, well before the bookkeeping that
    /// this waits on (turn finalization, sub-agent grace) can lag behind.
    async fn cancel_live_turn(&self) {
        drop(self.cancel_turn().await);
        let deadline = tokio::time::Instant::now() + LIVE_TURN_CANCEL_GRACE;
        while self.live_turn_id().await.is_some() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(LIVE_TURN_CANCEL_POLL).await;
        }
    }

    #[must_use]
    pub fn with_job_store(mut self, jobs: crate::JobStore) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Start a new turn from a user prompt. Returns a receiver that yields
    /// [`RuntimeEvent`]s until either the turn finishes or an approval is
    /// required. After approval, call [`Self::submit_approval`] to resume.
    pub async fn submit_user(&self, prompt: impl Into<UserTurn>) -> RuntimeEventReceiver {
        match self
            .prepare_turn(prompt.into(), CancellationToken::new())
            .await
        {
            Ok(turn) => {
                let events = self.drive_turn_for(turn.id.clone()).await;
                turn.claim();
                events
            }
            Err(error) => {
                let (tx, rx) = mpsc::unbounded_channel();
                emit(&tx, self.turn_start_error(None, error));
                rx
            }
        }
    }

    fn turn_start_error(&self, turn_id: Option<TurnId>, error: AgentError) -> RuntimeEvent {
        RuntimeEvent::Error {
            kind: RuntimeFailureKind::Execution,
            usage: None,
            turn_id,
            message: error.user_message(self.ui_lang()),
        }
    }

    /// Record a user prompt and snapshot its images without spawning the loop.
    pub async fn begin_turn(&self, prompt: impl Into<UserTurn>) -> AgentResult<TurnId> {
        self.prepare_turn(prompt.into(), CancellationToken::new())
            .await
            .map(PreparedTurn::claim)
    }

    async fn prepare_turn(
        &self,
        prompt: UserTurn,
        cancel: CancellationToken,
    ) -> AgentResult<PreparedTurn<'_>> {
        self.config.resolved_model()?;
        let start = self.turn_start.lock().await;
        // A previous turn may still be live (e.g. the HTTP client disconnected
        // mid-turn and a new prompt arrived): cancel its loop so it stops
        // streaming. The turn-id guard in `finish_turn` keeps that loop's late
        // finalization from consuming this turn's state.
        {
            let state = self.state.lock().await;
            if !state.can_retry(prompt.retry_drafts()) {
                return Err(AgentError::RetryUnavailable);
            }
            if state.current_turn_id.is_some() {
                state.cancel.cancel();
                if let Some((id, tx)) = &state.turn_events {
                    emit(
                        tx,
                        RuntimeEvent::TurnCancelled {
                            turn_id: id.clone(),
                        },
                    );
                }
            }
        }
        self.finalize_orphan_turn().await;
        let (content, unsent) = prompt.pending_content();
        let turn_id = TurnId::new();
        {
            let mut state = self.state.lock().await;
            // Finalizing the previous turn can evict a retained draft.
            if !state.can_retry(prompt.retry_drafts()) {
                return Err(AgentError::RetryUnavailable);
            }
            state
                .session
                .push_pending_user(turn_id.clone(), content, unsent);
            // Interrupted tool calls need no repair here: pending exchanges
            // synthesize their placeholder at wire derivation.
            state.pending = None;
            state.current_turn = Some(TurnRecord::new(turn_id.clone()));
            state.current_prompt = Some(prompt.text.clone());
            state.current_turn_id = Some(turn_id.clone());
            // A fresh step budget for this turn, and only for it: the step cap
            // and the two one-shot nudges survive the approval parks inside a
            // turn (see `TurnBudget`), so only a new turn starts from zero.
            state.turn_budget = Some(TurnBudget::new(turn_id.clone()));
            state.cancel = cancel.clone();
            state.turn_boundary_denials = 0;
            state.last_boundary_denial_path = None;
            state.turn_cost = Default::default();
            state.turn_cache_hit_tokens = 0;
            state.turn_cache_miss_tokens = 0;
            // A steer that never found a tool-batch boundary to land on must
            // not survive into this turn: it was aimed at the *previous* turn
            // (the TUI's own queue is what re-sends it, as a fresh prompt), and
            // re-injecting a stale copy here would duplicate the user's words.
            state.steering.clear();
        }
        // Install the cancellation owner before the first await after registration.
        // Supersession itself stays inline so a queued approval observes it immediately.
        let turn = PreparedTurn {
            id: turn_id,
            runtime: self,
            cancel_on_drop: Some(cancel.clone()),
            executor: tokio::runtime::Handle::current(),
        };
        drop(start);
        self.persist().await;
        self.prepare_pending_user(&turn.id, &prompt, &cancel).await;
        Ok(turn)
    }

    async fn prepare_pending_user(
        &self,
        turn_id: &TurnId,
        prompt: &UserTurn,
        cancel: &CancellationToken,
    ) {
        if !prompt.has_images() {
            return;
        }
        let Some((content, unsent)) = self.admit_user_content(prompt, cancel).await else {
            return;
        };
        let updated = {
            let mut state = self.state.lock().await;
            state.current_turn_id.as_ref() == Some(turn_id)
                && state.session.update_pending_user(turn_id, content, unsent)
        };
        if updated {
            self.persist().await;
        }
    }

    /// Low-level step driver used by the runtime's focused tests. Application
    /// adapters own the complete stream through `start_turn` / `TurnHandle`.
    pub async fn drive_turn(&self) -> RuntimeEventReceiver {
        match self.live_turn_id().await {
            Some(turn_id) => self.drive_turn_for(turn_id).await,
            None => mpsc::unbounded_channel().1,
        }
    }

    async fn drive_turn_for(&self, turn_id: TurnId) -> RuntimeEventReceiver {
        let (tx, rx) = self.event_channel(Some(&turn_id)).await;
        let (prompt, cancel) = {
            let state = self.state.lock().await;
            if state.current_turn_id.as_ref() != Some(&turn_id) {
                emit(&tx, RuntimeEvent::TurnCancelled { turn_id });
                return rx;
            }
            (
                state.current_prompt.clone().unwrap_or_default(),
                state.cancel.clone(),
            )
        };
        self.spawn_turn(turn_id, prompt, cancel, tx);
        rx
    }

    fn spawn_turn(
        &self,
        turn_id: TurnId,
        prompt: String,
        cancel: CancellationToken,
        tx: mpsc::UnboundedSender<RuntimeEvent>,
    ) {
        let runtime = self.clone();
        tokio::spawn(async move {
            let work = async {
                emit(
                    &tx,
                    RuntimeEvent::TurnStarted {
                        turn_id: turn_id.clone(),
                        prompt,
                    },
                );
                if cancel.is_cancelled() {
                    runtime.finish_turn_cancelled(&turn_id, &tx).await;
                    return;
                }
                let input_error = runtime
                    .state
                    .lock()
                    .await
                    .session
                    .entries()
                    .iter()
                    .rev()
                    .find(|entry| entry.turn_id.as_ref() == Some(&turn_id))
                    .and_then(|entry| entry.unsent.as_ref()?.error.clone());
                runtime.emit_session_updated(&tx).await;
                if let Some(message) = input_error {
                    runtime
                        .fail_turn(&turn_id, &tx, RuntimeFailureKind::Submission, message)
                        .await;
                    return;
                }
                runtime.run_loop(turn_id.clone(), cancel, &tx).await;
            };
            runtime.supervise_turn(&turn_id, &tx, work).await;
        });
    }

    /// Hand the runtime a prompt the user typed while a turn was streaming, to
    /// be injected into **that** turn rather than queued behind it (mid-turn
    /// steering).
    ///
    /// Returns whether the text was accepted. A caller can submit a follow-up
    /// normally after the turn ends. Retried drafts must still be available.
    /// The text waits in the runtime's steering queue until the loop
    /// reaches a tool-batch boundary, so a turn that never runs another batch (a
    /// single long answer, or one tool that outlives the user's patience) ends
    /// with the text still queued. `begin_turn` clears it then, and the caller
    /// is expected to fall back to sending it as the next prompt — which is
    /// exactly what the TUI's own queue does.
    pub async fn steer(&self, text: impl Into<UserTurn>) -> bool {
        let (target, cancel) = {
            let state = self.state.lock().await;
            let Some(target) = state.current_turn_id.clone() else {
                return false;
            };
            (target, state.cancel.clone())
        };
        let prompt = text.into();
        let Some((content, unsent)) = self.admit_user_content(&prompt, &cancel).await else {
            return false;
        };
        if unsent.error.is_some() {
            return false;
        }
        let mut state = self.state.lock().await;
        if state.current_turn_id.as_ref() != Some(&target) || cancel.is_cancelled() {
            return false;
        }
        if !state.can_retry(prompt.retry_drafts()) {
            if let Some((_, tx)) = &state.turn_events {
                emit(
                    tx,
                    RuntimeEvent::UserRetryUnavailable {
                        turn_id: target,
                        draft_ids: prompt.retry_of,
                    },
                );
            }
            return false;
        }
        state.steering.push_back(Steered::User {
            prompt,
            content,
            unsent,
        });
        true
    }

    /// Inject a runtime-originated notice (today: the budget wrap-up) into the
    /// in-flight turn. Rides the steering queue so it lands at the same safe
    /// tool-batch boundary a user steer does — appending to the session directly
    /// would race the turn loop mid-request — but is recorded as a System entry
    /// and raises no user-injection event, so it cannot be mistaken for user
    /// input by compaction, the TUI or SSE (see `Steered::Notice` and
    /// `drain_steering`). Returns whether a turn was in flight to accept it.
    pub async fn steer_notice(&self, text: impl Into<String>) -> bool {
        let mut state = self.state.lock().await;
        if state.current_turn_id.is_none() {
            return false;
        }
        state.steering.push_back(Steered::Notice(text.into()));
        true
    }

    /// Resolve a pending tool approval and resume the loop.
    ///
    /// A stale or already-consumed prompt cannot resolve a different call.
    pub async fn submit_approval(
        &self,
        approval_id: &crate::tool::ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<RuntimeEventReceiver, crate::tool::ApprovalError> {
        self.submit_approval_with_denial_note(approval_id, decision, None)
            .await
    }

    /// Like [`Self::submit_approval`], with an explanation recorded as the
    /// tool-result text when the decision is a denial. The unattended
    /// sub-agent loop passes the real reason (a policy auto-deny) so the
    /// child model is not told "denied by user" when no user ever saw the
    /// request — a child that believes a human refused stops asking for
    /// things the parent could in fact re-dispatch with the right grant.
    pub async fn submit_approval_with_denial_note(
        &self,
        approval_id: &crate::tool::ApprovalId,
        decision: ApprovalDecision,
        denial_note: Option<String>,
    ) -> Result<RuntimeEventReceiver, crate::tool::ApprovalError> {
        let pending = {
            let mut state = self.state.lock().await;
            let pending = state
                .pending
                .as_ref()
                .ok_or(crate::tool::ApprovalError::NoPendingApproval)?;
            if &pending.approval_id != approval_id {
                return Err(crate::tool::ApprovalError::StaleApproval);
            }
            state
                .pending
                .take()
                .expect("pending approval checked under lock")
        };
        let (tx, rx) = self.event_channel(Some(&pending.turn_id)).await;

        let runtime = self.clone();
        tokio::spawn(async move {
            emit(
                &tx,
                RuntimeEvent::ApprovalResolved {
                    turn_id: Some(pending.turn_id.clone()),
                    tool_call_id: ToolCallId::from(pending.current.id.clone()),
                    decision,
                },
            );
            let turn_id = pending.turn_id.clone();
            runtime
                .supervise_turn(
                    &turn_id,
                    &tx,
                    runtime.handle_approval(pending, decision, denial_note, &tx),
                )
                .await;
        });
        Ok(rx)
    }

    /// Cancel the in-flight turn, if any. Idle runtimes treat this as a
    /// silent no-op.
    ///
    /// When the loop is streaming, it observes the token and finalizes on the
    /// turn's existing event channel; the returned receiver stays empty. When
    /// the turn is parked on an approval, no task is polling the token, so the
    /// cancellation is finalized here and its events (synthesized tool
    /// results, `TurnCancelled`) arrive on the returned receiver.
    pub async fn cancel_turn(&self) -> RuntimeEventReceiver {
        self.cancel_turn_inner(None).await
    }

    /// Like [`cancel_turn`](Self::cancel_turn) but a no-op unless `turn_id` is
    /// still the current turn. The SSE lease drop passes the turn it was
    /// observing so a client disconnect cancels *that* turn — never a successor
    /// a new request already began on this shared runtime. (A normally-finished
    /// turn's lease still fires this on drop; the guard makes that harmless.)
    /// The check shares one lock scope with the decision, so no new turn can
    /// slip in between.
    pub async fn cancel_turn_if(&self, turn_id: TurnId) -> RuntimeEventReceiver {
        self.cancel_turn_inner(Some(turn_id)).await
    }

    async fn cancel_turn_inner(&self, only_if: Option<TurnId>) -> RuntimeEventReceiver {
        let (mut tx, rx) = mpsc::unbounded_channel();
        let pending = {
            let mut state = self.state.lock().await;
            if let Some(want) = only_if.as_ref()
                && state.current_turn_id.as_ref() != Some(want)
            {
                return rx;
            }
            if let Some((_, stable)) = state.turn_events.as_ref() {
                tx = stable.clone();
            }
            let pending = state.pending.take();
            // Flip the token under the same lock that guards `pending`. The park
            // sites take this lock and re-check the token before parking, so a
            // cancel either finds the batch already parked (and takes it, below)
            // or is seen by the parker before it parks — never the interleaving
            // where the loop passed its check, this cancel took nothing and
            // flipped the token, and the batch then parked anyway: `pending`
            // set, token cancelled, and no terminal event until a second Esc,
            // the next prompt or a stale answer happened to touch the turn.
            if pending.is_some() || state.current_turn_id.is_some() {
                state.cancel.cancel();
            }
            // Esc/Ctrl-C means "changed my mind", so a steer still waiting for a
            // tool-batch boundary is dropped with the turn it was aimed at — the
            // same call the TUI makes on its own queue at the moment of cancel.
            // Clearing it here (rather than only in `begin_turn`) closes the
            // window where the loop still runs long enough to drain it after the
            // user has already changed their mind.
            state.steering.clear();
            pending
        };

        if let Some(pending) = pending {
            let runtime = self.clone();
            tokio::spawn(async move {
                let turn_id = pending.turn_id.clone();
                runtime
                    .supervise_turn(
                        &turn_id,
                        &tx,
                        runtime.finalize_cancelled_batch(pending, &tx),
                    )
                    .await;
            });
        }
        rx
    }

    /// Session observations and the current primary Git tree when available.
    pub async fn task_evidence(&self) -> crate::TaskEvidence {
        self.task_evidence_cancellable(&CancellationToken::new())
            .await
    }

    pub async fn task_evidence_cancellable(
        &self,
        cancel: &CancellationToken,
    ) -> crate::TaskEvidence {
        let mut evidence = self.recorded_task_evidence(cancel).await;
        if !cancel.is_cancelled()
            && evidence.commands.iter().any(|c| c.tree_before.is_some())
            && let Some(root) = &self.workspace
        {
            evidence.current_tree = crate::WorkspaceBaseline::tree(root).await;
        }
        evidence.update_pending_checks();
        evidence
    }

    pub(super) async fn recorded_task_evidence(
        &self,
        cancel: &CancellationToken,
    ) -> crate::TaskEvidence {
        let entries = self.state.lock().await.session.entries().to_vec();
        let archived = entries.iter().any(|e| {
            matches!(
                e.kind,
                crate::EntryKind::Compaction {
                    has_archive: true,
                    ..
                }
            )
        });
        let store = self
            .persistence
            .as_ref()
            .and_then(|p| p.store.clone())
            .filter(|_| archived);
        let mut evidence = if let Some(store) = store {
            let source = entries.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || store.task_evidence(&source, &cancel))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_else(|| crate::TaskEvidence::from_entries(&entries))
        } else {
            crate::TaskEvidence::from_entries(&entries)
        };
        evidence.baseline = self.workspace_baseline.clone();
        evidence.workspace = self.workspace.as_ref().map(|p| p.display().to_string());
        evidence
    }

    pub async fn session_messages(&self) -> Vec<Message> {
        let state = self.state.lock().await;
        state
            .session
            .wire_messages_for(state.current_turn_id.as_ref())
    }

    /// Unconfirmed messages from this session, newest first, for explicit editing.
    pub async fn unsent_messages(&self) -> Vec<Arc<SessionEntry>> {
        self.unsent_messages_excluding_retries(&[]).await
    }

    /// Drafts available to edit, accounting for retries the caller has queued
    /// but the runtime might not have received yet.
    pub async fn unsent_messages_excluding_retries(
        &self,
        reserved: &[String],
    ) -> Vec<Arc<SessionEntry>> {
        let state = self.state.lock().await;
        let retrying = state.retrying_drafts(reserved);
        state
            .session
            .entries()
            .iter()
            .rev()
            .filter(|entry| state.is_saved_draft(entry) && !retrying.contains(entry.id.as_str()))
            .cloned()
            .collect()
    }

    /// Filter queued follow-ups before combining their text. A busy runtime
    /// leaves the queue untouched so a controller can try again next tick.
    #[must_use]
    pub fn try_filter_queued_retries(&self, queued: &mut Vec<UserTurn>) -> bool {
        let Ok(state) = self.state.try_lock() else {
            return false;
        };
        let mut reserved = Vec::new();
        queued.retain(|prompt| {
            let ids = prompt.retry_drafts();
            if !state.can_retry_excluding(ids, &reserved) {
                return false;
            }
            reserved.extend(ids.iter().cloned());
            true
        });
        true
    }

    /// Nonblocking idle check for a controller committing a prepared switch.
    /// A locked state is treated as busy. The controller must also stop or
    /// cancel the switch when it accepts new input.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| state.current_turn_id.is_none() && state.pending.is_none())
    }

    /// The id of the turn currently in flight, if any. The SSE server captures
    /// this after starting a turn so its lease can later cancel *that* turn on
    /// disconnect via [`cancel_turn_if`](Self::cancel_turn_if).
    pub async fn live_turn_id(&self) -> Option<TurnId> {
        self.state.lock().await.current_turn_id.clone()
    }

    async fn owns_turn(&self, turn_id: &TurnId, cancel: &CancellationToken) -> bool {
        let state = self.state.lock().await;
        state.current_turn_id.as_ref() == Some(turn_id) && !cancel.is_cancelled()
    }

    /// This session's accumulated spend — cost plus the cache traffic behind
    /// it. A sub-agent runtime exposes it so the parent can fold the child's
    /// spend into its own session totals via `ToolCx::report_spend`.
    pub async fn session_spend(&self) -> crate::tool::ToolSpend {
        let state = self.state.lock().await;
        crate::tool::ToolSpend {
            cost: state.session_cost,
            cache_hit_tokens: state.session_cache_hit_tokens,
            cache_miss_tokens: state.session_cache_miss_tokens,
            cache_savings: state.session_cache_savings,
        }
    }

    async fn emit_session_updated(&self, tx: &mpsc::UnboundedSender<RuntimeEvent>) {
        let state = self.state.lock().await;
        let message_count = state
            .session
            .wire_messages_for(state.current_turn_id.as_ref())
            .len();
        let current_turn_id = state.current_turn_id.clone();
        drop(state);

        let (session_id, turn_count, summary, compaction, save_error, updated_at_ms) =
            if let Some(persistence) = self.persistence.as_ref() {
                let record = persistence.record.lock().await;
                (
                    Some(record.id.clone()),
                    record.turns.len(),
                    record.summary.clone(),
                    record.compaction.clone(),
                    persistence.actor.last_save_error(),
                    record.updated_at_ms,
                )
            } else {
                (None, 0, None, None, None, now_ms())
            };
        emit(
            tx,
            RuntimeEvent::SessionUpdated {
                session_id,
                current_turn_id,
                message_count,
                turn_count,
                summary,
                compaction,
                save_error,
                updated_at_ms,
            },
        );
    }

    /// Resolve a pending tool call for an unattended sub-agent.
    ///
    /// Fail-closed against the execution policy, with one role-posture
    /// exception: dispatching a writing role (`implementer` — the only role
    /// whose `allows_writes` is true) *is* the write authorization, so
    /// workspace file writes are approved for it. That dispatch is in turn
    /// gated where writes prompt: the `agent` call itself requires approval
    /// for writing roles (see `ToolKind::SubAgent` in the policy engine), so
    /// this consent is granted by the human, not assumed. The network grant
    /// (`network: true`) works the same way at dispatch, and reaches this
    /// decision through ONE of its two halves: the shell half never gets
    /// here, because a granted child's exec policy is `Always` and its
    /// allow-listed commands carry egress without prompting; the web half
    /// does, because `fetch_url`/`web_search` are `NeedsApproval` under every
    /// network mode, so the `Network` arm below is what makes the mounted
    /// tools usable. Shell otherwise still requires the policy's own allow
    /// paths (trusted prefixes / auto_allow); hard denials are never
    /// overridden.
    ///
    /// Returns the decision plus, for denials, the REAL reason to record as
    /// the tool result. These prompts are resolved by policy with no human in
    /// the loop, and the stock "denied by user" text would teach the child a
    /// false fact — someone saw the request and refused. Each note says what
    /// actually happened and names the recovery that exists (work within the
    /// grant, or report back so the parent can re-dispatch).
    pub fn subagent_approval_decision(
        &self,
        request: &ApprovalRequest,
        role: crate::subagent::SubAgentRole,
        network_granted: bool,
    ) -> (ApprovalDecision, Option<String>) {
        let call = ToolCall::new(
            request.call_id.clone(),
            request.tool_name.clone(),
            request.arguments.clone(),
        );
        let plan = self.tools.evaluate_tool(&call);
        if plan.denied_reason().is_some() {
            // Unreachable in practice — a hard deny never parks as an
            // approval (the registry returns the policy error before asking).
            // No note: the registry's own denial text covers it if that ever
            // changes.
            return (ApprovalDecision::Denied, None);
        }
        if !plan.requires_approval() {
            return (ApprovalDecision::Approved, None);
        }
        let kind = crate::execution_policy::ExecPolicy::classify_tool(&request.tool_name);
        // A child never widens the boundary: its approvals are auto-decided
        // here, and a root grant exists precisely to be decided by the human.
        // (The fall-through denies anyway; spelled out so it reads as policy,
        // not coincidence.)
        if kind == crate::execution_policy::ToolKind::RootGrant {
            return (
                ApprovalDecision::Denied,
                Some(SUBAGENT_ROOT_GRANT_DENIAL.to_string()),
            );
        }
        if role.allows_writes() && kind == crate::execution_policy::ToolKind::WriteFile {
            return (ApprovalDecision::Approved, None);
        }
        // The network-native tools are the research half of the dispatch-time
        // network grant, exactly as ambient egress is its shell half, and
        // reaching execution IS the consent — the same shape as
        // `role.allows_writes()` above. Both halves were authorized at one
        // human-visible prompt (`ToolKind::SubAgent` in the policy engine:
        // "anything it reads may be sent to external hosts").
        //
        // Without this arm the grant was half-wired and the half that was
        // missing is the one the child is told about: `child_tool_registry`
        // mounts `fetch_url`/`web_search` on a `network: true` dispatch, the
        // child's system prompt says "You have fetch_url and web_search"
        // (`NETWORK_GRANTED_BLOCK`), and then every call fell through to the
        // unattended denial at the bottom of this function — "calls that need
        // approval are auto-denied" — because a network tool is `NeedsApproval`
        // under every network mode and this decider never consults the
        // permission mode (a child inherits the parent's mode, but its gated
        // calls are settled here, above the mode, not by it). The capability
        // existed in the registry, in the tool description, in the README and in
        // the prompt, and nowhere in the decision.
        if kind == crate::execution_policy::ToolKind::Network {
            return if network_granted {
                (ApprovalDecision::Approved, None)
            } else {
                // Unreachable today — an ungranted child has no web tools
                // mounted, so such a call dies as `UnknownTool` before any
                // approval exists. Spelled out anyway, and with the note that
                // names the missing grant rather than the generic one, so a
                // future widening of the mount cannot land on the wrong text.
                (
                    ApprovalDecision::Denied,
                    Some(SUBAGENT_NETWORK_DENIAL.to_string()),
                )
            };
        }
        // Before the network-grant note AND the shell wall, because the remedies
        // differ and this one overrides both: an irreversible-outward command is
        // "authorize that class of command", not "re-dispatch with network" (a
        // networked re-dispatch still hits this floor) and not "work within the
        // allow-list" (`allow_commands` cannot lift it either — the floor is
        // checked before trust, so a declared `git push` still cannot force-push
        // for a child). A `git push --force` with `network: true` in an ungranted
        // child would otherwise be told to re-dispatch with network, which can
        // never work.
        //
        // Read off the plan this function just derived, NOT off
        // `request.matched_rule`: that field is filled in by the registry for the
        // panel's benefit, and a decision this consequential must not depend on
        // whether the caller populated a display field.
        if plan.requires_human() {
            return (
                ApprovalDecision::Denied,
                Some(SUBAGENT_NEEDS_HUMAN_DENIAL.to_string()),
            );
        }
        // A network-declaring command in an UNGRANTED child: what is missing
        // is the grant, not the command — point at the re-dispatch path. (In
        // a granted child egress is ambient, so a network-declaring prompt
        // can only mean the command itself is outside the allow-list; the
        // allow-list note below is then the honest one.)
        if request.network && !network_granted {
            return (
                ApprovalDecision::Denied,
                Some(SUBAGENT_NETWORK_DENIAL.to_string()),
            );
        }
        if matches!(
            kind,
            crate::execution_policy::ToolKind::Shell | crate::execution_policy::ToolKind::Job
        ) {
            return (
                ApprovalDecision::Denied,
                Some(SUBAGENT_SHELL_DENIAL.to_string()),
            );
        }
        (
            ApprovalDecision::Denied,
            Some(SUBAGENT_UNATTENDED_DENIAL.to_string()),
        )
    }
}

/// Denial texts for the unattended sub-agent gate, recorded as the denied
/// call's tool result INSTEAD of the stock "denied by user" text — nobody saw
/// these prompts, and each names the recovery that actually exists.
const SUBAGENT_ROOT_GRANT_DENIAL: &str = "Denied by sub-agent policy (no user saw this \
request): sub-agents can never be granted write roots. If the task needs writes outside the \
granted roots, state that in your final report — the user can grant the directory in the \
parent session with /add-dir.";

const SUBAGENT_NETWORK_DENIAL: &str = "Denied by sub-agent policy (no user saw this \
request): this sub-agent was dispatched WITHOUT network access, so network-declaring \
commands are auto-denied. Do not retry network work; state the need in your final report so \
the parent can re-dispatch this task with network=true.";

const SUBAGENT_SHELL_DENIAL: &str = "Denied by sub-agent policy (no user saw this request): \
sub-agents run unattended, so shell commands outside the trusted allow-list (git \
status/diff/log, cargo build/test/check, …) are auto-denied. Work within read tools and \
allow-listed commands, or state what you need in your final report.";

const SUBAGENT_NEEDS_HUMAN_DENIAL: &str = "Denied by sub-agent policy (no user saw this \
request): this command is irreversible and outward-facing (publishing, force-pushing, merging, \
applying infrastructure), and only a person can authorize that — a child's prompts are \
auto-denied, so there is nobody to ask here. A dispatch-level `allow_commands` does not lift \
this, and neither does the network grant. Do not retry it; state the need in your final report \
so the parent can run it (or the user can add it to [sandbox] allow_irreversible).";

const SUBAGENT_UNATTENDED_DENIAL: &str = "Denied by sub-agent policy (no user saw this \
request): sub-agents run unattended, so calls that need approval are auto-denied. Work \
within your granted tools, or state what you need in your final report.";

/// The model-facing reason a prompt was refused by an UNATTENDED top-level
/// run — headless `-p` and `serve --approval-mode autonomous`, both of which
/// deny rather than park on a decision nobody will send.
///
/// Pass it as `submit_approval_with_denial_note`'s note. Without it the model
/// reads the registry's stock `"Tool call denied by user."`, and for a
/// write-root request the even more emphatic `"User declined the write-root
/// request for '<path>'. Do not request this path again."` — in a run where no
/// user existed. That is exactly the false fact
/// [`AgentRuntime::subagent_approval_decision`] was given its own notes to
/// avoid ("a child that believes a human refused stops asking for things the
/// parent could in fact re-dispatch"), reached through the two consumers this
/// module's own doc already names as adding an auto-deny on top.
///
/// One function in THIS crate rather than a string at each call site:
/// `deep-code-runtime`, `deep-code-tui` and `deep-code-eval` do not depend on
/// one another, so a note written in one is unreachable from the others — the
/// shape [`crate::neutralize_display_text`] was moved into this crate for,
/// which took nine one-surface-at-a-time commits to notice.
///
/// Root grants get their own text: the recovery differs (there is no
/// `auto_allow` entry or permission mode that pre-approves one — the gate
/// refuses them in every mode), so the generic advice would be wrong.
#[must_use]
pub fn unattended_denial_note(request: &ApprovalRequest) -> String {
    // Through the one home for "is this the doorbell", not a name compare.
    if approval_flow::is_root_grant(&request.tool_name) {
        return UNATTENDED_ROOT_GRANT_DENIAL.to_string();
    }
    // The irreversible floor parks a decision, and this is the run where nobody
    // can answer it. Without this arm the model would read the generic "nobody is
    // here" text and retry a command whose remedy is a different sentence
    // entirely.
    if request.authority == crate::execution_policy::ApprovalAuthority::HumanOnly {
        return UNATTENDED_NEEDS_HUMAN_DENIAL.to_string();
    }
    if !request.network
        && crate::execution_policy::shell_command_of(&request.tool_name, &request.arguments)
            .is_some_and(|command| command.contains(['|', '>']))
    {
        return format!(
            "{UNATTENDED_DENIAL} If you piped or redirected a test just to limit its output, submit the test command directly (for example, cargo test). Its own exit code, stdout and stderr are returned. Use grep_files or read_file on the reported log path. The direct command is evaluated under the same approval policy."
        );
    }
    UNATTENDED_DENIAL.to_string()
}

const UNATTENDED_DENIAL: &str = "Denied by this run's approval policy (no user saw this \
request): the session is running unattended, so there is nobody to answer a prompt and \
every gated call is auto-denied. Retrying the same call cannot change the answer. Work \
within the tools that run without asking, or state what you needed in your final answer so \
the operator can re-run with it granted (`approval.auto_allow`, or a more permissive \
permission mode).";

const UNATTENDED_NEEDS_HUMAN_DENIAL: &str = "Denied by this run's approval policy (no user \
saw this request): this command is irreversible and outward-facing (publishing, force-pushing, \
merging, applying infrastructure), and only a person can authorize it — this session is running \
unattended, so there is nobody to ask. Retrying cannot change the answer. State the need in \
your final answer, and the operator can authorize that class of command for good with \
`[sandbox] allow_irreversible`.";

const UNATTENDED_ROOT_GRANT_DENIAL: &str = "Denied by this run's approval policy (no user \
saw this request): widening the write boundary always requires a human decision, and this \
session is running unattended. Do not request a write root again. Work within the granted \
roots, and name the directory you needed in your final answer so the operator can grant it \
on the next run (--add-dir).";

#[cfg(test)]
#[path = "runtime/integration_tests.rs"]
mod tests;
