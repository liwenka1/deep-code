//! TUI application state.
//!
//! This module is intentionally thin: the agent runtime owns the model loop,
//! tool registry, session, and approval gating. The UI only has to:
//!
//! 1. forward user prompts via [`AgentRuntime::submit_user`],
//! 2. render [`RuntimeEvent`]s as they arrive,
//! 3. forward approval decisions via [`AgentRuntime::submit_approval`].

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use std::path::PathBuf;

#[cfg(test)]
use deep_code_agent::SessionStore;
use deep_code_agent::{
    AgentConfig, AgentRuntime, ApprovalDecision, ApprovalRequest, CancellationToken, CostCurrency,
    JobStore, JsonSessionStore, LaunchedRuntime, RuntimeEvent, SessionRecord,
    SharedSubAgentManager, TurnTelemetry, UserTurn, default_config_path, launch_runtime,
};
use tokio::sync::mpsc;

use ratatui::{layout::Size, text::Line};

use crate::active_turn::ActiveTurn;
use crate::cli::workspace_root;
use crate::history::{HistoryCell, hydrate_history};
use deep_code_agent::i18n::{Lang, TextId, tr, tr_with};

mod approval;
pub(crate) use approval::APPROVAL_ARM_DELAY;
mod completion;
mod editor;
mod history_search;
mod images;
pub(crate) use images::format_size;
mod selection;
mod session;
mod stream;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Default)]
pub struct LaunchConfig {
    pub resume: Option<SessionRecord>,
    /// Workspace override; `None` means the process working directory.
    /// Tests must set this — a launched runtime persists sessions and
    /// subagent state under `<workspace>/.deep-code`.
    pub workspace: Option<PathBuf>,
    /// Extra writable roots granted on the command line (`--add-dir`).
    pub extra_roots: Vec<PathBuf>,
}

/// Updates pushed from the bridge task into the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UiUpdate {
    Event(Box<RuntimeEvent>),
    StreamFinished,
    ApprovalRejected(String),
    /// `/compact` finished, one way or another. Boxed for the same reason
    /// the event is.
    Compacted(Box<deep_code_agent::CompactNowOutcome>),
}

enum StreamRequest {
    User(UserTurn),
    Approval(deep_code_agent::ApprovalId, ApprovalDecision),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionKind {
    Slash,
    File,
    ModelPicker,
    ReasoningPicker,
}

/// Inline completion menu state: `/` commands or `@` workspace files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletionMenu {
    pub(crate) kind: CompletionKind,
    /// (completion value, hint)
    pub(crate) items: Vec<(String, String)>,
    pub(crate) selected: usize,
}

const COMPLETION_MENU_ITEMS: usize = 8;

type UiUpdateReceiver = mpsc::UnboundedReceiver<UiUpdate>;

pub struct App {
    pub(crate) input_cursor: usize,
    pub input: String,
    pub history: Vec<HistoryCell>,
    /// Rendered lines per history cell, keyed by index in `history`.
    ///
    /// `render_messages` used to re-render the WHOLE transcript every frame, and
    /// markdown parsing plus wrapping a few thousand cells costs tens of
    /// milliseconds — measured at ~41ms/frame on a 1.7MB session, i.e. one
    /// stalled frame per keystroke or scroll. A history cell is immutable once
    /// pushed (nothing in the app edits one in place; verified by auditing every
    /// write to `history`), so the rendering is worth keeping.
    ///
    /// Validated by comparing the cell, not merely the key: `history` is only
    /// ever appended to, cleared, or drained from the FRONT, and a front-drain
    /// shifts every index. Without the comparison a stale entry would render the
    /// wrong text under a key that still looked right. With it, a shift costs
    /// one re-render and then settles — never a wrong frame.
    pub(crate) cell_lines: std::collections::HashMap<usize, CachedCellLines>,
    pub active_turn: Option<ActiveTurn>,
    pub status: String,
    pub error: Option<String>,
    pub should_quit: bool,
    /// Armed by a first Esc or Ctrl+C on an idle, empty composer (Esc also by
    /// clearing a draft), with the warning it put on the status row; a second
    /// consecutive press of the same key quits — while that warning is still
    /// what the row says. Any other key disarms it, and so does anything that
    /// replaces the warning (a mouse copy, a `/compact` landing): the second
    /// press then would quit on a promise no longer on screen.
    pub(crate) quit_armed: Option<(QuitKey, String)>,
    pub is_streaming: bool,
    /// Prompts typed while a turn was streaming, queued in order. Drained and
    /// sent as one combined follow-up when the turn ends (see `submit` and the
    /// stream-end handlers). Cleared at the moment of cancel — Esc/Ctrl+C means
    /// "changed my mind", so nothing queued behind the cancelled turn fires —
    /// while a prompt typed *after* the cancel, before the runtime has
    /// acknowledged it, is the user's next request and fires when
    /// `TurnCancelled` lands.
    pub(crate) steering_queue: Vec<UserTurn>,
    /// Set by the turn-end handler, consumed by `drain_stream_updates` once the
    /// drain loop is finished. The flush starts a new turn, so running it inside
    /// the loop would let a later `StreamFinished` from the turn that *just*
    /// ended tear down the new turn's receiver. Deferring keeps stream start-up
    /// out of the re-entrant path entirely.
    pub(crate) pending_steering_flush: bool,
    /// Set by `cancel_streaming_turn`, cleared when the turn's end is observed
    /// (`TurnCancelled` / `TurnFinished` / `Error`) or a new stream starts.
    /// While set, an `ApprovalRequired` that still arrives belongs to the
    /// cancelled turn — the runtime already finalized that batch on a receiver
    /// the UI does not pump — and is rendered as the cancellation, not parked.
    pub(crate) cancel_requested: bool,
    pub pending_approval: Option<ApprovalRequest>,
    pub last_checkpoint: Option<String>,
    /// Effective `--add-dir` grants (CLI ∪ resumed record); consulted by
    /// `/restore` to say honestly that these trees were not rolled back.
    pub(crate) extra_roots: Vec<PathBuf>,
    pub session_id: Option<String>,
    /// One-shot latch for the "session save failed" transcript warning; the
    /// status line keeps warning until a save succeeds again.
    pub(crate) save_error_notified: bool,
    /// Cells dropped from the front of `history` by the scrollback cap.
    pub(crate) trimmed_cells: usize,
    /// `/find` continuation state: (query, line index of the last match in
    /// the transcript snapshot). Repeating the same query searches upward.
    pub(crate) find_state: Option<(String, usize)>,
    /// A `/find` that opened a folded block, to run again once a frame drawn
    /// after that puts the block's text in the snapshot: the query, and
    /// `transcript_frames` when the block opened.
    pub(crate) pending_find: Option<(String, u64)>,
    /// Transcript snapshots recorded so far — which frame the snapshot is.
    pub(crate) transcript_frames: u64,
    pub scroll_offset: usize,
    pub approval_scroll_offset: usize,
    /// Currently highlighted approval option: 0 = y (approve), 1 = a (session),
    /// 2 = n (deny). Navigated with ↑/↓, acted on with Enter. A root grant
    /// offers only y/n and starts focused on deny — see
    /// [`Self::park_approval`].
    pub approval_focus: usize,
    /// Whether the pending panel has been drawn at least once.
    ///
    /// The run loop applies runtime events, may skip the frame (there is a
    /// minimum interval between draws while a turn streams), and then reads
    /// whatever key is already queued. A key typed *before* the approval
    /// existed would otherwise be dispatched against it: a `y` meant as the
    /// first letter of a steering message resolved a boundary prompt the user
    /// had never seen. Decision keys are ignored until the panel has actually
    /// been on screen for a frame; scrolling and Ctrl-C are not gated.
    pub(crate) approval_armed: bool,
    /// When the current approval panel first appeared. A decision is accepted
    /// only after the panel has been on screen for [`APPROVAL_ARM_DELAY`], so a
    /// keystroke already in flight when the prompt pops (a `y`/`a`/`n` mid-way
    /// through a steering message) cannot resolve a panel the user has not had
    /// time to register. `None` when no approval is pending.
    pub(crate) approval_shown_at: Option<std::time::Instant>,
    pub(crate) runtime: Arc<AgentRuntime>,
    pub(crate) backend_label: String,
    pub(crate) backend_offline: bool,
    pub(crate) subagent_manager: SharedSubAgentManager,
    subagent_shutdown: Option<Box<dyn Fn() + Send + Sync>>,
    /// Background-job store for the live runtime. Held so quitting or switching
    /// sessions can kill its whole process tree (`kill_on_drop` alone only
    /// reaps the direct child, leaving grandchildren — dev servers, watchers —
    /// holding ports). `None` only before the first runtime is adopted.
    job_store: Option<JobStore>,
    ui_rx: Option<UiUpdateReceiver>,
    ui_tx: Option<mpsc::WeakUnboundedSender<UiUpdate>>,
    stream_cancel: Option<CancellationToken>,
    pub(crate) cost_currency: CostCurrency,
    pub(crate) configured_model: String,
    pub(crate) configured_reasoning: String,
    /// Which service answers `web_search`/`fetch_url` for this config (see
    /// [`deep_code_agent::WebBackend::id`]); `/status` prints it next to the
    /// mount switch, because "web=on" alone says nothing about whether search
    /// can actually work on the configured endpoint.
    pub(crate) web_backend: &'static str,
    /// The AGENTS.md files the current runtime's prompt carries; the welcome
    /// card reports them, and a runtime swap (`/clear`, `/resume`) replaces
    /// them along with the prompt they describe.
    pub(crate) instructions: deep_code_agent::ProjectInstructions,
    /// The skills the current runtime discovered — what `/skill` lists, offers
    /// in the completion menu, and runs. Replaced on every runtime swap along
    /// with the prompt whose index names them.
    pub(crate) skills: Arc<deep_code_agent::SkillRegistry>,
    /// The `/compact` in flight, if any: the model is writing the handover
    /// summary off the UI thread. Prompts and runtime swaps wait for it like
    /// they wait for a streaming turn; the result lands through `ui_rx`.
    pub(crate) compaction: Option<RunningCompaction>,
    /// When the running turn started a compaction (`CompactionStarted`), while
    /// it lasts: the activity label says what the wait is for instead of
    /// "generating" with nothing appearing. Cleared by the turn's next event.
    pub(crate) turn_compaction_since: Option<std::time::Instant>,
    /// A terminal notification the render loop owes the user, taken by
    /// [`Self::take_notification`] right after the next draw.
    pub(crate) notify_pending: Option<Notification>,
    /// `[ui] notifications`.
    pub(crate) notifications_enabled: bool,
    /// Where this workspace's prompt history is appended, or `None` to keep
    /// it in memory only (no home directory; every test).
    pub(crate) prompt_history_path: Option<std::path::PathBuf>,
    /// The open Ctrl+R search, if any; see `history_search`.
    pub(crate) history_search: Option<history_search::HistorySearch>,
    pub(crate) last_telemetry: Option<TurnTelemetry>,
    pub(crate) prompt_history: Vec<HistoryPrompt>,
    history_cursor: Option<usize>,
    /// The draft `↑` replaced, put back by `↓`. Carries its images too, or
    /// walking the history would silently strip the pictures out of a draft the
    /// user was in the middle of writing.
    history_draft: HistoryPrompt,
    retry_draft_id: Option<String>,
    /// Drafts submitted or queued by this UI turn, including before the
    /// runtime task has registered them.
    retrying_drafts: HashSet<String>,
    pub(crate) completion: Option<CompletionMenu>,
    pub(crate) workspace_files: Vec<String>,
    /// Resolved once at launch; every runtime swap and store access must
    /// reuse it instead of re-deriving from the process working directory.
    pub(crate) workspace: PathBuf,
    /// Target of `/apikey` `/model` `/logout` `/lang` writes, and the global
    /// layer a relaunch reads; overridable in tests. `None` without a home
    /// directory: those commands then refuse rather than write somewhere else.
    pub(crate) global_config_path: Option<PathBuf>,
    /// When the current stream segment began, for the live activity
    /// indicator. Only read while `is_streaming`.
    pub(crate) streaming_since: Option<std::time::Instant>,
    /// Startup-degradation warnings from the most recent runtime swap, parked
    /// by `adopt_runtime` until its caller has finished rebuilding the
    /// transcript. See `App::flush_launch_warnings`.
    pub(crate) pending_launch_warnings: Vec<String>,
    /// Collapsed pastes: `(placeholder token, real content)`. Large pastes
    /// show a compact `[粘贴 #N …]` chip in the composer; the real content is
    /// expanded back in on submit. Reset once a turn is sent or input cleared.
    pub(crate) pasted_blocks: Vec<(String, String)>,
    /// This composer holds model input. Its leading slash and edge whitespace are literal.
    literal_prompt: bool,
    /// Images attached to the draft, in the order they were attached.
    ///
    /// The chips live in `input` as ordinary text and this is the list they
    /// address — see [`images`] for why the split is worth it. Cleared with the
    /// input, pruned by [`App::sync_images`] whenever the draft loses a chip.
    pub(crate) attached_images: Vec<images::AttachedImage>,
    clipboard_snapshots: VecDeque<images::ClipboardSnapshot>,
    pending_retry: Option<stream::PendingRetry>,
    /// Monotonic source of chip numbers. Never reused, so recalling an old
    /// prompt cannot make its `#3` mean a different picture than it did.
    pub(crate) next_image_id: usize,
    /// Geometry + plain text of the last transcript render, so mouse events
    /// can be mapped to a text position for drag-selection.
    pub(crate) transcript: Option<TranscriptSnapshot>,
    /// Active mouse selection over the transcript: `(anchor, head)` as
    /// `(line, display_col)` into [`TranscriptSnapshot::lines`].
    pub(crate) selection: Option<(TextPos, TextPos)>,
    /// Where the pending left-button press landed, what it controlled, and how
    /// many cells the scrollback cap had already dropped.
    pub(crate) mouse_down: Option<ClickPress>,
    /// Geometry + text of the last composer render, so a click can be mapped to
    /// a caret position. `None` while the composer takes no clicks.
    pub(crate) composer: Option<ComposerSnapshot>,
    /// The composer row shown at the top of its window in the last frame, kept
    /// so the window does not move while the caret stays inside it.
    pub(crate) composer_scroll: usize,
    /// Open `/resume` modal: rendered as an in-app overlay (no alt-screen
    /// churn, so switching sessions doesn't flicker) over the live TUI.
    pub(crate) resume_picker: Option<ResumePicker>,
    pub(crate) restore_picker: Option<RestorePicker>,
    pub(crate) restore_reader: Option<RestoreReader>,
    /// Open `/model` picker. The model and effort menus are edited in memory
    /// and applied together when the second Enter is pressed.
    pub(crate) model_picker: Option<ModelPicker>,
    session_scan: Option<session::PendingSessionScan>,
    handoff_scan: Option<crate::session_scan::SessionScan<deep_code_agent::TaskEvidence>>,
    restore_scan: Option<crate::session_scan::SessionScan<session::RestoreRead>>,
    session_switch: Option<session::PendingSessionSwitch>,
    session_cleanup: Vec<crate::session_switch::SessionCleanup>,
    /// UI language, resolved from config at launch; `/lang` switches it live.
    pub(crate) lang: Lang,
    /// Session permission mode, shared (lock-free) with the runtime's approval
    /// gate. Shift+Tab cycles it; the status line shows it.
    pub(crate) permission_mode: deep_code_agent::SharedPermissionMode,
    /// `[sandbox] mode = "off"`: shell/job commands run bare. Shown as a
    /// permanent chip, because it changes what every other safety sentence on
    /// screen means — a user who forgot they set it must not be able to read the
    /// status line as an ordinary session.
    pub(crate) sandbox_off: bool,
    /// Entering Yolo requires a visible warning and two distinct keys.
    pub(crate) yolo_confirmation: YoloConfirmation,
}

/// In-session `/resume` modal state: the resumable sessions (newest-first) and
/// the highlighted row.
pub(crate) struct ResumePicker {
    pub(crate) sessions: Vec<SessionRecord>,
    pub(crate) selected: usize,
}

pub(crate) struct RestorePicker {
    pub(crate) rounds: Vec<deep_code_agent::RestoreRound>,
    pub(crate) selected: usize,
}

pub(crate) struct RestoreReader {
    pub(crate) round: usize,
    pub(crate) entries: Vec<Arc<deep_code_agent::SessionEntry>>,
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
    pub(crate) height: usize,
    pub(crate) lines: Option<(u16, Vec<Line<'static>>)>,
}

impl RestoreReader {
    pub(crate) fn move_entry(&mut self, by: isize) {
        let next = self
            .selected
            .saturating_add_signed(by)
            .min(self.entries.len() - 1);
        if next != self.selected {
            self.selected = next;
            self.scroll = 0;
            self.lines = None;
        }
    }

    pub(crate) fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by);
    }
}

/// Draft state for the model + reasoning picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelPickerFocus {
    Model,
    Reasoning,
}

pub(crate) struct ModelPicker {
    /// Canonical model IDs from the catalog.
    pub(crate) models: Vec<String>,
    pub(crate) selected_model: usize,
    /// Serialized reasoning-effort values. Keeping this as strings lets the
    /// picker display the same spelling that config persistence uses.
    pub(crate) efforts: Vec<String>,
    pub(crate) selected_effort: usize,
    pub(crate) focus: ModelPickerFocus,
}

/// A position in the transcript line buffer: absolute line index + display
/// column (CJK counts as 2).
pub(crate) type TextPos = (usize, usize);

/// A left-button press: where it landed, what it controlled, and how many cells
/// the scrollback cap had already dropped at that moment.
///
/// A press only becomes a click when the release is in the same cell, and the
/// target is resolved at PRESS time on purpose: the transcript scrolls under a
/// streaming turn, so the row under the cursor can change between press and
/// release, and what the user aimed at is what they saw when they pressed.
///
/// The cap's count is what keeps the stored history index honest across that
/// gap. A `ToolCallFinished` landing in between can push the transcript past
/// `MAX_HISTORY_CELLS`, and the drain that follows moves every index down by
/// however many cells went — so an index recorded before it now names a
/// different cell. The counter is monotonic (nothing resets it), which makes the
/// difference exactly the shift, and a press whose own cell was dropped answers
/// "nothing" rather than folding a neighbour.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClickPress {
    pub col: u16,
    pub row: u16,
    pub target: Option<FoldTarget>,
    pub trimmed_cells: usize,
}

/// One history cell's rendered lines, memoized across frames.
///
/// Lives next to [`TranscriptSnapshot`] rather than in the render module
/// because the `App` owns it: the cache has to outlive a frame, and the type
/// that mirrors `history` belongs beside `history`.
pub(crate) struct CachedCellLines {
    /// The cell these lines were rendered from — see [`App::cell_lines`] for why
    /// the cell itself, and not just the key, decides whether an entry is still
    /// good.
    cell: HistoryCell,
    /// The wrap width and language the lines were produced for. Either changing
    /// reflows every cell, so they are part of the key.
    width: u16,
    lang: Lang,
    lines: Vec<Line<'static>>,
}

impl CachedCellLines {
    pub(crate) fn new(
        cell: HistoryCell,
        width: u16,
        lang: Lang,
        lines: Vec<Line<'static>>,
    ) -> Self {
        Self {
            cell,
            width,
            lang,
            lines,
        }
    }

    /// Whether these lines are still the ones `cell` would render to.
    #[must_use]
    pub(crate) fn matches(&self, cell: &HistoryCell, width: u16, lang: Lang) -> bool {
        self.width == width && self.lang == lang && self.cell == *cell
    }

    pub(crate) fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }
}

/// What the transcript looked like at the last render — used to translate a
/// mouse `(col, row)` into a `(line, display_col)` position.
#[derive(Debug, Clone, Default)]
pub(crate) struct TranscriptSnapshot {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub scroll_top: usize,
    pub lines: Vec<String>,
    /// Absolute line index of each foldable block's header row, with what that
    /// row controls.
    ///
    /// A click target is the header **row**, not the `▸` glyph at its start: the
    /// whole row is the block's announcement, and a terminal has no hover to
    /// make a one-cell target discoverable. Only the header is listed: a click
    /// inside an expanded body has to stay an ordinary click, or starting a text
    /// selection in it would fold the block shut.
    pub fold_headers: Vec<(usize, FoldTarget)>,
}

/// What the composer looked like at the last render — used to translate a
/// mouse `(col, row)` into a caret position.
#[derive(Debug, Clone, Default)]
pub(crate) struct ComposerSnapshot {
    /// The text rows on screen, from the prompt gutter's first column (`x`) to
    /// the right edge. `rows` counts only the rows actually drawn, which is
    /// fewer than the layout's when the frame is too short to hold them.
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub rows: u16,
    /// The first column of text, past the `› ` gutter.
    pub text_x: u16,
    /// The width the text was wrapped at, and the row of the whole input drawn
    /// on row `y`.
    pub wrap_width: usize,
    pub first_row: usize,
    /// The text those rows were wrapped from (as displayed: see
    /// `neutralize_composer_text`). Clicks are mapped against it, so a frame
    /// drawn before the latest edit is recognizable as stale.
    pub text: String,
}

impl ComposerSnapshot {
    /// Whether an absolute `(col, row)` is on one of the drawn text rows.
    fn contains(&self, col: u16, row: u16) -> bool {
        row >= self.y
            && row < self.y.saturating_add(self.rows)
            && col >= self.x
            && col < self.x.saturating_add(self.width)
    }
}

/// What the terminal is rung for. Each becomes BEL plus an OSC 9 message, which
/// terminals that show desktop notifications (iTerm2, WezTerm, Ghostty, kitty)
/// turn into one and every other terminal ignores after the bell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notification {
    TurnFinished,
    /// A long turn that ended in an error: the user who walked away needs
    /// to come back to it just the same.
    TurnFailed,
    ApprovalNeeded,
    /// A long `/compact` finished, whichever way.
    CompactionFinished,
}

impl Notification {
    /// The bytes to write to the terminal. English on purpose: the OSC 9 body
    /// lands in the desktop's notification centre, outside the UI language.
    #[must_use]
    pub(crate) fn terminal_sequence(self) -> String {
        let message = match self {
            Self::TurnFinished => "deep-code: turn finished",
            Self::TurnFailed => "deep-code: turn ended with an error",
            Self::ApprovalNeeded => "deep-code: approval needed",
            Self::CompactionFinished => "deep-code: compaction finished",
        };
        format!("\x07\x1b]9;{message}\x07")
    }
}

/// A `/compact` the model is writing the summary for.
#[derive(Debug, Clone)]
pub(crate) struct RunningCompaction {
    /// Fired by Esc or Ctrl+C. Held here rather than in the runtime so the
    /// press reaches it synchronously: an Esc typed before the compaction task
    /// got its first poll still stops it.
    pub(crate) cancel: deep_code_agent::CancellationToken,
    /// When it started, for the notification when it ends.
    pub(crate) since: std::time::Instant,
}

impl RunningCompaction {
    pub(crate) fn new() -> Self {
        Self {
            cancel: deep_code_agent::CancellationToken::new(),
            since: std::time::Instant::now(),
        }
    }
}

/// A key that quits on a second press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuitKey {
    Esc,
    CtrlC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YoloKey {
    F2,
    F7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YoloStep {
    Start,
    Retry,
    Finish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YoloConfirmation {
    Inactive,
    AwaitingDraw,
    AwaitingInputIdle(Size),
    AwaitingHint(Size),
    AwaitingHintInput { size: Size, retry: bool },
    Ready { size: Size, step: YoloStep },
}

impl YoloConfirmation {
    pub(crate) fn set_visible(&mut self, size: Option<Size>) {
        *self = match (*self, size) {
            (Self::Inactive, _) => Self::Inactive,
            (_, None) => Self::AwaitingDraw,
            (Self::AwaitingHint(previous), Some(size)) if previous == size => {
                Self::AwaitingHintInput { size, retry: false }
            }
            (
                state @ (Self::AwaitingInputIdle(previous)
                | Self::AwaitingHintInput { size: previous, .. }
                | Self::Ready { size: previous, .. }),
                Some(size),
            ) if previous == size => state,
            (_, Some(size)) => Self::AwaitingInputIdle(size),
        };
    }

    /// Return whether the key hint needs to be redrawn.
    pub(crate) fn on_input_idle(&mut self) -> bool {
        match *self {
            Self::AwaitingInputIdle(size) => {
                *self = Self::AwaitingHint(size);
                true
            }
            Self::AwaitingHintInput { size, retry } => {
                *self = Self::Ready {
                    size,
                    step: if retry {
                        YoloStep::Retry
                    } else {
                        YoloStep::Start
                    },
                };
                retry
            }
            _ => false,
        }
    }

    pub(crate) fn hint(self, size: Size) -> Option<TextId> {
        match self {
            Self::AwaitingHint(previous)
            | Self::AwaitingHintInput {
                size: previous,
                retry: false,
            }
            | Self::Ready {
                size: previous,
                step: YoloStep::Start,
            } if previous == size => Some(TextId::PermModeYoloConfirm),
            Self::Ready {
                size: previous,
                step: YoloStep::Retry,
            } if previous == size => Some(TextId::PermModeYoloRetry),
            Self::Ready {
                size: previous,
                step: YoloStep::Finish,
            } if previous == size => Some(TextId::PermModeYoloFinish),
            _ => None,
        }
    }
}

/// A turn shorter than this ends silently: the user is still looking.
pub(crate) const NOTIFY_MIN_TURN: std::time::Duration = std::time::Duration::from_secs(5);

/// What a click on a foldable block's header acts on.
///
/// A block is either folded into the scrollback (`History*`, by index) or still
/// streaming in the live preview (`LiveReasoning`), and those live in different
/// places on `App` — hence one variant per thing that can actually be toggled,
/// rather than a generic "path" into a state tree two of whose members do not
/// exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FoldTarget {
    HistoryReasoning(usize),
    HistoryToolBatch(usize),
    HistoryDiff(usize),
    HistoryCompaction(usize),
    LiveReasoning,
}

pub(crate) const PROMPT_HISTORY_CAP: usize = 100;

/// One recalled prompt: the text plus the images that were attached to it.
///
/// The attachments are kept whole (chips included) rather than as bare paths,
/// so a recall restores the same `[图片 #2 PNG]` the text refers to — a
/// re-attach would number them afresh and leave the recalled text pointing at
/// pictures that no longer exist under those names.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct HistoryPrompt {
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) literal_prompt: bool,
    #[serde(skip)]
    pub(crate) images: Vec<images::AttachedImage>,
    #[serde(skip)]
    pub(crate) pasted_blocks: Vec<(String, String)>,
    #[serde(skip)]
    pub(crate) retry_draft_id: Option<String>,
}

impl HistoryPrompt {
    fn take_draft(app: &mut App) -> Self {
        app.cancel_image_work();
        Self {
            text: std::mem::take(&mut app.input),
            images: std::mem::take(&mut app.attached_images),
            pasted_blocks: std::mem::take(&mut app.pasted_blocks),
            literal_prompt: std::mem::take(&mut app.literal_prompt),
            retry_draft_id: app.retry_draft_id.take(),
        }
    }

    /// What `↑` puts back into the composer.
    ///
    /// The completion menu closes with the text it was completing. Left open
    /// over a recalled prompt, Enter or Tab applied it there: `/c` then Ctrl+P
    /// then Enter ran `/clear` instead of sending what was recalled, and `@ma`
    /// then Ctrl+P then Tab swapped the recalled prompt's last word for a path —
    /// the tail of an image chip, when the prompt ended in one, so the chip
    /// broke and its picture went. Closed, not recomputed: a recalled `/help`
    /// would reopen the menu, and the menu takes `↑`, so the next `↑` would
    /// stop walking the history. The draft `history_next` walks back to is the
    /// one exception, and it recomputes the menu there itself.
    fn restore(self, app: &mut App) {
        app.cancel_image_work();
        app.input = self.text;
        app.attached_images = self.images;
        app.pasted_blocks = self.pasted_blocks;
        app.literal_prompt = self.literal_prompt;
        app.retry_draft_id = self.retry_draft_id;
        app.cursor_to_end();
        app.close_completion();
    }
}
/// Cap on prompts queued behind one streaming turn. Reaching it keeps the text
/// in the composer rather than dropping either end of the queue — the whole
/// point of steering is that nothing typed gets silently discarded.
const STEERING_QUEUE_CAP: usize = 16;
/// Scrollback cap: transcript cells beyond this are dropped from the front
/// (multi-hour sessions would otherwise grow memory without bound).
pub(crate) const MAX_HISTORY_CELLS: usize = 2000;

/// Number of characters (not bytes) in `s`.
fn char_count(s: &str) -> usize {
    s.chars().count()
}

/// Display width of a string (CJK counts as 2), for selection columns.
fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthStr;
    UnicodeWidthStr::width(s)
}

/// Substring of `s` covering display columns `[from, to)`. A grapheme is
/// included when its cell range overlaps the requested span (so a CJK char
/// straddling the boundary is kept whole rather than split).
fn slice_by_display_cols(s: &str, from: usize, to: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    if from >= to {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for g in s.graphemes(true) {
        let w = UnicodeWidthStr::width(g).max(1);
        let g_end = col + w;
        if col < to && g_end > from {
            out.push_str(g);
        }
        col = g_end;
        if col >= to {
            break;
        }
    }
    out
}

/// Convert a 0-based character index to a byte index. Clamps to `s.len()`.
fn byte_idx(s: &str, char_index: usize) -> usize {
    if char_index == 0 {
        return 0;
    }
    s.char_indices().nth(char_index).map_or(s.len(), |(b, _)| b)
}

/// Build the startup welcome header from the resolved session/runtime state.
/// Shared by initial launch and `/clear` (which starts a fresh conversation).
fn welcome_cell(
    model: &str,
    reasoning: &str,
    offline: bool,
    workspace: String,
    resumed_turns: Option<usize>,
    persistent: bool,
    instructions: Option<String>,
) -> HistoryCell {
    HistoryCell::Welcome {
        version: env!("CARGO_PKG_VERSION").to_string(),
        model: model.to_string(),
        reasoning: reasoning.to_string(),
        offline,
        workspace,
        resumed_turns,
        persistent,
        instructions,
    }
}

/// Render a path home-relative (`/Users/x/p` → `~/p`) for the welcome header.
fn home_relative(path: &std::path::Path) -> String {
    let shown = path.display().to_string();
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        if !home.is_empty()
            && let Some(rest) = shown.strip_prefix(home.as_ref())
        {
            return format!("~{rest}");
        }
    }
    shown
}

/// Localized short label for a permission mode, for the status indicator. The
/// mode→key mapping lives on the enum (`PermissionMode::text_id`); the accent
/// colour stays in `render_status`, which owns ratatui.
pub(crate) fn perm_mode_label(lang: Lang, mode: deep_code_agent::PermissionMode) -> &'static str {
    tr(lang, mode.text_id())
}

/// Remove the character at `char_index` (0-based). Returns true when removed.
fn remove_char_at(s: &mut String, char_index: usize) -> bool {
    let start = byte_idx(s, char_index);
    if start >= s.len() {
        return false;
    }
    let end = byte_idx(s, char_index + 1);
    s.drain(start..end);
    true
}

impl App {
    pub fn launch(config: LaunchConfig) -> deep_code_agent::AgentResult<Self> {
        let workspace = config.workspace.clone().unwrap_or_else(workspace_root);
        let workspace = deep_code_agent::canonicalize(&workspace).unwrap_or(workspace);
        let loaded = AgentConfig::load(&workspace);
        let agent_config = loaded.config;
        let launched = launch_runtime(
            &agent_config,
            deep_code_agent::WorkspaceRoots::new(workspace.clone(), config.extra_roots),
            config.resume,
        )?;
        let workspace_files = deep_code_agent::list_workspace_files(&workspace, 2000);
        let config_warnings = loaded.report.warnings;
        let lang = Lang::from_env(&agent_config.language);
        let cost_currency = agent_config.cost_currency;
        let configured_model = agent_config.model.clone();
        let configured_reasoning = agent_config.reasoning_effort.as_setting().to_string();
        let web_backend = deep_code_agent::WebBackend::from_config(&agent_config).id();
        // What `↑` offers before anything was typed this run: the prompts of
        // this workspace's earlier sessions, oldest first.
        let prompt_history_path = crate::prompt_history::history_path(&workspace);
        let prompt_history: Vec<HistoryPrompt> = prompt_history_path
            .as_deref()
            .map(|path| crate::prompt_history::load(path, PROMPT_HISTORY_CAP))
            .unwrap_or_default();
        let workspace_display = home_relative(&workspace);
        // Exhaustive destructuring, not field-by-field moves: the previous
        // shape read nine fields and silently ignored `warnings`, and nothing
        // — not the compiler, not review — pointed at the gap. Naming every
        // field means a new one must be given a home here, and dropping one
        // has to be spelled `field: _` on purpose.
        let deep_code_agent::LaunchedRuntime {
            handle: runtime,
            backend_label,
            session_id,
            resume_record,
            subagent_manager,
            job_store,
            stop_hook,
            offline: backend_offline,
            warnings: launch_warnings,
            permission_mode,
            sandbox_off,
            extra_roots,
            instructions,
            skills,
        } = launched;
        let subagent_shutdown = Some(stop_hook);
        let job_store = Some(job_store);
        let persistent = session_id.is_some();
        let resumed_turns = resume_record.as_ref().map(|record| {
            record
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, deep_code_agent::EntryKind::User { .. }))
                .count()
        });
        let mut history = vec![welcome_cell(
            &configured_model,
            &configured_reasoning,
            backend_offline,
            workspace_display,
            resumed_turns,
            persistent,
            crate::history::instructions_summary(lang, &instructions),
        )];

        // Hydrate FIRST, then warn. `switch_session` already orders it this way
        // ("after the rebuild, so the clear above cannot erase them"); this
        // path did the opposite, so on `-c`/`-r` the warnings were pushed above
        // a whole restored transcript. The viewport is bottom-anchored, so on
        // any session longer than a screen the degradation notice started off
        // screen — the same "written somewhere nobody looks" failure the
        // staging fix exists to prevent, on the more common resume entry point.
        if let Some(record) = resume_record.as_ref() {
            history.extend(hydrate_history(record));
            history.extend(crate::handoff::resumed(record, lang));
        }

        // Config warnings obey the same ordering, and for the same reason: they
        // were pushed BEFORE the hydrate, so on `-c`/`-r` into a session longer
        // than a screen `CfgGlobalKeyPerms` ("the global config holding your
        // plaintext API key is group/world readable") opened off screen. The
        // reorder that fixed the launch warnings left this block, twenty lines
        // above it, behind.
        if !config_warnings.is_empty() {
            history.push(HistoryCell::system(format!(
                "{}\n{}",
                tr(lang, TextId::ConfigWarningsHeader),
                config_warnings.join("\n")
            )));
        }

        // `LaunchedRuntime::warnings` documents "the consumer must surface
        // these" — the library cannot write to stderr because raw mode owns
        // the screen. Only `adopt_runtime` (the runtime-SWAP path: /clear,
        // /resume, /model, /add-dir) was ever wired, so at startup — the one
        // moment a dead `auto_allow` entry, a disabled tool group, an
        // unavailable session store or a checkpoint failure is actually
        // decided — every warning was dropped on the floor. Same rendering as
        // the swap path, so a warning reads identically whenever it arrives.
        for warning in &launch_warnings {
            history.push(HistoryCell::system(tr_with(
                lang,
                TextId::SystemWarning,
                &[("message", warning)],
            )));
        }

        // Name the effective grants (CLI ∪ resumed record) once at startup:
        // an invisible write boundary is indistinguishable from a bug when a
        // path outside it is denied — or quietly accepted.
        if !extra_roots.is_empty() {
            let dirs = extra_roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            history.push(HistoryCell::system(tr_with(
                lang,
                TextId::ExtraRootsGrantedLabel,
                &[("dirs", &dirs)],
            )));
        }

        Ok(Self {
            input_cursor: 0,
            input: String::new(),
            history,
            cell_lines: std::collections::HashMap::new(),
            active_turn: None,
            // Transient note only — `status_line()` owns the mode/backend/
            // session/telemetry frame, so seeding any of that here would show
            // it twice.
            status: String::new(),
            error: None,
            should_quit: false,
            quit_armed: None,
            is_streaming: false,
            steering_queue: Vec::new(),
            pending_steering_flush: false,
            cancel_requested: false,
            pending_approval: None,
            last_checkpoint: None,
            extra_roots,
            session_id,
            save_error_notified: false,
            trimmed_cells: 0,
            find_state: None,
            pending_find: None,
            transcript_frames: 0,
            scroll_offset: 0,
            approval_scroll_offset: 0,
            approval_focus: 0,
            approval_armed: false,
            approval_shown_at: None,
            runtime,
            backend_label,
            backend_offline,
            subagent_manager,
            subagent_shutdown,
            job_store,
            ui_rx: None,
            ui_tx: None,
            stream_cancel: None,
            cost_currency,
            configured_model,
            configured_reasoning,
            web_backend,
            instructions,
            skills,
            compaction: None,
            turn_compaction_since: None,
            notify_pending: None,
            notifications_enabled: agent_config.notifications,
            prompt_history_path,
            history_search: None,
            last_telemetry: None,
            prompt_history,
            history_cursor: None,
            history_draft: HistoryPrompt::default(),
            retry_draft_id: None,
            retrying_drafts: HashSet::new(),
            completion: None,
            workspace_files,
            workspace,
            global_config_path: default_config_path(),
            streaming_since: None,
            pending_launch_warnings: Vec::new(),
            pasted_blocks: Vec::new(),
            literal_prompt: false,
            attached_images: Vec::new(),
            clipboard_snapshots: VecDeque::new(),
            pending_retry: None,
            next_image_id: 0,
            transcript: None,
            selection: None,
            mouse_down: None,
            composer: None,
            composer_scroll: 0,
            resume_picker: None,
            restore_picker: None,
            restore_reader: None,
            model_picker: None,
            session_scan: None,
            handoff_scan: None,
            restore_scan: None,
            session_switch: None,
            session_cleanup: Vec::new(),
            lang,
            permission_mode,
            sandbox_off,
            yolo_confirmation: YoloConfirmation::Inactive,
        })
    }

    /// Current session permission mode (for the status indicator).
    pub(crate) fn permission_mode(&self) -> deep_code_agent::PermissionMode {
        self.permission_mode.get()
    }

    /// Advance the mode, request confirmation for Yolo, or skip it to Default.
    pub(crate) fn cycle_permission_mode(&mut self) {
        use deep_code_agent::PermissionMode;
        let next = self.permission_mode().cycle();
        if next != PermissionMode::Yolo {
            self.set_permission_mode(next);
        } else if self.yolo_confirmation == YoloConfirmation::Inactive {
            self.yolo_confirmation = YoloConfirmation::AwaitingDraw;
        } else {
            self.set_permission_mode(PermissionMode::Default);
        }
    }

    pub(crate) fn yolo_confirmation_active(&self) -> bool {
        self.yolo_confirmation != YoloConfirmation::Inactive
            && self.permission_mode() == deep_code_agent::PermissionMode::AcceptEdits
            && self.pending_approval.is_none()
            && !self.resume_picker_open()
            && !self.restore_overlay_open()
            && !self.model_picker_open()
            && !self.history_search_open()
    }

    pub(crate) fn handle_yolo_key(&mut self, key: YoloKey) {
        use deep_code_agent::PermissionMode;
        if !self.yolo_confirmation_active() {
            self.cancel_yolo_confirmation();
            return;
        }
        match (self.yolo_confirmation, key) {
            (YoloConfirmation::AwaitingHintInput { size, .. }, _) => {
                // Discard keys queued during the hint draw, then ask for a new F2.
                self.yolo_confirmation = YoloConfirmation::AwaitingHintInput { size, retry: true };
            }
            (YoloConfirmation::Ready { size, .. }, YoloKey::F2) => {
                self.yolo_confirmation = YoloConfirmation::Ready {
                    size,
                    step: YoloStep::Finish,
                };
            }
            (
                YoloConfirmation::Ready {
                    step: YoloStep::Finish,
                    ..
                },
                YoloKey::F7,
            ) => {
                self.set_permission_mode(PermissionMode::Yolo);
            }
            // A key before the hint or an out-of-order key cancels the attempt.
            _ => self.cancel_yolo_confirmation(),
        }
    }

    pub(crate) fn cancel_yolo_confirmation(&mut self) {
        self.yolo_confirmation = YoloConfirmation::Inactive;
    }

    fn set_permission_mode(&mut self, mode: deep_code_agent::PermissionMode) {
        self.cancel_yolo_confirmation();
        self.permission_mode.set(mode);
        self.status = self.tr_with(
            TextId::PermModeSwitched,
            &[("mode", perm_mode_label(self.lang, mode))],
        );
    }

    /// 当前语言下的文案(无参数)。
    pub(crate) fn tr(&self, id: TextId) -> &'static str {
        tr(self.lang, id)
    }

    /// 当前语言下的文案(带 `{name}` 插值)。
    pub(crate) fn tr_with(&self, id: TextId, args: &[(&str, &str)]) -> String {
        tr_with(self.lang, id, args)
    }

    /// Live activity label shown while a turn runs: an animated spinner plus
    /// elapsed seconds, so a long wait reads as activity rather than a frozen
    /// screen. While a tool is executing, the label names the tool and shows
    /// that call's own clock instead of the generic "generating". The clock
    /// is a separate suffix so the renderer can preserve it when clipping.
    #[must_use]
    pub(crate) fn streaming_activity(&self) -> Option<(String, String)> {
        if !self.is_streaming {
            return None;
        }
        let elapsed = self.streaming_since?.elapsed();
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame = FRAMES[(elapsed.as_millis() / 120 % FRAMES.len() as u128) as usize];
        let timed_activity = |id, elapsed: std::time::Duration, tool: Option<&str>| {
            let template = self.tr(id);
            let (label, clock) = if let Some((before, after)) = template.split_once("{secs}") {
                let label = before.trim_end_matches([' ', '·']);
                let separator = &before[label.len()..];
                let clock = format!("{separator}{}{after}", elapsed.as_secs());
                (label, clock)
            } else {
                (template, String::new())
            };
            // Split the translated clock before inserting the tool name.
            // Only the localized separator and elapsed time belong to it.
            let activity = match tool.zip(label.split_once("{tool}")) {
                Some((tool, (before, after))) => format!("{frame} {before}{tool}{after}"),
                None => format!("{frame} {label}"),
            };
            (activity, clock)
        };
        // A compaction inside the turn owns the wait the same way: a minute of
        // "generating" with nothing appearing reads as a hang, and Esc is the
        // reflex that follows.
        if let Some(since) = self.turn_compaction_since {
            return Some(timed_activity(
                TextId::StreamingCompacting,
                since.elapsed(),
                None,
            ));
        }
        // A running tool owns the wait: "generating 180s" while a sub-agent or
        // a build runs for minutes reads as a hang. When several tools run in
        // a batch the newest is the one whose start the user just watched;
        // finished calls leave `tools`, so this falls back by itself.
        if let Some(tool) = self.active_turn.as_ref().and_then(|turn| turn.tools.last()) {
            return Some(timed_activity(
                TextId::StreamingToolRunning,
                tool.started_at.elapsed(),
                Some(&tool.tool_name),
            ));
        }
        Some(timed_activity(TextId::StreamingGenerating, elapsed, None))
    }

    /// Test constructor: launch into a process-shared temp workspace so the
    /// persisted sessions/state land in the OS temp dir instead of littering
    /// the crate directory. The static intentionally never drops — the OS
    /// reclaims its temp storage.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new() -> Self {
        static TEST_WORKSPACE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let workspace = TEST_WORKSPACE
            .get_or_init(|| tempfile::tempdir().expect("test workspace"))
            .path()
            .to_path_buf();
        let mut app = Self::launch(LaunchConfig {
            workspace: Some(workspace),
            ..LaunchConfig::default()
        })
        .unwrap();
        // Tests assert Chinese copy; pin the language so the developer's or
        // CI machine's LANG can never flake them.
        app.lang = Lang::Zh;
        // And never touch the developer's own `~/.deep-code/prompt-history`:
        // the test workspace is a temp dir, but the file would be real.
        app.prompt_history_path = None;
        app.prompt_history.clear();
        app
    }

    /// The global config path a test pointed the app at.
    #[cfg(test)]
    pub(crate) fn global_config(&self) -> &std::path::Path {
        self.global_config_path
            .as_deref()
            .expect("the test set a global config path")
    }

    /// Drop the oldest transcript cells beyond [`MAX_HISTORY_CELLS`]. Called
    /// once per frame before rendering; keeps multi-hour sessions bounded.
    pub(crate) fn enforce_history_cap(&mut self) {
        if self.history.len() <= MAX_HISTORY_CELLS {
            return;
        }
        let excess = self.history.len() - MAX_HISTORY_CELLS;
        self.history.drain(..excess);
        self.trimmed_cells += excess;
        // Snapshot line indices shifted; restart any /find continuation.
        self.find_state = None;
    }

    /// Clear the composer and any pending collapsed-paste blocks.
    fn clear_input(&mut self) {
        self.discard_image_work();
        self.input.clear();
        self.literal_prompt = false;
        self.retry_draft_id = None;
        self.input_cursor = 0;
        self.pasted_blocks.clear();
        // The attachments belong to the chips that were just removed.
        self.attached_images.clear();
        // Ordinary completion goes with the text it was completing: Ctrl+C
        // clears the composer without closing it, and Enter then applied it to
        // nothing — `/c`, Ctrl+C, Enter ran `/clear`. The model picker is a
        // command-owned menu, so it must survive the slash command's input
        // cleanup; its own cancel/apply paths close it.
        if !self.model_picker_open() {
            self.close_completion();
        }
        // A walk through the history ends here too, and the draft parked behind
        // a recalled prompt with it: what the composer held was sent or thrown
        // away, so `↑` starts again from the newest prompt. Here rather than
        // where the prompt is remembered, because a refused send keeps the
        // composer, and the walk with it (`remember_prompt`).
        self.history_cursor = None;
        self.history_draft = HistoryPrompt::default();
    }

    /// Whether the runtime is mid-work: a turn streaming, an approval parked,
    /// or a `/compact` writing its summary. The guard every command that
    /// swaps the runtime or appends to the session checks first.
    pub(crate) fn runtime_busy(&self) -> bool {
        self.is_streaming || self.pending_approval.is_some() || self.compacting()
    }

    /// Whether a `/compact` is in flight.
    pub(crate) fn compacting(&self) -> bool {
        self.compaction.is_some()
    }

    /// What a command refused by [`Self::runtime_busy`] says: its own message
    /// while a turn runs, and the compaction's while `/compact` does. The
    /// turn-shaped messages tell the user to cancel the turn with Esc, and
    /// with no turn running that advice used to arm quit instead.
    pub(crate) fn busy_status(&self, turn_busy: TextId) -> String {
        let id = if self.compacting() {
            TextId::BusyCompacting
        } else {
            turn_busy
        };
        self.tr(id).to_string()
    }

    /// Esc cancel stack after modal approvals: cancel a pending session scan >
    /// close completion menu > cancel the streaming turn or
    /// the running `/compact` > clear input > quit.
    pub fn handle_escape(&mut self) {
        if self.cancel_session_scan() {
            self.clear_quit_guard();
            return;
        }
        if self.completion_open() {
            self.close_completion();
        } else if self.is_streaming {
            self.cancel_streaming_turn();
        } else if self.compacting() {
            self.cancel_compaction();
        } else if self.cancel_image_work() {
            self.clear_quit_guard();
        } else if !self.input.is_empty() {
            self.clear_input();
            // Not armed, and any earlier arm dropped: clearing the line is the
            // shell reflex, and the press right after it is that reflex again,
            // not a decision to leave. Ctrl+C's branch below makes the same
            // argument — the two keys differed here for no reason, and "Esc
            // again to quit" was a promise made by a keystroke nobody meant as
            // one. Arm the quit only from an already-empty composer.
            self.clear_quit_guard();
            self.status = self.tr(TextId::StatusInputClearedEsc).to_string();
        } else if self.quit_armed_by(QuitKey::Esc) {
            self.should_quit = true;
        } else {
            self.arm_quit(QuitKey::Esc, TextId::StatusEscQuitConfirm);
        }
    }

    /// Arm the two-press quit for `key`, saying so on the status row. A
    /// turn's error stops being shown there: the row draws an error in place
    /// of the status, and the second press must not quit on a warning that
    /// was never on screen. The error stays in the transcript.
    fn arm_quit(&mut self, key: QuitKey, warning: TextId) {
        let warning = self.tr(warning).to_string();
        self.error = None;
        self.status = warning.clone();
        self.quit_armed = Some((key, warning));
    }

    /// Whether `key` armed the quit and its warning is still on the row.
    pub(crate) fn quit_armed_by(&self, key: QuitKey) -> bool {
        self.quit_armed
            .as_ref()
            .is_some_and(|(armed, warning)| *armed == key && self.status == *warning)
    }

    /// Disarm the two-press quit — every key but the one that armed it.
    pub fn clear_quit_guard(&mut self) {
        self.quit_armed = None;
    }

    /// Owe the user a terminal notification, unless they turned them off.
    pub(crate) fn request_notification(&mut self, kind: Notification) {
        if self.notifications_enabled {
            self.notify_pending = Some(kind);
        }
    }

    /// The notification to ring now, once.
    pub(crate) fn take_notification(&mut self) -> Option<Notification> {
        self.notify_pending.take()
    }

    /// Graceful Ctrl+C: interrupt a stream or a `/compact`, else clear input,
    /// else require a second consecutive press to actually quit.
    ///
    /// Unlike Esc, clearing a draft does not arm the quit: Ctrl+C is the line
    /// clearing reflex shells teach, and a second press right after one that
    /// cleared the line is that reflex again, not a decision to leave.
    pub fn handle_ctrl_c(&mut self) {
        if self.cancel_session_scan() {
            self.clear_quit_guard();
            return;
        }
        if self.is_streaming {
            self.clear_quit_guard();
            self.cancel_streaming_turn();
        } else if self.compacting() {
            self.clear_quit_guard();
            self.cancel_compaction();
        } else if self.cancel_image_work() {
            self.clear_quit_guard();
        } else if !self.input.is_empty() {
            self.clear_input();
            self.clear_quit_guard();
            self.status = self.tr(TextId::StatusInputClearedCtrlC).to_string();
        } else if self.quit_armed_by(QuitKey::CtrlC) {
            self.should_quit = true;
        } else {
            self.arm_quit(QuitKey::CtrlC, TextId::StatusCtrlCQuitConfirm);
        }
    }

    pub fn scroll_up(&mut self) {
        self.scroll_offset = self
            .scroll_offset
            .saturating_add(self.transcript_scroll_step());
    }

    pub fn scroll_down(&mut self) {
        self.scroll_offset = self
            .scroll_offset
            .saturating_sub(self.transcript_scroll_step());
    }

    fn transcript_scroll_step(&self) -> usize {
        self.transcript
            .as_ref()
            .map_or(3, |transcript| usize::from(transcript.height).min(3))
    }

    #[must_use]
    pub fn status_line(&self) -> String {
        self.status_line_parts().concat()
    }

    pub(crate) fn rollback_status_hint(&self) -> Option<String> {
        self.last_checkpoint
            .as_deref()
            .map(|id| self.tr_with(TextId::StatusRollbackHint, &[("id", id)]))
    }

    /// Model, reasoning effort, context usage, and the transient note, in
    /// display order. The renderer can give each field its own width budget.
    pub(crate) fn status_line_parts(&self) -> [String; 4] {
        // CC-style minimal idle frame. The permission-mode chip is rendered
        // separately by `render_status` (always visible), and streaming/error
        // states have their own branches there — so this shows the model in
        // use, thinking effort, context headroom, and any transient note.
        // Session id and cost detail live in `/status`, not on the always-on
        // bar.
        //
        // Show the model and effort reported by the last turn when available.
        let model = self
            .last_telemetry
            .as_ref()
            .map_or(self.configured_model.as_str(), |value| {
                value.effective_model.as_str()
            });
        let ctx = self
            .last_telemetry
            .as_ref()
            .map(|value| format!("  ctx {}%", value.context_usage_percent))
            .unwrap_or_default();
        let reasoning = self
            .last_telemetry
            .as_ref()
            .map_or(self.configured_reasoning.as_str(), |value| {
                value.reasoning_effort.as_str()
            });
        // `self.status` carries only the transient note (tool progress, command
        // feedback, the post-turn `/restore {id}` rollback hint).
        let note = if self.status.is_empty() {
            String::new()
        } else {
            format!("  {}", self.status)
        };
        [model.to_string(), format!(" {reasoning}"), ctx, note]
    }

    pub async fn shutdown_runtime(&self) {
        if let Some(scan) = &self.session_scan {
            scan.cancel();
        }
        if let Some(switch) = &self.session_switch {
            switch.cancel();
        }
        if let Some(shutdown) = &self.subagent_shutdown {
            shutdown();
        }
        // Kill background jobs (and their whole process tree) on quit — the
        // TUI never routed through `LaunchedRuntime::shutdown`, so without this
        // grandchildren survived until the process exited.
        if let Some(job_store) = &self.job_store {
            job_store.shutdown();
        }
        self.runtime.shutdown().await;
        for cleanup in &self.session_cleanup {
            // Save errors remain available on the runtime and are shown by
            // polling while the UI is active. Exit still drains every task.
            let _ = cleanup.finish().await;
        }
    }
}
