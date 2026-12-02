mod jobs;
pub(crate) use jobs::is_diagnostic;

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::process::ChildStdin;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use std::path::{Path, PathBuf};

use crate::execution_policy::{RunIf, parse_unattended};
use crate::sandbox::{CommandForm, Enforcement, SandboxGuard, SandboxManager, SandboxPolicy};
use crate::tool::{RunAuthority, Tool, ToolCx, ToolError, ToolOutput, ToolRegistry, ToolUpdate};
#[cfg(test)]
use crate::workspace_policy::WorkspaceRoots;
use crate::workspace_policy::{WorkspacePolicy, invalid};
pub use jobs::JobStore;
use jobs::{
    ChunkFn, JobInput, JobKind, JobState, JobStatus, SharedBuffer, SpillOwner, cancel_job,
    job_output, job_page_output, kill_process_group, kill_process_tree, refresh_job,
    spawn_buffer_reader,
};

/// Strip provider/runtime secrets AND linker/shell code-injection vectors from a
/// tool subprocess before it is spawned.
///
/// The secrets live in the parent process environment because the LLM client
/// reads the API key at startup and the HTTP server reads the auth token on
/// bind — but no shell/job tool ever needs them. Removing them keeps an injected
/// command from lifting the key straight out of its own environment
/// (`echo $DEEPSEEK_API_KEY`, `curl -d "$DEEPSEEK_API_KEY"`). The injection
/// vectors ([`crate::config::SUBPROCESS_INJECTION_ENV`]) are stripped for a
/// different reason: so an inherited `LD_PRELOAD`/`DYLD_INSERT_LIBRARIES`/
/// `BASH_ENV` cannot run code the approved command string does not show.
///
/// This narrows exposure; it does not fully close it. A same-uid child can
/// still read the parent's `/proc/<ppid>/environ` (reads are not sandboxed),
/// which is out of scope for this hardening.
fn scrub_secret_env(cmd: &mut tokio::process::Command) {
    for var in crate::config::SUBPROCESS_SECRET_ENV {
        cmd.env_remove(var);
    }
    for var in crate::config::SUBPROCESS_INJECTION_ENV {
        cmd.env_remove(var);
    }
}

/// Teaches the model to mine the spill file instead of re-running commands
/// with grep/head filters just to see a different slice of the output.
/// Appended to all four shell/job descriptions — spilling is not a sandbox
/// concern, so confined and unconfined hosts behave identically.
const SPILL_DESC: &str = " Optional stdin sends UTF-8 bytes followed by EOF. Background start with interactive=true retains a pipe; action=input sends exact bytes, close_stdin sends EOF. These are pipes, not a PTY; programs may buffer output. Input dispatch is not proof of processing, and job IDs belong to this runtime only. Run build and test commands directly to preserve their exit code. The result includes bounded stdout/stderr and names the spill path for long output; use grep_files on that exact file to locate a diagnostic. If no file is available, use job action=tail with stream=stdout|stderr and start_byte to page through retained output; follow output_page.next_start_byte while has_more is true. A running stream with has_more=false needs more output before resuming. Bytes older than the retained range are unavailable from memory.";

/// Shell tool description for hosts whose sandbox really confines the command.
const SHELL_DESC_CONFINED: &str = "Run a foreground shell command in the workspace; output streams live and the process is killed at the timeout. Use it for git (status/diff/log), builds, and tests; start long-running processes (dev servers) with the job tool instead. Commands run sandboxed without network; set network=true when one needs it (installs, git remote ops) — a failed download/connection usually means the run lacked the network grant. Writes are confined to the granted roots (the workspace and --add-dir directories): a write outside them fails with e.g. 'Operation not permitted', and no retry, sudo or chmod can succeed — request the directory with the request_write_root tool instead (the user decides).";

/// Same, for hosts with no real confinement (see `SandboxCapabilities`). The
/// model is told the truth so it neither trusts a boundary that is absent nor
/// assumes it is offline when it is not.
const SHELL_DESC_UNCONFINED: &str = "Run a foreground shell command in the workspace; output streams live and the process is killed at the timeout. Use it for git (status/diff/log), builds, and tests; start long-running processes (dev servers) with the job tool instead. This host has NO OS sandbox confinement: commands are not restricted to the workspace and do have network access. Keep writes inside the workspace yourself and avoid destructive commands. Still set network=true when a command needs the network, so the user is asked first.";

/// Job tool description, confined host.
const JOB_DESC_CONFINED: &str = "Manage background shell jobs: action=start launches a command in the background, status/tail inspect it, cancel kills it. Jobs run sandboxed without network; a dev server that binds a port needs network=true on start. Writes are confined to the granted roots (workspace and --add-dir directories); a denied write cannot be fixed by retrying — request the directory with the request_write_root tool instead (the user decides).";

/// Shell tool description for `[sandbox] mode = "off"`.
///
/// A third text, not `SHELL_DESC_UNCONFINED`: that one says "this host has NO OS
/// sandbox", which is true on Windows or where the probe fails and false here —
/// the host has one, this session turned it off. The difference is not cosmetic,
/// because the recovery differs: an unconfined host has nothing to configure,
/// while this one is one config edit away from being confined again.
const SHELL_DESC_DISABLED: &str = "Run a foreground shell command in the workspace; output streams live and the process is killed at the timeout. Use it for git, builds, and tests; start long-running processes (dev servers) with the job tool instead. [sandbox] mode = \"off\" is in force for this session, so NOTHING confines these commands: they have this user's network access and can write anywhere this user can. Keep writes inside the workspace yourself and avoid destructive commands. Still set network=true for a command that needs the network, so the user is asked first (the declaration is what routes it through approval).";

/// Job tool description for `[sandbox] mode = "off"`.
const JOB_DESC_DISABLED: &str = "Manage background shell jobs: action=start launches a command in the background, status/tail inspect it, cancel kills it. [sandbox] mode = \"off\" is in force for this session, so jobs are not confined at all: they have this user's network access and can write anywhere this user can. Keep writes inside the workspace yourself. Still set network=true when starting something that binds a port or needs the network, so the user is asked first.";

/// Job tool description, unconfined host.
const JOB_DESC_UNCONFINED: &str = "Manage background shell jobs: action=start launches a command in the background, status/tail inspect it, cancel kills it. This host has NO OS sandbox confinement: jobs are not restricted to the workspace and do have network access. Still set network=true when starting something that binds a port or needs the network, so the user is asked first.";

/// Builds the description matching what this host actually enforces.
///
/// A partial host gets the confined body plus one sentence *per gap*, taken from
/// [`crate::sandbox::EnforcementGap::model_caveat`], rather than a fixed "kernel is
/// too old" paragraph. The fixed paragraph was wrong on most Linux machines: it
/// denied the write boundary outright, while the only gap below Linux 6.10 is
/// the device-`ioctl` one, which leaves that boundary fully intact. The model is
/// the surface that actually issues the write, so it is the last place a gap may
/// be rounded — in either direction.
///
/// Any confined host (Full or Partial) additionally gets `notes` — refusals the
/// sandbox imposes *by design* ([`crate::sandbox::sandbox_design_notes`]). A
/// deliberate denial the model will run into must be disclosed for the same
/// reason a gap must: its failure text ("Permission denied") reads exactly like
/// a write-boundary denial, and a model that cannot tell them apart chases
/// `/add-dir` over a failure no grant can fix.
/// The three bodies one tool can describe itself with, carried together so a
/// call site cannot transpose them.
///
/// Transposing two of these is the worst bug this file can have: it compiles,
/// the shape of the sentence is right, and the model is told the opposite of the
/// truth about its own confinement — which is exactly what shipped once, when
/// `[sandbox] mode = "off"` was wired to a cache slot while `describe` was still
/// handed the host's verdict.
#[derive(Clone, Copy)]
struct ConfinementBodies {
    /// The ordinary case: the host confines what it says it confines.
    confined: &'static str,
    /// This host has no backend that enforces anything (Windows' Job Object, or
    /// a probe that failed).
    unconfined: &'static str,
    /// `[sandbox] mode = "off"`: the host has one, this session is not using it.
    disabled: &'static str,
}

const SHELL_BODIES: ConfinementBodies = ConfinementBodies {
    confined: SHELL_DESC_CONFINED,
    unconfined: SHELL_DESC_UNCONFINED,
    disabled: SHELL_DESC_DISABLED,
};

const JOB_BODIES: ConfinementBodies = ConfinementBodies {
    confined: JOB_DESC_CONFINED,
    unconfined: JOB_DESC_UNCONFINED,
    disabled: JOB_DESC_DISABLED,
};

fn describe(
    bodies: ConfinementBodies,
    disabled: bool,
    enforcement: &Enforcement,
    notes: &[&str],
) -> String {
    // `disabled` is checked first and does not consult the probe at all: the
    // probe answers what this HOST can enforce, and `[sandbox] mode = "off"` is
    // a decision that overrides it. Reading the probe here was a real bug — the
    // unconfined slot was selected but `describe` was still handed the host's
    // verdict, so a normal macOS/Linux machine got the confined text while the
    // commands ran bare.
    if disabled {
        return format!("{}{SPILL_DESC}", bodies.disabled);
    }
    if !enforcement.is_enforced() {
        return format!("{}{SPILL_DESC}", bodies.unconfined);
    }
    // Spill is tool behavior, not a sandbox property: it joins the body on
    // both branches, BEFORE the enforcement caveats — design notes keep the
    // last word about what the sandbox refuses.
    let mut text = format!("{}{SPILL_DESC}", bodies.confined);
    for gap in enforcement.gaps() {
        text.push(' ');
        text.push_str(gap.model_caveat());
    }
    for note in notes {
        text.push(' ');
        text.push_str(note);
    }
    text
}

/// The sentence the model reads about its own confinement.
///
/// `disabled` is `[sandbox] mode = "off"` for this registry, and it must reach
/// `describe` rather than only selecting a cache slot — see the branch there.
///
/// Memoized: `description()` is called for every tool-registry build (each
/// subagent gets one) and the answer cannot change under a running process. Two
/// slots, not one, because the two answers are different texts.
fn shell_description(disabled: bool) -> &'static str {
    static LIVE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static OFF: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let slot = if disabled { &OFF } else { &LIVE };
    slot.get_or_init(|| {
        describe(
            SHELL_BODIES,
            disabled,
            crate::sandbox::sandbox_enforcement(),
            crate::sandbox::sandbox_design_notes(),
        )
    })
}

/// Same two-slot shape as [`shell_description`].
fn job_description(disabled: bool) -> &'static str {
    static LIVE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static OFF: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let slot = if disabled { &OFF } else { &LIVE };
    slot.get_or_init(|| {
        describe(
            JOB_BODIES,
            disabled,
            crate::sandbox::sandbox_enforcement(),
            crate::sandbox::sandbox_design_notes(),
        )
    })
}

/// The sandbox manager a registry is built on: the real one, or the
/// not-confining one `[sandbox] mode = "off"` asks for.
fn sandbox_manager(unconfined: bool) -> SandboxManager {
    if unconfined {
        SandboxManager::without_confinement()
    } else {
        SandboxManager::new()
    }
}

/// Build, secret-scrub, sandbox-wrap and spawn one shell subprocess, then
/// confine it. Shared by the foreground and background job paths so both apply
/// the identical env-scrub + sandbox treatment; they differ only afterwards in
/// how they read output and whether they retain the child handle.
/// The roots a sandboxed command may write: the workspace boundary, plus the
/// ecosystem cache directories **when this call holds egress**.
///
/// Keyed on the call's egress rather than on the session's mode, and that is the
/// point: the cache grant exists so a package manager can write its own cache
/// while it downloads — one capability, not two. Keying it on "yolo or
/// `network = always`" meant the canonical case, `npm install` with a declared
/// `network: true` the user approved under the default `network = "prompt"`,
/// still died on EPERM in `~/.npm/_cacache` — the very failure these roots were
/// added for. A granted child had it worse: egress from its own `Always` policy
/// and no cache, because the check read the global config instead of the policy
/// in force.
///
/// Egress is still never implied by trust (reads stay broad, so an auto-allowed
/// command must not be able to send what it read): this asks only whether the
/// sandbox will let THIS call reach the network.
///
/// One function for both the foreground shell and the background job, so the
/// grant cannot reach one path and not the other.
fn sandbox_roots(root: &WorkspacePolicy, cx: &ToolCx) -> Vec<PathBuf> {
    let mut roots = root.granted_roots();
    if cx.sandbox_policy().has_network_access() {
        for cache in crate::paths::tool_cache_roots() {
            if !roots.contains(&cache) {
                roots.push(cache);
            }
        }
    }
    roots
}

struct SpawnOptions<'a> {
    cwd: &'a Path,
    policy: &'a SandboxPolicy,
    stdin_piped: bool,
}

fn spawn_confined(
    sandbox: &SandboxManager,
    granted_roots: &[PathBuf],
    form: CommandForm<'_>,
    options: SpawnOptions<'_>,
    tool_name: &str,
    error_context: &str,
) -> Result<(tokio::process::Child, Option<SandboxGuard>), ToolError> {
    let SpawnOptions {
        cwd,
        policy,
        stdin_piped,
    } = options;
    // Refuse rather than run bare when the policy wanted a sandbox but this
    // host has no backend: the safety model treats the OS sandbox as the real
    // boundary, so a command that would otherwise escape unconfined must not
    // silently run (mirrors the eval harness's own refuse-if-unenforceable guard).
    if sandbox.sandbox_unavailable_for(policy) {
        // Include the probe's own diagnosis and a next step. Without them this
        // read as "this platform is unsupported" with nothing to act on — the
        // detail says *why* (e.g. "Landlock unavailable: ..."), and `doctor`
        // prints the full capability report.
        let detail = crate::sandbox::detect_capabilities().detail;
        return Err(ToolError::exec_failed(
            tool_name,
            format!(
                "{error_context}: refusing to run without an OS sandbox — the command \
                 would run with unconfined host access. Cause: {detail}. Run \
                 `doctor` for the full sandbox report."
            ),
        ));
    }
    // `mut` is only exercised by the Unix process-group call below; on other
    // platforms the binding is moved as-is into `Command::from`.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut std_cmd = sandbox
        .wrap_command(form, cwd, granted_roots, policy)
        .map_err(|detail| {
            ToolError::exec_failed(
                tool_name,
                format!(
                    "{error_context}: refusing to run — the OS sandbox could not be \
                     applied to this command: {detail}"
                ),
            )
        })?;
    // Own process group (Unix) so timeout/cancel/shutdown can kill the whole
    // group via `kill_process_tree`, not just the immediate shell (a `setsid`
    // escapee is the documented residual there).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }
    let mut cmd = tokio::process::Command::from(std_cmd);
    scrub_secret_env(&mut cmd);
    // Never inherit the terminal. A pipe exists only for explicitly supplied
    // input or an explicitly interactive background job.
    cmd.stdin(if stdin_piped {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|error| ToolError::exec_failed(tool_name, format!("{error_context}: {error}")))?;
    let guard = sandbox.confine_spawned(&child);
    Ok((child, guard))
}

/// One process of a shell/job call, and how it is gated on the one before it.
struct Step {
    form: StepForm,
    run_if: RunIf,
}

/// The form a launcher receives for one step (see [`CommandForm`]).
enum StepForm {
    /// The command line, for the platform shell: the text a human approved.
    Text(String),
    /// A program word and its arguments, executed directly.
    Argv(Vec<String>),
}

impl StepForm {
    fn as_command_form(&self) -> CommandForm<'_> {
        match self {
            Self::Text(command) => CommandForm::Text(command),
            Self::Argv(argv) => CommandForm::Argv(argv),
        }
    }
}

/// Model-facing refusal for a command cleared to run unattended whose text the
/// unattended parser cannot read. Unreachable through the gate — trust, the
/// accept-edits allowance and the session key all require that parse — so
/// reaching it means a rule and the executor disagree, which is exactly the
/// mismatch this refusal exists for. Never a fallback to the shell.
const UNATTENDED_UNPARSABLE: &str = "this command was cleared to run without a prompt, but it \
uses shell syntax the gate does not read (a pipe, redirection, an expansion, or an unterminated \
quote), so it was not run: an unattended command is executed without a shell. Simplify it, or \
the user can approve it as written.";

/// What to run for `command`, decided by who let it run ([`RunAuthority`]).
/// Approved text goes to the shell as written — one step. A command nobody
/// read becomes the argv sequence the policy's own parse produced, one step per
/// simple command, chained by the shell's rules for `&&` and `;`.
fn steps_for(
    command: &str,
    authority: RunAuthority,
    tool_name: &str,
) -> Result<Vec<Step>, ToolError> {
    match authority {
        RunAuthority::Approved => Ok(vec![Step {
            form: StepForm::Text(command.to_string()),
            run_if: RunIf::Always,
        }]),
        RunAuthority::Parse => parse_unattended(command)
            .map(|commands| {
                commands
                    .into_iter()
                    .map(|parsed| Step {
                        form: StepForm::Argv(parsed.argv),
                        run_if: parsed.run_if,
                    })
                    .collect()
            })
            .ok_or_else(|| ToolError::exec_failed(tool_name, UNATTENDED_UNPARSABLE)),
    }
}

/// Await the reader tasks so the final pipe chunks land in the buffers (a bare
/// yield loses them under scheduler load). EOF is prompt once the child is
/// gone; the cap guards a lingering grandchild that inherited the pipe and
/// keeps it open past the parent's exit.
///
/// Returns whether both reader tasks joined successfully before the deadline. Spill
/// lifetime is owned by the caller for the entire foreground sequence.
async fn drain_readers(
    stdout_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    stdout: &SharedBuffer,
    stderr: &SharedBuffer,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let (stdout_ok, stderr_ok) = tokio::join!(
        drain_reader(stdout_task, stdout, "stdout", deadline),
        drain_reader(stderr_task, stderr, "stderr", deadline),
    );
    stdout_ok && stderr_ok
}

async fn drain_reader(
    task: Option<tokio::task::JoinHandle<()>>,
    buffer: &SharedBuffer,
    stream: &str,
    deadline: tokio::time::Instant,
) -> bool {
    let Some(mut task) = task else {
        return true;
    };
    match tokio::time::timeout_at(deadline, &mut task).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            buffer.record_read_error(format!("{stream} output reader task failed: {error}"));
            false
        }
        Err(_) => {
            // Stop only the reader whose inherited pipe stayed open. A later
            // foreground step still writes into this run-owned buffer.
            task.abort();
            buffer.record_read_error("output drain deadline reached before EOF".to_string());
            false
        }
    }
}

/// Give the run's store record a terminal status on a path that returns before
/// the step loop's own bookkeeping runs.
///
/// `ShellTool::run` registers the record as `Running` before the first spawn so
/// a `job action=status/tail` can reach the run, and assigns the real status
/// only after the loop. The two `return Err(..)` paths in between therefore
/// left it `Running` forever — and `evict_finished_jobs` never evicts a
/// `Running` entry, by design, because a running background job owns the handle
/// `JobStore::shutdown` needs.
///
/// The leak is the smaller half. Eviction sizes its work as
/// `len - MAX_RETAINED_JOBS` and then takes that many from the *finished* set,
/// so every pinned record makes it discard one more genuinely finished job:
/// measured at 40 stuck entries against a cap of 32, one of forty real records
/// survived. The visible symptom is a `job action=tail` on a recently completed
/// command answering `unknown job_id`, which is why this is a correctness fix
/// and not tidying.
///
/// Reachable wherever a spawn can fail, which under `RunAuthority::Parse` (the
/// executor runs the parsed argv with no shell in between) is any program word
/// that is not on `PATH` — a model inventing a command name is enough. The
/// background `job action=start` path never had this: it spawns *before* it
/// inserts.
fn abandon_job(jobs: &JobStore, job_id: &str) {
    let Ok(job) = jobs.get(job_id, ShellTool::NAME) else {
        return;
    };
    let Ok(mut job) = job.lock() else {
        return;
    };
    job.status = JobStatus::Failed;
    job.finished_at = Some(Instant::now());
    job.exit_code = None;
}

/// Foreground `shell` deadline, in seconds.
///
/// Raised from 30 because the old default sat below the floor of the work the
/// tool exists for: a cold `cargo build`, an `npm install`, and any real e2e
/// suite all exceed it, and a deadline kill reaches the model as a failure of
/// the command rather than as "ask for more time" — so it retried, or reached
/// for the write/network note, neither of which was the problem. Long-running
/// *processes* still belong in `job` (which has no deadline and survives the
/// turn); this bounds one foreground call, not the work.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Ceiling a caller may ask for.
///
/// 1800s is the honest upper bound for the "run the suite" class of foreground
/// command. Anything longer than that should be `job start`, which has no
/// deadline at all — so the ceiling is not the tool's limit, it is the point
/// past which sitting in the foreground stops being the right shape.
const MAX_TIMEOUT_SECS: u64 = 1800;
const MAX_OUTPUT_CHARS: usize = jobs::INLINE_STREAM_CHARS;
const DEFAULT_TAIL_CHARS: u64 = 4_000;
/// The most a `job tail` may ask for — the same window the foreground result
/// body gets, derived rather than re-spelled: the tail is the escape hatch for
/// what that window cut from the same ring, not a wider view of it.
const MAX_TAIL_CHARS: u64 = MAX_OUTPUT_CHARS as u64;
/// Cap on bytes streamed live through `cx.update` per shell call. Derived from
/// the ring capacity so the two cannot drift — the final output still carries
/// the tail beyond this.
const MAX_STREAMED_BYTES: usize = jobs::JOB_BUFFER_BYTES;
const MAX_STDIN_BYTES: usize = 64 * 1024;

fn validate_stdin(input: Option<&str>, tool_name: &str) -> Result<(), ToolError> {
    if input.is_some_and(|input| input.len() > MAX_STDIN_BYTES) {
        return Err(invalid(
            tool_name,
            format!("stdin exceeds the {MAX_STDIN_BYTES}-byte input limit"),
        ));
    }
    Ok(())
}

fn write_initial_input(
    pipe: ChildStdin,
    input: String,
    cx: &ToolCx,
) -> tokio::task::JoinHandle<Result<(), String>> {
    let cancel = cx.cancel_token().clone();
    tokio::spawn(async move {
        JobInput::new(pipe)
            .send(input.as_bytes(), true, &cancel)
            .await
    })
}

#[derive(Debug, Clone)]
pub struct ShellTools {
    root: WorkspacePolicy,
    jobs: JobStore,
    sandbox: SandboxManager,
    spill_dir: PathBuf,
}

/// The workspace's spill home: `<primary>/.deep-code/spill`.
fn spill_home(primary_root: &Path) -> PathBuf {
    primary_root.join(".deep-code").join("spill")
}

/// Per-instance spill directory under the primary root's `.deep-code`.
///
/// Inside the workspace on purpose: that keeps every read path open with zero
/// policy changes — `read_file`/`grep_files` resolve it as granted, sandboxed
/// shell commands can read it on all three platforms (the Seatbelt read-deny
/// covers only the HOME `~/.deep-code` secret store), checkpoints and the
/// default grep walk already skip `.deep-code`. The launch component makes
/// names collision-free across processes AND across the per-subagent tool
/// registries within one process (each builds its own `ShellTools`, so job
/// ids alone would collide). Created lazily by the first spill — a session
/// that never overflows leaves no directory behind.
fn new_spill_dir(primary_root: &Path) -> PathBuf {
    static LAUNCH_SEQ: AtomicUsize = AtomicUsize::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    spill_home(primary_root).join(format!(
        "run-{millis}-{}-{}",
        std::process::id(),
        LAUNCH_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Clean up inactive shell runs in workspaces with no saved conversations.
/// A saved transcript or archive may reference a run regardless of its age.
const SPILL_RETENTION: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Gate so retention runs once per process. Every interactive mode (tui, `-p`,
/// serve) has one primary root and every sub-agent shares it, so the first
/// shell registry built names the spill home to sweep. The one caller that
/// launches repeatedly in a single process — the eval runner, a fresh
/// `tempdir` per instance — loses nothing: nothing in a directory created
/// seconds ago can outlive a week-old cutoff.
static SPILL_PRUNE: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Best-effort removal of spill runs whose directory mtime — and every file
/// inside — predates `cutoff`. Two clocks on purpose: a NEW spill file moves
/// the directory mtime, but APPENDS to an existing file move only that
/// file's own, so a week-old run whose job is still streaming survives via
/// the newest-file check. Only `run-*` directories are touched (symlinked
/// entries are skipped — their file type reads as symlink, not dir), the
/// spill home itself is never created here, and every failure is ignored:
/// retention is disk hygiene, not correctness.
fn prune_stale_spill_runs(spill_home: &Path, cutoff: std::time::SystemTime) {
    // Refuse to enumerate or delete through a symlinked `.deep-code` or `spill`.
    // A repository can ship either as a link (an ordinary permitted write inside
    // a granted root, refused by no sandbox), and `read_dir` follows the final
    // component while `remove_dir_all` resolves the prefix — so a link here would
    // have this unsandboxed launch delete `run-*` dirs OUTSIDE the workspace. The
    // write side (`create_spill_file` → `ensure_owned_dirs`) already guards this;
    // this is its missing sibling on the prune side. `symlink_metadata` (not
    // `metadata`) so the check does not itself follow the link.
    let real_dir = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let Some(state_dir) = spill_home.parent() else {
        return;
    };
    if !real_dir(spill_home) || !real_dir(state_dir) {
        return;
    }
    // Session and archive entries can point at any older run. Preserve the
    // logs while the workspace has saved sessions, including when storage
    // cannot be inspected to confirm that it is empty.
    let has_sessions = match std::fs::read_dir(state_dir.join("sessions")) {
        Ok(mut entries) => entries.any(|entry| {
            entry.map_or(true, |entry| {
                entry.path().extension().is_some_and(|ext| ext == "json")
            })
        }),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    };
    if has_sessions {
        return;
    }
    let Ok(entries) = std::fs::read_dir(spill_home) else {
        return;
    };
    for entry in entries.flatten() {
        let is_run = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("run-"));
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_run || !is_dir {
            continue;
        }
        let dir_stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|mtime| mtime < cutoff);
        let files_stale = || newest_file_mtime(&entry.path()).is_none_or(|newest| newest < cutoff);
        if dir_stale && files_stale() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Newest modification time among a run's files; `None` for an unreadable or
/// empty run (the directory's own mtime already voted stale by then).
fn newest_file_mtime(run: &Path) -> Option<std::time::SystemTime> {
    std::fs::read_dir(run)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max()
}

impl ShellTools {
    /// Test convenience: own-policy construction. Production launches build
    /// ONE shared policy and use [`Self::with_policy`].
    #[cfg(test)]
    pub fn new(roots: impl Into<WorkspaceRoots>) -> Result<Self, ToolError> {
        Ok(Self::with_policy(WorkspacePolicy::new(roots)?, false))
    }

    /// Build on an existing (shared) boundary policy instead of constructing
    /// one. This is how a launch threads ONE policy through every tool group,
    /// so a mid-session `request_write_root` grant reaches shell commands and
    /// file tools alike without rebuilding any registry.
    pub(crate) fn with_policy(root: WorkspacePolicy, unconfined: bool) -> Self {
        // Construction is the retention hook, detached: removing a stale spill
        // tree can be hundreds of MB of I/O, which must not stall the launch.
        // Racing this instance's own run dir is harmless — a freshly created
        // dir can never test stale against a week-old cutoff.
        //
        // Once per process, not once per construction: every sub-agent spawn
        // builds a shell registry too, and each would otherwise re-walk the
        // same spill home to reach the same verdict, one more thread each.
        SPILL_PRUNE.get_or_init(|| {
            if let Some(cutoff) = std::time::SystemTime::now().checked_sub(SPILL_RETENTION) {
                let home = spill_home(root.root());
                std::thread::spawn(move || prune_stale_spill_runs(&home, cutoff));
            }
        });
        let spill_dir = new_spill_dir(root.root());
        Self {
            root,
            jobs: JobStore::default(),
            sandbox: sandbox_manager(unconfined),
            spill_dir,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: SandboxManager) -> Self {
        self.sandbox = sandbox;
        self
    }

    #[must_use]
    pub fn job_store(&self) -> JobStore {
        self.jobs.clone()
    }

    pub fn into_registry(self) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry
            .register(ShellTool::new(
                self.root.clone(),
                self.jobs.clone(),
                self.sandbox.clone(),
                self.spill_dir.clone(),
            ))
            .expect("built-in shell tool names must be unique");
        registry
            .register(JobTool::new(
                self.root,
                self.jobs,
                self.sandbox,
                self.spill_dir,
            ))
            .expect("built-in shell tool names must be unique");
        registry
    }
}

/// Test convenience wrapper over [`shell_tool_registry_from`].
#[cfg(test)]
pub fn shell_tool_registry(
    roots: impl Into<WorkspaceRoots>,
) -> Result<(ToolRegistry, JobStore), ToolError> {
    Ok(shell_tool_registry_from(
        WorkspacePolicy::new(roots)?,
        false,
    ))
}

/// Registry from a shared boundary policy (see [`ShellTools::with_policy`]).
pub(crate) fn shell_tool_registry_from(
    policy: WorkspacePolicy,
    unconfined: bool,
) -> (ToolRegistry, JobStore) {
    let shell = ShellTools::with_policy(policy, unconfined);
    let jobs = shell.job_store();
    (shell.into_registry(), jobs)
}

/// Foreground shell: streams output live via `cx.update`, kills the child at
/// the deadline, and records the run in the job store so `GET /jobs` and
/// `job action=tail` can see it afterwards.
#[derive(Debug, Clone)]
struct ShellTool {
    root: WorkspacePolicy,
    jobs: JobStore,
    sandbox: SandboxManager,
    spill_dir: PathBuf,
}

impl ShellTool {
    const NAME: &'static str = "shell";

    fn new(
        root: WorkspacePolicy,
        jobs: JobStore,
        sandbox: SandboxManager,
        spill_dir: PathBuf,
    ) -> Self {
        Self {
            root,
            jobs,
            sandbox,
            spill_dir,
        }
    }
}

/// One spill-backed buffer pair for a reserved job id.
async fn check_tree(root: &WorkspacePolicy, cwd: &Path, check: bool) -> Option<String> {
    if check && cwd.starts_with(root.root()) {
        return crate::WorkspaceBaseline::tree(root.root()).await;
    }
    None
}

fn spill_buffers(spill_dir: &Path, job_id: &str) -> (SharedBuffer, SharedBuffer) {
    (
        SharedBuffer::with_spill(spill_dir.join(format!("{job_id}.stdout.log"))),
        SharedBuffer::with_spill(spill_dir.join(format!("{job_id}.stderr.log"))),
    )
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShellParams {
    /// Mark a standalone custom test or validation command for the handoff.
    #[serde(default)]
    verification: bool,
    /// Shell command to execute
    command: String,
    /// Optional workspace-relative working directory (absolute allowed only inside a granted root)
    cwd: Option<String>,
    /// Timeout in seconds, default 120, max 1800; the command is killed at the deadline. For long runs (test suites, installs, dev servers) prefer the job tool, which has no deadline
    timeout_secs: Option<u64>,
    /// Optional UTF-8 input, sent once followed by EOF. At most 64 KiB; requires a single command.
    stdin: Option<String>,
    /// Set true when the command needs network access (downloads/installs, git push/pull/fetch/clone, curl). The sandbox blocks all network by default; a declaration routes through user approval.
    #[allow(dead_code)] // consumed by the execution policy from the raw arguments
    network: Option<bool>,
    /// One short sentence for the human at the approval prompt: why this command needs what it asks for (most useful with network=true). Shown as your claim, verbatim.
    #[allow(dead_code)] // surfaced to the approval prompt from the raw arguments
    justification: Option<String>,
}

/// Live-stream one output chunk as a ToolUpdate, bounded by a shared budget.
fn stream_chunk_fn(cx: &ToolCx, stream: &'static str, budget: Arc<AtomicUsize>) -> ChunkFn {
    let cx = cx.clone();
    Arc::new(move |bytes: &[u8]| {
        let used = budget.fetch_add(bytes.len(), Ordering::Relaxed);
        if used >= MAX_STREAMED_BYTES {
            return;
        }
        cx.update(ToolUpdate {
            text: String::from_utf8_lossy(bytes).to_string(),
            details: Some(json!({ "stream": stream })),
        });
    })
}

#[async_trait]
impl Tool for ShellTool {
    type Params = ShellParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        // The confinement sentence must match reality. Telling the model
        // "sandboxed without network" where nothing enforces it (the Windows Job
        // Object confines neither writes nor egress) teaches it a false model of
        // its own environment: it would skip declaring network it silently
        // already has, and assume out-of-workspace writes get refused for it.
        //
        // Keyed on `sandbox_enforcement` — the weaker of both dimensions — plus
        // this registry's own manager, which answers the same question for the
        // `mode = "off"` case the host probe cannot see. A description that
        // promises write confinement must be chosen by what confines writes, and
        // the model is the thing that actually issues the write, so this is the
        // last surface that may round a gap away.
        shell_description(self.sandbox.confinement_disabled())
    }

    async fn run(&self, params: ShellParams, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let command = params.command.trim().to_string();
        if command.is_empty() {
            return Err(invalid(Self::NAME, "command must not be empty"));
        }
        validate_stdin(params.stdin.as_deref(), Self::NAME)?;
        let cwd = self.root.resolve_cwd(params.cwd.as_deref(), Self::NAME)?;
        let timeout = Duration::from_secs(
            params
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS),
        );
        let policy = cx.sandbox_policy();
        let steps = steps_for(&command, cx.authority(), Self::NAME)?;
        if params.stdin.is_some() && steps.len() != 1 {
            return Err(invalid(Self::NAME, "stdin requires one foreground command"));
        }
        let granted_roots = sandbox_roots(&self.root, cx);

        let started = Instant::now();
        let deadline = started + timeout;
        let verification = crate::task_evidence::is_check(&command, params.verification);
        let tree_before = check_tree(&self.root, &cwd, verification).await;
        if cx.cancel_token().is_cancelled() {
            return Err(invalid(Self::NAME, "cancelled before process launch"));
        }
        let spawn_guard = self.jobs.begin_spawn().await?;
        let job_id = self.jobs.reserve_id();
        let (stdout, stderr) = spill_buffers(&self.spill_dir, &job_id);
        let stream_budget = Arc::new(AtomicUsize::new(0));

        // The tool future owns the children; the store entry exposes the run
        // to post-hoc `job action=status/tail`. Each step's sandbox guard
        // (Windows Job Object) lives in the loop below for exactly that
        // step's lifetime.
        self.jobs.insert_with_id(
            &job_id,
            JobState {
                verification,
                tree_before,
                kind: JobKind::Foreground,
                command: command.clone(),
                cwd: self.root.relative_display(&cwd),
                started_at: started,
                finished_at: None,
                status: JobStatus::Running,
                exit_code: None,
                sandboxed: self.sandbox.should_sandbox(&policy),
                network: policy.has_network_access(),
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                child: None,
                input: None,
                input_error: None,
                job_guard: None,
            },
        );

        drop(spawn_guard);

        // Sequencing with the shell's own rules for `&&` and `;`: a gated
        // step is skipped while the previous status stands, and the run's
        // status is that of the last step that executed. One timeout covers
        // the whole sequence.
        //
        // The sequence is one expression with ONE exit, rather than a loop
        // that returns from the middle of the function, because the spill
        // release below must happen on every way out of it — including the two
        // spawn/wait failures. Written as three `finish_spill` calls instead,
        // the ordinary path and the failure paths become separate spellings of
        // one rule, which is exactly how the release came to be conditional in
        // the first place.
        let mut input_error = None;
        let sequence: Result<(JobStatus, Option<i32>), ToolError> = async {
            let mut outcome = (JobStatus::Completed, Some(0));
            let mut previous_succeeded = true;
            for step in &steps {
                if step.run_if == RunIf::PreviousSucceeded && !previous_succeeded {
                    continue;
                }
                let (mut child, _guard) = match spawn_confined(
                    &self.sandbox,
                    &granted_roots,
                    step.form.as_command_form(),
                    SpawnOptions {
                        cwd: &cwd,
                        policy: &policy,
                        stdin_piped: params.stdin.is_some(),
                    },
                    Self::NAME,
                    "failed to start command",
                ) {
                    Ok(spawned) => spawned,
                    // A lone command that cannot start is the caller's error, as
                    // before. Inside a sequence the shell would report it and
                    // carry on by the chain rules with status 127; so does this.
                    Err(error) if steps.len() == 1 => return Err(error),
                    Err(error) => {
                        stderr.push(format!("{error}\n").as_bytes());
                        outcome = (JobStatus::Failed, Some(127));
                        previous_succeeded = false;
                        continue;
                    }
                };
                // `SpillOwner::Caller`: these buffers are the run's, shared by
                // every step, so no step's end-of-stream may finish them.
                let stdout_task = child.stdout.take().map(|pipe| {
                    spawn_buffer_reader(
                        pipe,
                        stdout.clone(),
                        Some(stream_chunk_fn(cx, "stdout", Arc::clone(&stream_budget))),
                        SpillOwner::Caller,
                    )
                });
                let stderr_task = child.stderr.take().map(|pipe| {
                    spawn_buffer_reader(
                        pipe,
                        stderr.clone(),
                        Some(stream_chunk_fn(cx, "stderr", Arc::clone(&stream_budget))),
                        SpillOwner::Caller,
                    )
                });
                let input_task = child.stdin.take().map(|pipe| {
                    write_initial_input(pipe, params.stdin.clone().unwrap_or_default(), cx)
                });

                let remaining = deadline.saturating_duration_since(Instant::now());
                let child_pid = child.id();
                let (status, exit_code) = tokio::select! {
                    result = child.wait() => match result {
                        Ok(exit) => (
                            if exit.success() { JobStatus::Completed } else { JobStatus::Failed },
                            exit.code(),
                        ),
                        Err(error) => {
                            kill_process_tree(&mut child);
                            #[cfg(windows)]
                            drop(_guard);
                            let _ = child.wait().await;
                            return Err(ToolError::exec_failed(
                                Self::NAME,
                                format!("failed to wait for command: {error}"),
                            ));
                        }
                    },
                    () = cx.cancel_token().cancelled() => {
                        kill_process_tree(&mut child);
                        let _ = child.wait().await;
                        (JobStatus::Cancelled, None)
                    }
                    () = tokio::time::sleep(remaining) => {
                        kill_process_tree(&mut child);
                        let _ = child.wait().await;
                        (JobStatus::TimedOut, None)
                    }
                };
                // The command's natural exit ends its helpers' lifetime too.
                // Clear them before publishing completion or reopening restore.
                kill_process_group(child_pid);
                #[cfg(windows)]
                drop(_guard);
                drain_readers(stdout_task, stderr_task, &stdout, &stderr).await;
                if let Some(mut task) = input_task {
                    match tokio::time::timeout(Duration::from_millis(500), &mut task).await {
                        Ok(Ok(Ok(()))) => {}
                        Ok(Ok(Err(error))) => input_error = Some(error),
                        Ok(Err(error)) => input_error = Some(format!("stdin task failed: {error}")),
                        Err(_) => {
                            task.abort();
                            let _ = task.await;
                            input_error = Some("stdin delivery did not settle; input may have been partially delivered".to_string());
                        }
                    }
                }
                outcome = (status, exit_code);
                previous_succeeded = status == JobStatus::Completed;
                if matches!(status, JobStatus::Cancelled | JobStatus::TimedOut) {
                    break;
                }
            }
            Ok(outcome)
        }
        .await;

        // The run is over, so the run releases the spill handles it owns — see
        // [`SpillOwner`] for why no reader may. Unconditional, and BEFORE the
        // result is rendered: `job_output` calls
        // `discard_unreported_spill`, which removes redundant files; removing a
        // file with an open handle fails on Windows.
        stdout.finish_spill();
        stderr.finish_spill();

        let (status, exit_code) = match sequence {
            Ok(outcome) => outcome,
            Err(error) => {
                abandon_job(&self.jobs, &job_id);
                return Err(error);
            }
        };

        let job = self.jobs.get(&job_id, Self::NAME)?;
        let mut job = job.lock().expect("job lock poisoned");
        job.status = status;
        job.finished_at = Some(Instant::now());
        job.exit_code = exit_code;
        job.input_error = input_error;
        stdout.finish_stream(None);
        stderr.finish_stream(None);
        Ok(job_output(&job_id, &job, MAX_OUTPUT_CHARS))
    }
}

/// Background job management: `action=start` launches, `status`/`tail`
/// inspect, `cancel` kills, and explicitly interactive jobs accept bounded input.
#[derive(Debug, Clone)]
struct JobTool {
    root: WorkspacePolicy,
    jobs: JobStore,
    sandbox: SandboxManager,
    spill_dir: PathBuf,
}

impl JobTool {
    const NAME: &'static str = "job";

    fn new(
        root: WorkspacePolicy,
        jobs: JobStore,
        sandbox: SandboxManager,
        spill_dir: PathBuf,
    ) -> Self {
        Self {
            root,
            jobs,
            sandbox,
            spill_dir,
        }
    }

    async fn start(&self, params: &JobParams, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let command = params
            .command
            .as_deref()
            .ok_or_else(|| invalid(Self::NAME, "action=start requires 'command'"))?
            .trim()
            .to_string();
        if command.is_empty() {
            return Err(invalid(Self::NAME, "command must not be empty"));
        }
        validate_stdin(params.stdin.as_deref(), Self::NAME)?;
        let cwd = self.root.resolve_cwd(params.cwd.as_deref(), Self::NAME)?;
        let policy = cx.sandbox_policy();
        // A background job is one process the store can own and kill. An
        // approved text is always one step; an unattended chain would need the
        // sequencing the foreground tool does, so it is refused here rather
        // than handed to a shell.
        let steps = steps_for(&command, cx.authority(), Self::NAME)?;
        let [step] = steps.as_slice() else {
            return Err(ToolError::exec_failed(
                Self::NAME,
                "an unattended background job runs exactly one command, and this line chains \
                 several; start them as separate jobs, or run the chain in the foreground \
                 shell tool",
            ));
        };

        let verification = crate::task_evidence::is_check(&command, params.verification);
        let tree_before = check_tree(&self.root, &cwd, verification).await;
        if cx.cancel_token().is_cancelled() {
            return Err(invalid(Self::NAME, "cancelled before process launch"));
        }
        let spawn_guard = self.jobs.begin_spawn().await?;
        // Tie the process lifetime to its stored `Child`: if the JobStore is
        // dropped (app exit) the OS process is killed rather than orphaned.
        // `JobStore::shutdown` makes this deterministic on cancel/quit.
        let (mut child, job_guard) = spawn_confined(
            &self.sandbox,
            &sandbox_roots(&self.root, cx),
            step.form.as_command_form(),
            SpawnOptions {
                cwd: &cwd,
                policy: &policy,
                stdin_piped: params.interactive || params.stdin.is_some(),
            },
            Self::NAME,
            "failed to start background command",
        )?;
        let job_id = self.jobs.reserve_id();
        let (stdout, stderr) = spill_buffers(&self.spill_dir, &job_id);
        let input = child.stdin.take().map(JobInput::new);
        // One process, one reader per stream, and nothing comes back to these
        // buffers afterwards — the reader is the last writer, so it owns the
        // spill handle (`SpillOwner::Reader`). A background job has no step
        // loop to release it from, which is why the two callers differ.
        if let Some(pipe) = child.stdout.take() {
            drop(spawn_buffer_reader(
                pipe,
                stdout.clone(),
                None,
                SpillOwner::Reader,
            ));
        }
        if let Some(pipe) = child.stderr.take() {
            drop(spawn_buffer_reader(
                pipe,
                stderr.clone(),
                None,
                SpillOwner::Reader,
            ));
        }

        self.jobs.insert_with_id(
            &job_id,
            JobState {
                verification,
                tree_before,
                kind: JobKind::Background,
                command: command.clone(),
                cwd: self.root.relative_display(&cwd),
                started_at: Instant::now(),
                finished_at: None,
                status: JobStatus::Running,
                exit_code: None,
                sandboxed: self.sandbox.should_sandbox(&policy),
                network: policy.has_network_access(),
                stdout,
                stderr,
                child: Some(child),
                input: input.clone(),
                input_error: None,
                job_guard,
            },
        );

        drop(spawn_guard);
        let job = self.jobs.get(&job_id, Self::NAME)?;
        if let Some(input) = input
            && (params.stdin.is_some() || !params.interactive)
            && let Err(error) = input
                .send(
                    params.stdin.as_deref().unwrap_or_default().as_bytes(),
                    !params.interactive,
                    cx.cancel_token(),
                )
                .await
        {
            job.lock().expect("job lock poisoned").input_error = Some(error);
        }
        let mut job = job.lock().expect("job lock poisoned");
        refresh_job(&mut job);
        Ok(job_output(&job_id, &job, DEFAULT_TAIL_CHARS as usize))
    }

    fn snapshot(&self, params: &JobParams, max_chars: usize) -> Result<ToolOutput, ToolError> {
        let job_id = require_job_id(params)?;
        let job = self.jobs.get(job_id, Self::NAME)?;
        let mut job = job.lock().expect("job lock poisoned");
        refresh_job(&mut job);
        if let Some(stream) = params.stream {
            return job_page_output(job_id, &job, stream, params.start_byte, max_chars);
        }
        Ok(job_output(job_id, &job, max_chars))
    }

    async fn cancel(&self, params: &JobParams) -> Result<ToolOutput, ToolError> {
        let job_id = require_job_id(params)?;
        let job = self.jobs.get(job_id, Self::NAME)?;
        {
            let mut guard = job.lock().expect("job lock poisoned");
            refresh_job(&mut guard);
        }
        cancel_job(&job, Self::NAME).await?;
        let job = job.lock().expect("job lock poisoned");
        Ok(job_output(job_id, &job, DEFAULT_TAIL_CHARS as usize))
    }

    async fn input(
        &self,
        params: &JobParams,
        cx: &ToolCx,
        eof: bool,
    ) -> Result<ToolOutput, ToolError> {
        let bytes = if eof {
            if params.stdin.is_some() {
                return Err(invalid(
                    Self::NAME,
                    "close_stdin does not accept stdin; send input first",
                ));
            }
            ""
        } else {
            params
                .stdin
                .as_deref()
                .ok_or_else(|| invalid(Self::NAME, "action=input requires stdin"))?
        };
        validate_stdin(Some(bytes), Self::NAME)?;
        let job_id = require_job_id(params)?;
        let state = self.jobs.get(job_id, Self::NAME)?;
        let input = {
            let mut job = state.lock().expect("job lock poisoned");
            refresh_job(&mut job);
            if job.status != JobStatus::Running {
                return Err(invalid(
                    Self::NAME,
                    "cannot write stdin after the process has ended",
                ));
            }
            job.input.clone().ok_or_else(|| {
                invalid(
                    Self::NAME,
                    "stdin is closed; start the job with interactive=true to keep a pipe open",
                )
            })?
        };
        if let Err(error) = input.send(bytes.as_bytes(), eof, cx.cancel_token()).await {
            state.lock().expect("job lock poisoned").input_error = Some(error.clone());
            return Err(ToolError::exec_failed(Self::NAME, error));
        }
        let mut job = state.lock().expect("job lock poisoned");
        refresh_job(&mut job);
        let mut result = job_output(job_id, &job, DEFAULT_TAIL_CHARS as usize);
        result.content.push_text(if eof {
            "\n[stdin EOF sent; process completion must be checked separately]".to_string()
        } else {
            format!(
                "\n[{} stdin bytes dispatched; this does not prove the program processed them]",
                bytes.len()
            )
        });
        Ok(result)
    }
}

fn require_job_id(params: &JobParams) -> Result<&str, ToolError> {
    params
        .job_id
        .as_deref()
        .ok_or_else(|| invalid(JobTool::NAME, "this action requires 'job_id'"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum JobAction {
    Start,
    Status,
    Tail,
    Cancel,
    Input,
    CloseStdin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum JobStream {
    Stdout,
    Stderr,
}

impl JobStream {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JobParams {
    /// On start, mark a standalone custom check for the handoff.
    #[serde(default)]
    verification: bool,
    /// start launches; status/tail inspect; cancel kills; input writes bytes; close_stdin sends EOF
    action: JobAction,
    /// Shell command to launch (required for action=start)
    command: Option<String>,
    /// Initial UTF-8 input on start, or the exact bytes sent by action=input. At most 64 KiB.
    stdin: Option<String>,
    /// Start only: retain a stdin pipe for subsequent input and close_stdin actions. No PTY.
    #[serde(default)]
    interactive: bool,
    /// Optional workspace-relative working directory, start only (absolute allowed only inside a granted root)
    cwd: Option<String>,
    /// Runtime-owned job id from a previous start, required for every action except start
    job_id: Option<String>,
    /// Tail size per stream for action=tail, default 4000, max 4976
    max_chars: Option<u64>,
    /// Tail only: select a single stream for bounded retained-output paging.
    stream: Option<JobStream>,
    /// Tail only, requires stream: absolute byte cursor from output_page.next_start_byte.
    /// Omit to begin at the earliest retained text. Evicted bytes are reported explicitly.
    start_byte: Option<u64>,
    /// start only: set true when the job needs network access — including binding/listening on a port (dev servers). The sandbox blocks all network by default; a declaration routes through user approval.
    #[allow(dead_code)] // consumed by the execution policy from the raw arguments
    network: Option<bool>,
    /// One short sentence for the human at the approval prompt: why this job needs what it asks for (most useful with network=true). Shown as your claim, verbatim.
    #[allow(dead_code)] // surfaced to the approval prompt from the raw arguments
    justification: Option<String>,
}

#[async_trait]
impl Tool for JobTool {
    type Params = JobParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        job_description(self.sandbox.confinement_disabled())
    }

    async fn run(&self, params: JobParams, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        if params.action == JobAction::Start && params.job_id.is_some() {
            return Err(invalid(Self::NAME, "job_id is not accepted by start"));
        }
        if params.action != JobAction::Start
            && (params.command.is_some()
                || params.cwd.is_some()
                || params.network.is_some()
                || params.interactive)
        {
            return Err(invalid(
                Self::NAME,
                "command, cwd, network and interactive are start-only fields",
            ));
        }
        if !matches!(params.action, JobAction::Start | JobAction::Input) && params.stdin.is_some() {
            return Err(invalid(
                Self::NAME,
                "stdin is only accepted by start and input",
            ));
        }
        if params.action != JobAction::Tail && params.max_chars.is_some() {
            return Err(invalid(Self::NAME, "max_chars is only accepted by tail"));
        }
        if params.action != JobAction::Tail
            && (params.stream.is_some() || params.start_byte.is_some())
        {
            return Err(invalid(
                Self::NAME,
                "stream and start_byte are only accepted by tail",
            ));
        }
        if params.start_byte.is_some() && params.stream.is_none() {
            return Err(invalid(Self::NAME, "start_byte requires a stream selector"));
        }
        match params.action {
            JobAction::Start => self.start(&params, cx).await,
            JobAction::Status => self.snapshot(&params, DEFAULT_TAIL_CHARS as usize),
            JobAction::Tail => {
                let max_chars = params
                    .max_chars
                    .unwrap_or(DEFAULT_TAIL_CHARS)
                    .clamp(1, MAX_TAIL_CHARS) as usize;
                self.snapshot(&params, max_chars)
            }
            JobAction::Cancel => self.cancel(&params).await,
            JobAction::Input => self.input(&params, cx, false).await,
            JobAction::CloseStdin => self.input(&params, cx, true).await,
        }
    }
}

#[cfg(test)]
#[path = "shell_tools/tests.rs"]
mod tests;
