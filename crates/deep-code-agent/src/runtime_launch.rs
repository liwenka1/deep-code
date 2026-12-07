//! Shared helpers for launching a persisted agent runtime (TUI and HTTP).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::client::{DeepSeekClient, LlmClient};
use crate::config::AgentConfig;
use crate::echo_client::EchoClient;
use crate::error::AgentResult;
use crate::execution_policy::SharedPermissionMode;
use crate::extensions::{attach_agent_extensions, build_runtime_system_prompt};
use crate::i18n::{Lang, SharedLang};
use crate::instructions::ProjectInstructions;
use crate::runtime::AgentRuntime;
use crate::session_store::{JsonSessionStore, SessionRecord, SessionStore};
use crate::shell_tools::{JobStore, shell_tool_registry_from};
use crate::skills::{SkillRegistry, discover_in_workspace};
use crate::subagent::SharedSubAgentManager;
use crate::tool::ToolRegistry;
use crate::workspace_policy::{WorkspacePolicy, WorkspaceRoots};
use crate::workspace_summary::build_workspace_summary;
use crate::workspace_tools::workspace_tool_registry_from;

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are deep-code's coding assistant.";

/// A launched runtime plus cleanup hooks for sub-agents.
pub struct LaunchedRuntime {
    pub handle: Arc<AgentRuntime>,
    pub backend_label: String,
    pub session_id: Option<String>,
    /// The effective record after validating resume and rechecking write roots. Consumers that
    /// render restored history must use this value rather than the untrusted
    /// input record they passed to [`launch_runtime`].
    pub resume_record: Option<SessionRecord>,
    pub subagent_manager: SharedSubAgentManager,
    pub job_store: JobStore,
    pub stop_hook: Box<dyn Fn() + Send + Sync>,
    /// True when running on the offline placeholder backend (no API key):
    /// the UI should point the user at `/apikey` instead of implying a
    /// working model. Replaces string-sniffing on `backend_label`.
    pub offline: bool,
    /// Non-fatal launch degradations (persistence unavailable, checkpoints
    /// disabled, …). The consumer must surface these — the library never
    /// writes to stderr because a raw-mode TUI may own the screen.
    pub warnings: Vec<String>,
    /// Session permission mode, shared (lock-free) with the runtime's approval
    /// gate. The TUI reads it for the status indicator and flips it on
    /// Shift+Tab; both sides see the same value.
    pub permission_mode: SharedPermissionMode,
    /// True when `[sandbox] mode = "off"` is in force: shell/job commands run
    /// bare. Exposed because every guarantee this product makes about writes and
    /// egress is conditional on it being false, so a UI that cannot see it
    /// cannot warn the user that they are on a different footing than usual.
    pub sandbox_off: bool,
    /// Effective extra writable roots this runtime was granted (`--add-dir`,
    /// unioned with a resumed record's own grants). Exposed so consumers can
    /// show the user the real boundary without re-deriving the union.
    pub extra_roots: Vec<PathBuf>,
    /// The AGENTS.md files this runtime's prompt carries (sources, truncation),
    /// read once at this launch. Their warnings are already in `warnings`.
    pub instructions: ProjectInstructions,
    /// The skills discovered at this launch — what the prompt's index lists and
    /// what the `skill` tool serves. Shared with the UI so `/skill` offers the
    /// same set.
    pub skills: Arc<SkillRegistry>,
}

impl LaunchedRuntime {
    pub async fn shutdown(self) {
        (self.stop_hook)();
        self.handle.shutdown().await;
    }
}

/// Assemble the model-facing tool registry. Workspace and shell tools are L1
/// (unconditional core); web is L2 — a real capability kept built-in but
/// gated at runtime (see [`web_enabled`]).
///
/// Both filesystem-touching groups are built on ONE shared
/// [`WorkspacePolicy`], returned alongside the registry: it is the session's
/// live write boundary, and the runtime widens it in place when the user
/// approves a `request_write_root` — every registered tool and each newly
/// spawned sandboxed command sees the grant immediately, no rebuild. When the
/// boundary cannot be constructed (unresolvable root), both groups are
/// disabled and `request_write_root` is not mounted either — there is no
/// boundary to widen.
/// The parent tool registry for one launch. `tools_on` false is a pure-chat
/// session (`DEEP_CODE_DISABLE_TOOLS`): nothing is mounted, so the request
/// carries no tool schemas and the model has nothing to call; the job store and
/// the write boundary mean nothing without tools, so they come back empty
/// rather than half-built.
///
/// The gate arrives as a parameter instead of being read here so that "no tool
/// is mounted" is a claim about a value — which a test can pin — and not about
/// an environment variable a parallel test could set underneath it.
#[must_use]
pub fn build_tool_registry(
    tools_on: bool,
    roots: &WorkspaceRoots,
    config: &AgentConfig,
    warnings: &mut Vec<String>,
    ui_lang: &SharedLang,
    skills: &Arc<SkillRegistry>,
) -> (ToolRegistry, JobStore, Option<WorkspacePolicy>) {
    let mut registry = ToolRegistry::new();
    if !tools_on {
        return (registry, JobStore::default(), None);
    }
    // The exec policy set here is the one the runtime consults for every call,
    // and the one sub-agent registries clone — the single place config-driven
    // gating enters: the network mode, the OS-sandbox switch, and the
    // irreversible-outward exemptions.
    registry.set_policy(
        crate::execution_policy::ExecPolicy::default()
            .with_network_mode(config.sandbox_network)
            .with_sandbox_mode(config.sandbox_mode)
            .with_allow_irreversible(config.sandbox_allow_irreversible.clone()),
    );
    let mut job_store = JobStore::default();
    let boundary = match WorkspacePolicy::new_pinned(roots.clone()) {
        Ok(policy) => Some(policy),
        Err(error) => {
            warnings.push(format!("workspace tools disabled: {error}"));
            warnings.push(format!("shell tools disabled: {error}"));
            None
        }
    };
    if let Some(policy) = &boundary {
        registry
            .extend(workspace_tool_registry_from(policy.clone()))
            .expect("built-in workspace tool names must be unique");
        let (shell_tools, shell_jobs) =
            shell_tool_registry_from(policy.clone(), !config.sandbox_mode.is_os());
        registry
            .extend(shell_tools)
            .expect("built-in shell tool names must be unique");
        job_store = shell_jobs;
        registry
            .register(crate::root_grant::RequestWriteRootTool)
            .expect("built-in root grant tool name must be unique");
    }
    if web_enabled() {
        registry
            .extend(crate::web_tools::web_tool_registry(
                ui_lang,
                &crate::web_tools::WebBackend::from_config(config),
            ))
            .expect("built-in web tool names must be unique");
    }
    // The model's own task list: parent only (a child's work is one task) and
    // always, since it needs no boundary.
    registry
        .register(crate::todo_tool::TodoWriteTool)
        .expect("built-in todo tool name must be unique");
    // Mounted only when the index lists something: a tool whose every call
    // can only answer "no such skill" is tokens spent on a dead end.
    if !skills.is_empty() {
        registry
            .register(crate::skills::SkillTool::new(
                Arc::clone(skills),
                ui_lang.clone(),
            ))
            .expect("built-in skill tool name must be unique");
    }
    (registry, job_store, boundary)
}

/// Whether the L2 web tools (`web_search`, `fetch_url`) are mounted. On by
/// default; set `DEEP_CODE_DISABLE_WEB` to any non-empty value other than
/// `0`/`false`/`off`/`no` (case-insensitive; blank counts as unset) to gate
/// them off, e.g. for network-restricted or audit-sensitive sessions.
#[must_use]
pub fn web_enabled() -> bool {
    flag_enabled(
        std::env::var(crate::config::DISABLE_WEB_ENV)
            .ok()
            .as_deref(),
    )
}

/// Whether any model-facing tool is mounted. On by default; set
/// `DEEP_CODE_DISABLE_TOOLS` to any non-empty value other than
/// `0`/`false`/`off`/`no` (case-insensitive; blank counts as unset) to run a
/// pure-chat session: no workspace, shell, web, skill or `todo_write` tool is
/// registered, so the request carries an empty tool list. See
/// `build_tool_registry`, which is the one place this is consulted.
#[must_use]
pub fn tools_enabled() -> bool {
    flag_enabled(
        std::env::var(crate::config::DISABLE_TOOLS_ENV)
            .ok()
            .as_deref(),
    )
}

/// The one reading every `DEEP_CODE_DISABLE_*` switch shares: unset, or an
/// explicit "not disabled" spelling, leaves the capability on; any other set
/// value — a typo included — turns it off, because each of these gates exists
/// for a session that must not do the thing.
///
/// One function rather than one per switch: `web_enabled` and `tools_enabled`
/// answered this identically by copying each other, and the copy's comment
/// promised the two readings would stay identical. That is a promise prose
/// cannot keep once someone edits one of them, and these are the switches
/// sessions are run under when they must not act.
fn flag_enabled(disable_flag: Option<&str>) -> bool {
    match disable_flag {
        None => true,
        Some(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        ),
    }
}

#[must_use]
pub fn runtime_system_prompt(
    roots: &WorkspaceRoots,
    instructions: &ProjectInstructions,
    skills: &SkillRegistry,
) -> String {
    let tools = tools_enabled();
    let base = build_runtime_system_prompt(DEFAULT_SYSTEM_PROMPT, skills, instructions, tools);
    if !tools {
        // A pure-chat session has no workspace to speak of: it is handed no tool
        // that could read one, so listing the files would only invite talk about
        // a repository the model cannot open.
        return base;
    }
    let summary = build_workspace_summary(&roots.primary, &roots.extras);
    format!(
        "{base}\n\n{summary}\n\nTrace callers and aliases with grep_files before reading files. Use its matching lines and context when sufficient. Give each check its own shell call in the appropriate cwd. The tool already captures output and exit code. Run status, diff and other inspections in separate calls. Report the exact scope and failing evidence, and rerun affected checks after edits."
    )
}

/// Rebuild with grants already held by this process. Their canonical spelling
/// is the approved identity, so resolving an old spelling to a new directory
/// must narrow the grant set rather than act like a fresh `--add-dir`.
pub fn relaunch_runtime(
    config: &AgentConfig,
    mut roots: WorkspaceRoots,
    resume: Option<SessionRecord>,
) -> std::io::Result<LaunchedRuntime> {
    validate_launch_model(config)?;
    let warnings = validate_inherited_roots(&mut roots)?;
    let mut launched = launch_runtime_pinned(config, roots, resume)?;
    launched.warnings.splice(0..0, warnings);
    Ok(launched)
}

/// Prepare an authenticated session replacement without saving it. The caller
/// may discard the runtime while a switch is still cancellable; only after
/// adopting it should the caller request persistence with
/// [`AgentRuntime::flush_session`].
pub fn prepare_runtime_resume(
    config: &AgentConfig,
    mut roots: WorkspaceRoots,
    record: SessionRecord,
) -> std::io::Result<LaunchedRuntime> {
    validate_launch_model(config)?;
    let mut warnings = validate_inherited_roots(&mut roots)?;
    let session = prepare_resumed_session(record, roots.primary, roots.extras)?;
    if session.store.is_none() {
        return Err(std::io::Error::other(session.warnings.join("; ")));
    }
    let mut launched = finish_resume(config, session, &CancellationToken::new());
    warnings.append(&mut launched.warnings);
    launched.warnings = warnings;
    Ok(launched)
}

fn validate_launch_model(config: &AgentConfig) -> std::io::Result<()> {
    config
        .resolved_model()
        .map(drop)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))
}

fn validate_inherited_roots(roots: &mut WorkspaceRoots) -> std::io::Result<Vec<String>> {
    crate::pinned_dir::validate_pinned_workspace(&roots.primary)?;
    let mut warnings = Vec::new();
    roots.extras.retain(|root| {
        match crate::paths::canonicalize(root) {
            Ok(canonical) if canonical == *root && canonical.is_dir() => true,
            _ => {
                warnings.push(format!(
                    "dropping inherited write grant {}: it is no longer the directory that was approved; re-grant with /add-dir if intended",
                    root.display()
                ));
                false
            }
        }
    });
    roots.extras.retain(|root| *root != roots.primary);
    Ok(warnings)
}

/// Prepare a configuration replacement from controlled process memory. This
/// does not load or save a session file, so failed persistence cannot replace
/// the conversation with an older disk snapshot. The caller retires the old
/// runtime only after preparation succeeds.
pub fn prepare_runtime_reconfiguration(
    config: &AgentConfig,
    mut roots: WorkspaceRoots,
    snapshot: crate::runtime::LiveSessionSnapshot,
) -> std::io::Result<LaunchedRuntime> {
    validate_launch_model(config)?;
    let mut warnings = validate_inherited_roots(&mut roots)?;
    let mut record = snapshot.record;
    if record.workspace != roots.primary {
        return Err(std::io::Error::other(
            "live session belongs to another workspace",
        ));
    }
    record.extra_roots = roots.extras.clone();
    let instructions = ProjectInstructions::load(&roots.primary);
    warnings.extend(instructions.warnings.iter().cloned());
    let skills = Arc::new(discover_in_workspace(&roots.primary));
    record.set_system_prompt(runtime_system_prompt(&roots, &instructions, &skills));
    let store = match JsonSessionStore::for_pinned_workspace(&roots.primary) {
        Ok(mut store) => {
            store.claim_writer(&record.id, snapshot.writer)?;
            Some(store)
        }
        Err(error) if snapshot.persisted => return Err(std::io::Error::other(error)),
        Err(error) => {
            warnings.push(format!(
                "session persistence unavailable; this session will not be saved ({error})"
            ));
            None
        }
    };
    let session = ResumedSession {
        record,
        store,
        live_state: Some(snapshot.state),
        roots,
        warnings,
        instructions,
        skills,
    };
    let parent_cancel = CancellationToken::new();
    let ui_lang = SharedLang::new(Lang::from_env(&config.language));
    if config.api_key.is_some() {
        let client = DeepSeekClient::new(config.clone()).map_err(std::io::Error::other)?;
        return Ok(finish_resumed_launch(
            client,
            format!("DeepSeek {}", config.model),
            session,
            config,
            &parent_cancel,
            ui_lang,
        ));
    }
    Ok(finish_resumed_launch(
        EchoClient::new(ui_lang.clone()),
        "offline echo".to_string(),
        session,
        config,
        &parent_cancel,
        ui_lang,
    ))
}

/// Validate the configured model before creating or updating session state.
pub fn launch_runtime(
    config: &AgentConfig,
    roots: impl Into<WorkspaceRoots>,
    resume: Option<SessionRecord>,
) -> AgentResult<LaunchedRuntime> {
    config.resolved_model()?;
    let mut roots = roots.into();
    if let Ok(canonical) = crate::paths::canonicalize(&roots.primary) {
        roots.primary = canonical;
    }
    // Fresh user input is resolved once. Subsequent construction checks this
    // identity instead of authorizing whichever target a path later names.
    for extra in &mut roots.extras {
        if let Ok(canonical) = crate::paths::canonicalize(extra.as_path()) {
            *extra = canonical;
        }
    }
    Ok(launch_runtime_pinned(config, roots, resume)?)
}

fn launch_runtime_pinned(
    config: &AgentConfig,
    mut roots: WorkspaceRoots,
    resume: Option<SessionRecord>,
) -> std::io::Result<LaunchedRuntime> {
    let parent_cancel = CancellationToken::new();
    // `--add-dir $(pwd)` and friends: an extra equal to the primary grants
    // nothing (the workspace is always writable) and would list the workspace
    // as its own "additional" root in the startup banner, summary and record.
    // Enforcement already dedupes inside WorkspacePolicy; this keeps the
    // display surfaces honest. Both spellings are checked because CLI extras
    // arrive canonical while the primary may not be.
    let primary_raw = roots.primary.clone();
    let primary_canonical = crate::paths::canonicalize(&roots.primary).ok();
    roots
        .extras
        .retain(|extra| *extra != primary_raw && Some(extra) != primary_canonical.as_ref());

    if let Some(record) = resume {
        // The workspace the CALLER launched in wins over the one the record
        // claims, and the record's grants are re-vetted. Both because the
        // record is a model-writable file: it lives at
        // `<workspace>/.deep-code/sessions/<id>.json`, inside the primary
        // writable root, and `-c` selects the newest host-authenticated record
        // by its signed `updated_at_ms`. Taking `record.workspace` on trust let a
        // written record move the primary root anywhere — `/` included — and
        // took the session store along with it.
        return launch_resumed(config, record, primary_raw, roots.extras, &parent_cancel);
    }

    // Read here, once per launch — this is the "read at startup / `/clear`"
    // moment the AGENTS.md semantics promise (resume has its own, below).
    let instructions = ProjectInstructions::load(&roots.primary);
    // Discovered once and shared: the prompt's index and the `skill` tool must
    // describe the same set.
    let skills = Arc::new(discover_in_workspace(&roots.primary));
    let prompt = runtime_system_prompt(&roots, &instructions, &skills);
    let ui_lang = SharedLang::new(Lang::from_env(&config.language));
    if config.api_key.is_some()
        && let Ok(client) = DeepSeekClient::new(config.clone())
    {
        let parts = LaunchParts::fresh(
            format!("DeepSeek {}", config.model),
            roots,
            ui_lang,
            instructions,
            skills,
        );
        return Ok(launch_fresh(client, parts, config, &prompt, &parent_cancel));
    }

    let parts = LaunchParts::fresh(
        "offline echo (set DEEPSEEK_API_KEY for DeepSeek)".to_string(),
        roots,
        ui_lang.clone(),
        instructions,
        skills,
    );
    Ok(launch_fresh(
        EchoClient::new(ui_lang),
        parts,
        config,
        &prompt,
        &parent_cancel,
    ))
}

/// Launch a new (non-resumed) runtime for any client: persist the session if
/// the store is available, fall back to an in-memory one with a warning.
fn launch_fresh<C: LlmClient + Clone + 'static>(
    client: C,
    mut parts: LaunchParts,
    config: &AgentConfig,
    prompt: &str,
    parent_cancel: &CancellationToken,
) -> LaunchedRuntime {
    let workspace = parts.roots.primary.clone();
    // Decide persistence before assembling tools: the fallback path must not
    // rebuild (and silently drop) a full extensions set, and the failure
    // reason must reach the user instead of being swallowed.
    let persisted = match prepare_persisted_session(&parts.roots, prompt) {
        Ok(pair) => Some(pair),
        Err(reason) => {
            parts.warnings.push(format!(
                "session persistence unavailable; this session will not be saved ({reason})"
            ));
            None
        }
    };
    assemble_launch(
        client,
        parts,
        config,
        parent_cancel,
        |client, tools| match persisted {
            Some((store, record)) => {
                let session_id = record.id.as_str().to_string();
                (
                    AgentRuntime::from_session_record(client, tools, record, store, config.clone()),
                    Some(session_id),
                )
            }
            None => (
                AgentRuntime::from_record(
                    client,
                    tools,
                    SessionRecord::new(workspace, prompt),
                    None,
                    config.clone(),
                ),
                None,
            ),
        },
    )
}

/// What a launch has settled before the shared assembly runs: the label the UI
/// shows for the backend, the roots the tools are fenced to, the warnings
/// collected so far, and the language handle.
struct LaunchParts {
    backend_label: String,
    roots: WorkspaceRoots,
    warnings: Vec<String>,
    ui_lang: SharedLang,
    instructions: ProjectInstructions,
    skills: Arc<SkillRegistry>,
}

impl LaunchParts {
    /// Parts for a fresh launch. The instruction loader's own complaints (a
    /// refused symlink, a cut) open the warning list: they are about the
    /// prompt this very launch is about to send.
    fn fresh(
        backend_label: String,
        roots: WorkspaceRoots,
        ui_lang: SharedLang,
        instructions: ProjectInstructions,
        skills: Arc<SkillRegistry>,
    ) -> Self {
        Self {
            backend_label,
            roots,
            warnings: instructions.warnings.clone(),
            ui_lang,
            instructions,
            skills,
        }
    }
}

/// The tail every launch shares once its client and parts are settled: build
/// the parent tools around the client, hand them to `make_runtime` — the one
/// step that differs (a fresh launch chooses between a persisted record and an
/// in-memory prompt; a resume always has its record) — then attach the
/// workspace helpers and package the `LaunchedRuntime`. One body, so no arm
/// can forget a `.with_ui_lang` or derive `offline` differently: the
/// fresh and resumed paths used to spell these thirty lines twice.
fn assemble_launch<C: LlmClient + Clone + 'static>(
    client: C,
    mut parts: LaunchParts,
    config: &AgentConfig,
    parent_cancel: &CancellationToken,
    make_runtime: impl FnOnce(C, ToolRegistry) -> (AgentRuntime, Option<String>),
) -> LaunchedRuntime {
    // Taken out first: the tool build appends to the list while it reads the
    // rest of the parts.
    let mut warnings = std::mem::take(&mut parts.warnings);
    let client = Arc::new(client);
    // Built here rather than after the tools, because the child runtimes
    // constructed inside `build_parent_tools` share THIS handle: one atomic, so
    // Shift+Tab reaches a running child's gate exactly as it reaches the
    // parent's own tools. A second instance for the children would freeze them
    // at whatever the mode was at spawn.
    let permission_mode = SharedPermissionMode::new(config.default_permission_mode);
    let ParentTools {
        registry: tools,
        subagent_manager,
        job_store,
        shutdown,
        boundary,
    } = build_parent_tools(
        Arc::clone(&client),
        config,
        &parts,
        parent_cancel,
        &permission_mode,
        &mut warnings,
    );
    let LaunchParts {
        backend_label,
        roots,
        ui_lang,
        instructions,
        skills,
        warnings: _,
    } = parts;
    let (runtime, session_id) = make_runtime((*client).clone(), tools);
    let runtime = attach_workspace_helpers(runtime, &roots.primary, config, &mut warnings)
        .with_job_store(job_store.clone())
        .with_boundary(boundary)
        .with_compact_instructions(instructions.compact_instructions.clone())
        .with_permission_mode(permission_mode.clone())
        .with_ui_lang(ui_lang);
    LaunchedRuntime {
        handle: Arc::new(runtime),
        sandbox_off: !config.sandbox_mode.is_os(),
        backend_label,
        session_id,
        resume_record: None,
        subagent_manager,
        job_store,
        stop_hook: shutdown,
        offline: client.provider_name() == EchoClient::PROVIDER,
        warnings,
        permission_mode,
        extra_roots: roots.extras,
        instructions,
        skills,
    }
}

/// Create the session store and save the fresh record, returning the reason
/// on failure so the caller can surface it.
fn prepare_persisted_session(
    roots: &WorkspaceRoots,
    system_prompt: &str,
) -> Result<(JsonSessionStore, SessionRecord), String> {
    let mut store = JsonSessionStore::for_pinned_workspace(&roots.primary)
        .map_err(|error| error.to_string())?;
    let mut record = SessionRecord::new(roots.primary.clone(), system_prompt)
        .with_extra_roots(roots.extras.clone());
    store
        .claim_writer(&record.id, None)
        .map_err(|error| error.to_string())?;
    if tools_enabled() {
        record.workspace_baseline = crate::WorkspaceBaseline::capture(&roots.primary);
    }
    store.save(&mut record).map_err(|error| error.to_string())?;
    Ok((store, record))
}

/// What `launch_resumed` has settled before it picks a client backend: the
/// vetted record, its store, the effective roots, and the warnings collected so
/// far. One value for the shared tail below instead of four loose parameters.
struct ResumedSession {
    record: SessionRecord,
    store: Option<JsonSessionStore>,
    live_state: Option<crate::runtime::LiveSessionState>,
    roots: WorkspaceRoots,
    warnings: Vec<String>,
    instructions: ProjectInstructions,
    skills: Arc<SkillRegistry>,
}

/// The resumed launch for either client backend: rebuild the runtime from the
/// vetted record, then the assembly every launch shares ([`assemble_launch`]).
/// The two arms of `launch_resumed` (DeepSeek and echo) differ only in the
/// client and the label — `offline` is derived from the client — so they meet
/// here, and this in turn meets `launch_fresh` in the shared tail.
fn finish_resumed_launch<C: LlmClient + Clone + 'static>(
    client: C,
    backend_label: String,
    session: ResumedSession,
    config: &AgentConfig,
    parent_cancel: &CancellationToken,
    ui_lang: SharedLang,
) -> LaunchedRuntime {
    let ResumedSession {
        record,
        store,
        live_state,
        roots,
        warnings,
        instructions,
        skills,
    } = session;
    let effective_record = record.clone();
    let mut launched = assemble_launch(
        client,
        LaunchParts {
            backend_label,
            roots,
            warnings,
            ui_lang,
            instructions,
            skills,
        },
        config,
        parent_cancel,
        |client, tools| {
            let session_id = store.as_ref().map(|_| record.id.as_str().to_string());
            (
                AgentRuntime::from_record(client, tools, record, store, config.clone())
                    .with_live_state(live_state),
                session_id,
            )
        },
    );
    launched.resume_record = Some(effective_record);
    launched
}

fn launch_resumed(
    config: &AgentConfig,
    record: SessionRecord,
    caller_workspace: PathBuf,
    cli_extras: Vec<PathBuf>,
    parent_cancel: &CancellationToken,
) -> std::io::Result<LaunchedRuntime> {
    let fallback_roots = WorkspaceRoots::new(caller_workspace.clone(), cli_extras.clone());
    let mut session = match prepare_resumed_session(record, caller_workspace, cli_extras) {
        Ok(session) => session,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            let mut launched = launch_runtime_pinned(config, fallback_roots, None)?;
            launched.warnings.insert(
                0,
                format!("{error}; starting a new session and preserving the original file"),
            );
            return Ok(launched);
        }
        Err(error) => return Err(error),
    };
    let Some(store) = session.store.as_ref() else {
        let mut launched = launch_runtime_pinned(config, session.roots, None)?;
        launched.warnings.splice(0..0, session.warnings);
        return Ok(launched);
    };
    // Save refreshed grants and prompt even when the caller exits before its
    // first turn. Cancellable UI preparation instead defers this until commit.
    if let Err(error) = store.save(&mut session.record) {
        session
            .warnings
            .push(format!("failed to persist resumed session grants: {error}"));
    }
    Ok(finish_resume(config, session, parent_cancel))
}

fn prepare_resumed_session(
    mut record: SessionRecord,
    caller_workspace: PathBuf,
    cli_extras: Vec<PathBuf>,
) -> std::io::Result<ResumedSession> {
    let mut warnings = Vec::new();
    // The session file is writable from inside the workspace. A root-only tag
    // therefore cannot make the transcript trustworthy: a forged user/image
    // entry would still be sent to the provider on the next turn. Verify the
    // complete record before any entry reaches `Session::from_entries`.
    if !crate::session_integrity::verify_record(&mut record) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "cannot resume session {}: missing or invalid host authorship tag",
                record.id.as_str(),
            ),
        ));
    }
    let store = match JsonSessionStore::for_pinned_workspace(&caller_workspace) {
        Ok(mut store) => {
            store.claim_writer(&record.id, None)?;
            store.verify_resume_revision(&record)?;
            Some(store)
        }
        Err(error) => {
            warnings.insert(0, format!("session store unavailable: {error}"));
            None
        }
    };
    // Do the grants in this record actually come from this host?
    //
    // The floor below can only refuse what is *categorically* off limits —
    // the filesystem root, the home directory, credential stores. It cannot
    // refuse `~/.cargo` (a `rustc-wrapper` there runs on the next build),
    // `~/Library/LaunchAgents` (runs at next login) or `~/.config/git` (alias
    // code execution), because those are ordinary directories that a human
    // might well grant on purpose. No enumeration of dangerous paths is ever
    // complete, so the grants are authenticated instead of judged: a record
    // the model wrote can still say anything, it just cannot be believed.
    //
    // Verified LAST, after the roots below have been resolved, and only for a
    // record that belongs to the workspace being resumed. Both conditions are
    // load-bearing; see `verify_recorded_grants`.
    //
    // The primary root is where the USER launched, not where the record says
    // the session lived. The record is an ordinary write target for the model
    // (it sits inside the primary root) and `-c` ranks candidates by a
    // timestamp field read out of the file itself, so `record.workspace` is
    // model-controlled input — taking it on trust moved both the write
    // boundary and the session store wherever it pointed.
    //
    // It also happens to be the right answer for the honest case: a workspace
    // that was moved or copied resumes against where it is now instead of the
    // path it was recorded at.
    // Compared canonically so a benign respelling (`/tmp` vs `/private/tmp` on
    // macOS, a trailing slash) is not reported as a redirect on every resume.
    // Anything that does not resolve to the same directory — including a
    // recorded path that no longer resolves at all — yields to the caller's.
    //
    // Kept for the tag check below: the signature covers this string, so
    // verifying has to use it and not the substituted value.
    let recorded_workspace = record.workspace.clone();
    let same_workspace = match (
        crate::paths::canonicalize(&record.workspace).ok(),
        crate::paths::canonicalize(&caller_workspace).ok(),
    ) {
        (Some(recorded), Some(caller)) => recorded == caller,
        _ => false,
    };
    if !same_workspace {
        warnings.push(format!(
            "resumed session was recorded at {}; using the current workspace {} instead",
            record.workspace.display(),
            caller_workspace.display()
        ));
    }
    record.workspace = caller_workspace;
    // Does this record's grant list come from this host AND belong to this
    // workspace? Checked over the list as recorded — before the resolution pass
    // below removes anything — so that a since-deleted sibling repo costs only
    // its own grant instead of invalidating the tag for the rest.
    //
    // `same_workspace` is a CONDITION of the tag, not merely context for it.
    // The signature covers the workspace, but it is verified against the
    // record's own `workspace` field, so a record copied verbatim into a
    // different workspace verifies happily — and the substitution just above
    // then swaps in the caller's workspace while leaving the grants in place.
    // A grant approved in one checkout could be lifted into every other
    // checkout on the host, which is exactly what putting the workspace in the
    // signed message was supposed to prevent. Requiring the two to agree is
    // what makes its presence there mean anything. The honest moved-workspace
    // case loses its grants as well: those roots were vetted relative to
    // somewhere else, the move is already reported, and narrowing is the safe
    // direction.
    let authentic = same_workspace
        && crate::session_integrity::verify_roots(
            record.id.as_str(),
            &recorded_workspace,
            &record.extra_roots,
            record.extra_roots_mac.as_deref(),
        );
    if !authentic && !record.extra_roots.is_empty() {
        warnings.push(format!(
            "dropping {} write grant(s) recorded in this session: they carry no valid \
             authorship tag for this workspace, and the session file is itself writable by \
             the model. Re-grant with --add-dir if you meant them.",
            record.extra_roots.len()
        ));
        record.extra_roots.clear();
    }
    // A recorded grant whose directory no longer resolves is dropped HERE,
    // with a warning, not handed to WorkspacePolicy. The policy constructor
    // is deliberately fail-closed, and `build_tool_registry` degrades a
    // constructor error into "that tool group is disabled" — so one stale
    // `--add-dir` entry (a sibling repo since deleted) would otherwise strip
    // a resumed session of ALL file and shell tools, with no way to remove
    // the grant. At launch a human is present and the warning is visible;
    // narrowing the session and saying so is the safe direction.
    let primary_canonical = crate::paths::canonicalize(&record.workspace).ok();
    // `retain_mut`, and the canonical value is written back: the floor below
    // vets `canonical`, but what gets ENFORCED is whatever this vector holds —
    // `WorkspacePolicy::new` canonicalizes it again on its own. Keeping the raw
    // spelling made those two disagree, which is the display-versus-grant split
    // the approval panel was hardened against, reappearing on the persistence
    // channel: a record naming `<workspace>/docs` (a symlink the model planted)
    // showed the user a path inside the repo on the startup banner and in the
    // rebuilt system prompt, while the boundary was wherever the link pointed.
    // A bare `..` was worse still — displayed verbatim, enforced against the
    // process cwd.
    record.extra_roots.retain_mut(|root| {
        let canonical = crate::paths::canonicalize(root)
            .ok()
            .filter(|path| path.is_dir());
        let Some(canonical) = canonical else {
            warnings.push(format!(
                "dropping recorded --add-dir grant {}: directory no longer resolves",
                root.display()
            ));
            return false;
        };
        // Re-vetted against the same floors a model-requested grant clears,
        // for the same reason: a record is a file the model can write, so a
        // root arriving this way has nobody vouching for it either. Without
        // this, writing `extra_roots: ["/"]` (or `~/.ssh`) into a record and
        // letting `-c` pick it up skipped every check the approval flow adds.
        if let Some(reason) = crate::workspace_policy::refuse_as_unattended_root(&canonical) {
            warnings.push(format!(
                "dropping recorded grant {}: {reason}",
                canonical.display()
            ));
            return false;
        }
        // A grant equal to the workspace is covered by the primary root;
        // dropped silently (nothing is lost) so the banner and summary never
        // list the workspace as its own "additional" root.
        if Some(&canonical) == primary_canonical.as_ref() {
            return false;
        }
        // The tag authenticates this path's SPELLING. Every path that reaches
        // the record through `prepare_record` was already canonical when it
        // was signed, so a recorded root that no longer resolves to itself is a
        // root whose meaning changed after it was approved — a symlink planted
        // over an approved directory redirects the grant without forging
        // anything, because the signature covers `<ws>/docs` while what gets
        // enforced is wherever `<ws>/docs` now points. Dropping just this root
        // rather than the whole list keeps one swapped entry from costing the
        // others, and the tag check below still covers the list as a whole.
        if &canonical != root {
            warnings.push(format!(
                "dropping recorded grant {}: it now resolves to {}, so it is no longer the \
                 directory that was approved",
                root.display(),
                canonical.display()
            ));
            return false;
        }
        *root = canonical;
        true
    });
    // Grants persist with the session: the record's extras are restored, and
    // any `--add-dir` passed on the resume command line is merged in. The
    // union is written back through the record, so the next plain `-c` keeps
    // every grant the session ever received.
    for extra in cli_extras {
        if primary_canonical.as_deref() == Some(extra.as_path()) {
            continue;
        }
        if !record.extra_roots.contains(&extra) {
            record.extra_roots.push(extra);
        }
    }
    let roots = WorkspaceRoots::new(record.workspace.clone(), record.extra_roots.clone());
    // The model reads its write boundary from the system prompt, and the
    // saved prompt names only the grants that existed when the session was
    // created — a root added on `-c --add-dir` (README's own mid-task flow)
    // would be enforceable yet invisible: the summary is what tells the model
    // absolute paths into that root are worth trying at all. Rebuild it from
    // the effective roots; a stale grant dropped above likewise stops being
    // advertised. Costs one provider prefix-cache miss on the resumed
    // conversation; an unusable grant costs the whole feature.
    // Re-read on resume for the same reason the prompt is rebuilt at all: a
    // resumed conversation should carry the instructions as they are now, not
    // as they were when the record was born.
    let instructions = ProjectInstructions::load(&roots.primary);
    warnings.extend(instructions.warnings.iter().cloned());
    let skills = Arc::new(discover_in_workspace(&roots.primary));
    let mut prompt = runtime_system_prompt(&roots, &instructions, &skills);
    let evidence = store
        .as_ref()
        .and_then(|s| s.session_evidence(&record, &CancellationToken::new()).ok())
        .unwrap_or_else(|| crate::TaskEvidence::from_entries(&record.entries));
    if let Some(note) = evidence.handoff_note() {
        prompt.push_str(&format!("\n\n{note}"));
    }
    record.set_system_prompt(prompt);
    Ok(ResumedSession {
        record,
        store,
        live_state: None,
        roots,
        warnings,
        instructions,
        skills,
    })
}

fn finish_resume(
    config: &AgentConfig,
    session: ResumedSession,
    parent_cancel: &CancellationToken,
) -> LaunchedRuntime {
    let ui_lang = SharedLang::new(Lang::from_env(&config.language));
    if config.api_key.is_some()
        && let Ok(client) = DeepSeekClient::new(config.clone())
    {
        return finish_resumed_launch(
            client,
            format!("DeepSeek {} (resumed)", config.model),
            session,
            config,
            parent_cancel,
            ui_lang,
        );
    }

    finish_resumed_launch(
        EchoClient::new(ui_lang.clone()),
        "offline echo (resumed)".to_string(),
        session,
        config,
        parent_cancel,
        ui_lang,
    )
}

/// Reads the roots, the language handle and the instructions block from
/// `parts`; `warnings` is the same list `parts` carried, handed over separately
/// because this appends to it while the rest of the parts stay borrowed.
fn build_parent_tools<C: LlmClient + 'static>(
    client: Arc<C>,
    config: &AgentConfig,
    parts: &LaunchParts,
    parent_cancel: &CancellationToken,
    permission_mode: &SharedPermissionMode,
    warnings: &mut Vec<String>,
) -> ParentTools {
    build_parent_tools_gated(
        client,
        config,
        parts,
        parent_cancel,
        permission_mode,
        warnings,
        tools_enabled(),
    )
}

/// Whether the `agent` tool is mounted: this session mounts tools at all, AND a
/// child would have a boundary to work inside.
///
/// A predicate of its own because the second condition is unreachable today —
/// [`build_tool_registry`] hands back no boundary whenever the gate is off — so
/// as a condition inside the mount it cannot be pinned, and mutation testing
/// found the gate could be deleted with every test still green.
fn mounts_agent_tool(tools_on: bool, has_boundary: bool) -> bool {
    tools_on && has_boundary
}

/// [`build_parent_tools`] with the pure-chat gate handed in. `agent` is mounted
/// here, not in [`build_tool_registry`], so "a pure-chat session mounts no
/// tools" cannot rest on the boundary happening to be `None` — the reason it is
/// unmounted today, and nothing to do with this switch. Asking the gate again
/// is what makes the two independent.
fn build_parent_tools_gated<C: LlmClient + 'static>(
    client: Arc<C>,
    config: &AgentConfig,
    parts: &LaunchParts,
    parent_cancel: &CancellationToken,
    permission_mode: &SharedPermissionMode,
    warnings: &mut Vec<String>,
    tools_on: bool,
) -> ParentTools {
    let roots = &parts.roots;
    let ui_lang = &parts.ui_lang;
    let (mut registry, job_store, boundary) =
        build_tool_registry(tools_on, roots, config, warnings, ui_lang, &parts.skills);
    // Sub-agents inherit the parent's live boundary; without one (workspace
    // unresolvable — the fs tool groups are disabled too) there is nothing a
    // child could correctly work inside, so the dispatch tool stays unmounted.
    let (subagent_manager, shutdown): (SharedSubAgentManager, Box<dyn Fn() + Send + Sync>) =
        if mounts_agent_tool(tools_on, boundary.is_some())
            && let Some(policy) = &boundary
        {
            let extensions = attach_agent_extensions(
                &mut registry,
                client,
                config.clone(),
                policy.clone(),
                parent_cancel.clone(),
                permission_mode.clone(),
                &parts.instructions,
            );
            let shutdown: Box<dyn Fn() + Send + Sync> = Box::new({
                let extensions = Arc::clone(&extensions);
                move || extensions.cancel_all_running()
            });
            (extensions.subagent_manager(), shutdown)
        } else {
            // A missing boundary is a degradation only when tools were meant to be
            // mounted; a pure-chat session has none on purpose and needs no warning.
            if tools_on {
                warnings.push("sub-agent tools disabled: no workspace boundary".to_string());
            }
            let idle = Arc::new(std::sync::RwLock::new(
                crate::subagent::SubAgentManager::new(0),
            ));
            (idle, Box::new(|| ()))
        };
    // Checked against the FINISHED registry (extensions included): standing
    // consent is an exact-name match, so an entry no registered tool answers
    // to can never fire — and stays silently "configured" forever unless
    // someone says so here, the first place config and the full tool set meet.
    if tools_on {
        warn_unmatched_auto_allow(&registry, &config.approval_auto_allow, warnings);
    } else if !config.approval_auto_allow.is_empty() {
        // Every entry is unmounted by request, so the "did not mount" wording
        // would blame a gate the user set deliberately; name the real cause.
        warnings.push(
            "approval.auto_allow has no effect: this session mounts no tools \
             (DEEP_CODE_DISABLE_TOOLS)"
                .to_string(),
        );
    }
    ParentTools {
        registry,
        subagent_manager,
        job_store,
        shutdown,
        boundary,
    }
}

/// Warn about `approval.auto_allow` entries that pre-approve nothing, saying
/// WHICH of the three reasons applies. The registry is only what this session
/// mounted, not the tool universe, so treating every miss as "no such tool"
/// accused correct configs of being typos: run with `DEEP_CODE_DISABLE_WEB=1`
/// (a documented opt-out this repo's own release workflow sets) and a perfectly
/// good `fetch_url` entry was told it "matches no tool name — matching is
/// exact", every clause of which is false. Worse, one failed workspace boundary
/// unmounts eight tools at once and produced eight such lines on top of the
/// real "workspace tools disabled" one. (Counted, not estimated: a failed
/// boundary loses `read_file`, `list_dir`, `grep_files`, `write_file`,
/// `apply_patch`, `shell`, `job` and `request_write_root`; `fetch_url` and
/// `web_search` survive it, and `agent` is mounted by the extension pass.)
///
/// [`crate::execution_policy::ExecPolicy::classify_tool`] is the tool-name
/// universe (an exhaustive match on exact names), so it separates "not mounted here" from "no such tool".
/// Entries matching a mounted, ungated tool stay silent — harmless today,
/// meaningful if the tool ever gains a gate.
fn warn_unmatched_auto_allow(
    registry: &ToolRegistry,
    auto_allow: &[String],
    warnings: &mut Vec<String>,
) {
    if auto_allow.is_empty() {
        return;
    }
    let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
    let mut seen: Vec<&str> = Vec::new();
    let mut unmounted: Vec<&str> = Vec::new();
    for entry in auto_allow {
        // A repeated entry is one mistake, not two.
        if seen.contains(&entry.as_str()) {
            continue;
        }
        seen.push(entry.as_str());
        if entry == crate::root_grant::REQUEST_WRITE_ROOT_TOOL {
            warnings.push(format!(
                "approval.auto_allow entry \"{entry}\" has no effect: widening \
                 the write boundary always prompts"
            ));
        } else if names.iter().any(|name| name == entry) {
            // Mounted and gated (or ungated): the entry does its job.
        } else if crate::execution_policy::ExecPolicy::classify_tool(entry)
            != crate::execution_policy::ToolKind::Unknown
        {
            unmounted.push(entry);
        } else {
            warnings.push(format!(
                "approval.auto_allow entry \"{entry}\" matches no tool name — \
                 matching is exact (not a prefix), so it never pre-approves \
                 anything"
            ));
        }
    }
    // One line however many are unmounted — but it has to carry the cause
    // itself rather than defer to a warning elsewhere. A failed boundary does
    // report itself; `DEEP_CODE_DISABLE_WEB` does NOT (the state is visible
    // only under `/status`), and that is precisely the case this warning was
    // written for: `fetch_url, web_search` named with no reason anywhere.
    if !unmounted.is_empty() {
        warnings.push(format!(
            "approval.auto_allow entries name tools this session did not mount, \
             so they pre-approve nothing here: {} (a tool group can be off — \
             DEEP_CODE_DISABLE_WEB gates web_search/fetch_url — or the write \
             boundary failed to resolve, which warns separately)",
            unmounted.join(", ")
        ));
    }
}

/// Everything a launch assembles around the parent registry, in one bundle
/// (five positional returns had become unreadable at the call sites).
struct ParentTools {
    registry: ToolRegistry,
    subagent_manager: SharedSubAgentManager,
    job_store: JobStore,
    shutdown: Box<dyn Fn() + Send + Sync>,
    /// The session's live write boundary; `None` when the workspace could not
    /// be resolved (fs tool groups disabled).
    boundary: Option<WorkspacePolicy>,
}

fn attach_workspace_helpers(
    runtime: AgentRuntime,
    workspace: &Path,
    config: &AgentConfig,
    warnings: &mut Vec<String>,
) -> AgentRuntime {
    let runtime = runtime.with_checkpoints(workspace.to_path_buf(), warnings);
    // `[lsp] enabled = false` skips the manager entirely: no server spawns,
    // no post-edit polling latency.
    if config.lsp_enabled {
        runtime.with_diagnostics(workspace.to_path_buf())
    } else {
        runtime
    }
}

#[cfg(test)]
mod tests;
