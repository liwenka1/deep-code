//! CLI argument parsing for the `deep-code` binary.

use std::env;
use std::path::{Path, PathBuf};

use deep_code_agent::{Lang, PermissionMode, format_sessions_storage_note};

use crate::headless::{
    EXIT_FAILURE, EXIT_INTERRUPT, EXIT_OK, EXIT_TIMEOUT, EXIT_USAGE, OutputFormat,
};

/// What the interactive TUI should open with. A bare `deep-code` starts
/// fresh; resuming is opt-in, so stale context never leaks in by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupIntent {
    /// Start a new session (default, and `--new`).
    New,
    /// Resume the most recent non-empty session (`-c` / `--continue`).
    ContinueLatest,
    /// Show the session picker (`-r` / `--resume` with no id).
    ResumePicker,
    /// Resume a specific session id (`--resume <id>`, `session resume <id>`).
    ResumeId(String),
}

/// Headless one-shot mode (`-p`): run one prompt to completion without a
/// terminal UI. Parsed here; executed by `crate::headless::run_print`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintArgs {
    /// Positional prompt; `None` falls back to piped stdin (both may combine,
    /// see `headless::input`).
    pub prompt: Option<String>,
    /// Which session to run in: `--new` (default), `-c`, or `--resume <id>`.
    /// The interactive picker is rejected at parse time.
    pub intent: StartupIntent,
    pub output: OutputFormat,
    /// Session permission mode override for this run.
    pub permission_mode: Option<PermissionMode>,
    /// Wall-clock budget; on expiry the turn is cancelled and the exit code
    /// is 124.
    pub timeout_secs: Option<u64>,
    /// Mirror tool activity to stderr.
    pub verbose: bool,
    /// Extra writable roots (`--add-dir`, repeatable), canonical.
    pub add_dirs: Vec<PathBuf>,
}

/// `deepcode github install` — write the CI caller workflow and push the
/// secrets it needs, using the user's own `gh` credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallArgs {
    /// Wire up the optional GitHub App identity (prompts unless the two
    /// `--app-*` flags are given).
    pub with_app: bool,
    pub app_id: Option<String>,
    pub app_key_file: Option<PathBuf>,
    /// Ref of the reusable pipeline. Defaults to `main`; pass a tag to pin.
    pub workflow_ref: Option<String>,
    /// Bot language. Typed, not a raw string: the value is interpolated
    /// verbatim into the generated YAML, and only a parsed enum can promise
    /// what lands there is one of the tokens the pipeline reads. See
    /// [`parse_github_command`].
    pub lang: Option<Lang>,
    /// Permission tier the bot runs under. Typed for the same reason as
    /// [`Self::lang`].
    pub permission_mode: Option<PermissionMode>,
    /// Where to write, relative to the repository root.
    pub path: Option<PathBuf>,
    /// Replace an existing file whose contents differ.
    pub force: bool,
    /// Print the workflow instead of writing anything.
    pub print_only: bool,
    /// Write the workflow but touch no repository secrets.
    pub skip_secrets: bool,
    /// Key to store; defaults to the environment or the local config.
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubCommand {
    Install(InstallArgs),
    Status,
}

/// Arguments owned by the benchmark rollout command. Its `--resume` is a
/// boolean checkpoint switch, independent of interactive session ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalArgs {
    pub subset: String,
    pub split: String,
    pub sample: Option<usize>,
    pub parallel: usize,
    pub json: bool,
    pub markdown: bool,
    pub timeout_secs: u64,
    pub out_dir: PathBuf,
    pub resume: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMode {
    Tui {
        intent: StartupIntent,
        /// Extra writable roots (`--add-dir`, repeatable), canonical.
        add_dirs: Vec<PathBuf>,
    },
    Print(PrintArgs),
    Github(GithubCommand),
    Doctor {
        json: bool,
    },
    Serve {
        host: String,
        port: u16,
        auth_token: Option<String>,
        resume: Option<String>,
        /// Headless/unattended: deny (never park) any approval that slips past
        /// auto-allow, so a gated tool can't hang the turn waiting for a
        /// callback no one will send. `--approval-mode autonomous` or env.
        autonomous_approvals: bool,
        /// Extra writable roots (`--add-dir`, repeatable), canonical.
        add_dirs: Vec<PathBuf>,
    },
    SessionList,
    SessionHandoff {
        id: String,
    },
    SessionDelete {
        id: String,
    },
    SessionExport {
        id: String,
    },
    Eval(EvalArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub mode: RunMode,
}

/// Whether the argv asks for help, in any position.
///
/// Split out from [`parse_args`] only because that function exits the process,
/// which makes the behaviour untestable in-crate.
fn wants_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

/// Whether the argv asks for headless print mode, in any position — `-p` may
/// come before or after the prompt or the resume flags. Checked only after
/// the subcommand match, so `serve`/`eval`/… keep owning their own flags.
fn wants_print(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-p" || arg == "--print")
}

pub fn parse_args() -> CliArgs {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return CliArgs {
            mode: RunMode::Tui {
                intent: StartupIntent::New,
                add_dirs: Vec::new(),
            },
        };
    }

    // A help flag ANYWHERE means help. Recognizing it only as `argv[1]` meant
    // `doctor --help`, `serve --help`, `session --help` and `-c --help` each fell
    // into their own unknown-argument branch and exited 2 to stderr — the exact
    // defect that was fixed for the bare `--help`, just one level down. Safe as a
    // flat scan: no flag here accepts `--help`/`-h` as its value, and `-h` has no
    // other meaning in any subcommand.
    if wants_help(&args) {
        println!("{}", usage_text());
        std::process::exit(0);
    }

    match args[0].as_str() {
        "--version" | "-V" => {
            println!("{} {}", program_name(), env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        // Asked-for help goes to stdout and exits 0 — it is not an error. It
        // used to fall through to the unknown-argument branch below, so the
        // first thing a new user types printed "Unknown arguments: --help" to
        // stderr and exited 2.
        "--help" | "-h" | "help" => {
            println!("{}", usage_text());
            std::process::exit(0);
        }
        "session" => {
            args.remove(0);
            return parse_session_command(args);
        }
        "doctor" => {
            args.remove(0);
            return parse_doctor_command(args);
        }
        "serve" => {
            args.remove(0);
            return parse_serve_command(args);
        }
        "eval" => {
            args.remove(0);
            return parse_eval_command(args);
        }
        "github" => {
            args.remove(0);
            return parse_github_command(args);
        }
        _ => {}
    }

    if wants_print(&args) {
        return parse_print_args(args);
    }

    parse_tui_args(args)
}

/// Parse headless mode: `-p [PROMPT] [--output-format …] [--permission-mode …]
/// [--timeout SECS] [--verbose] [--new | -c | --resume <id>]`.
///
/// The prompt is positional (before or after the flags); with none, stdin is
/// the prompt. `-r`/`--resume` without an id is rejected here: the picker is
/// interactive and headless must never block on a keyboard.
fn parse_print_args(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let usage = format!("Usage: {prog} -p {}", print_flag_groups());

    let mut prompt: Option<String> = None;
    let mut intent = StartupIntent::New;
    let mut output = OutputFormat::Text;
    let mut permission_mode = None;
    let mut timeout_secs = None;
    let mut verbose = false;
    let mut add_dirs: Vec<PathBuf> = Vec::new();

    while let Some(arg) = args.first().cloned() {
        args.remove(0);
        match arg.as_str() {
            "-p" | "--print" => {}
            "--new" => intent = StartupIntent::New,
            "--continue" | "-c" => intent = StartupIntent::ContinueLatest,
            "--resume" | "-r" => {
                if let Some(id) = args.first().cloned()
                    && !id.starts_with('-')
                {
                    args.remove(0);
                    intent = StartupIntent::ResumeId(id);
                } else {
                    eprintln!(
                        "--resume needs an explicit session id in headless mode (the picker is interactive)"
                    );
                    std::process::exit(2);
                }
            }
            value if value.starts_with("--resume=") => {
                let id = value.trim_start_matches("--resume=");
                if id.is_empty() {
                    eprintln!(
                        "--resume needs an explicit session id in headless mode (the picker is interactive)"
                    );
                    std::process::exit(2);
                }
                intent = StartupIntent::ResumeId(id.to_string());
            }
            "--output-format" => {
                let value = require_value(&mut args, "--output-format");
                output = OutputFormat::parse(&value).unwrap_or_else(|| {
                    eprintln!(
                        "Invalid --output-format '{value}'. Use 'text', 'json', or 'stream-json'."
                    );
                    std::process::exit(2);
                });
            }
            "--permission-mode" => {
                let value = require_value(&mut args, "--permission-mode");
                permission_mode = Some(PermissionMode::parse(&value).unwrap_or_else(|| {
                    eprintln!(
                        "Invalid --permission-mode '{value}'. Use 'default', 'accept_edits', or 'yolo'."
                    );
                    std::process::exit(2);
                }));
            }
            "--timeout" => {
                let value = require_value(&mut args, "--timeout");
                timeout_secs = Some(
                    value
                        .parse::<u64>()
                        .ok()
                        .filter(|secs| *secs > 0)
                        .unwrap_or_else(|| {
                            eprintln!("Invalid --timeout value '{value}' (whole seconds > 0)");
                            std::process::exit(2);
                        }),
                );
            }
            "--verbose" => verbose = true,
            "--add-dir" => {
                let value = require_value(&mut args, "--add-dir");
                push_add_dir(&mut add_dirs, &value);
            }
            value if value.starts_with("--add-dir=") => {
                push_add_dir(&mut add_dirs, value.trim_start_matches("--add-dir="));
            }
            other if !other.starts_with('-') => {
                if prompt.is_some() {
                    eprintln!("More than one prompt argument. Quote the prompt: -p \"…\"");
                    eprintln!("{usage}");
                    std::process::exit(2);
                }
                prompt = Some(other.to_string());
            }
            other => {
                eprintln!("Unknown print argument '{other}'.");
                eprintln!("{usage}");
                std::process::exit(2);
            }
        }
    }

    CliArgs {
        mode: RunMode::Print(PrintArgs {
            prompt,
            intent,
            output,
            permission_mode,
            timeout_secs,
            verbose,
            add_dirs,
        }),
    }
}

/// Why a directory a human offered as a write grant cannot become one.
///
/// A typed error rather than a message, because the two entry points render
/// it differently — the CLI flag prints English and exits, the `/add-dir`
/// slash command sets a localized status line — while the *rule* they apply
/// has to be one thing (see [`resolve_grant_dir`]).
#[derive(Debug)]
pub(crate) enum GrantDirError {
    /// `canonicalize` failed: the path does not exist, or is unreadable.
    Unresolvable(std::io::Error),
    /// It resolves, but not to a directory.
    NotADirectory,
}

/// Resolve one human-stated write grant to the single spelling every later
/// layer compares against, or say why it cannot be one.
///
/// Canonicalized at the moment the human states their intent, so the session
/// record, the sandbox profile and the system prompt all see one spelling,
/// and a bad path is refused up front instead of surfacing later as a
/// mid-task tool denial the model cannot act on.
///
/// Through the agent crate's [`deep_code_agent::canonicalize`], not
/// `Path::canonicalize`, because "a single spelling" is the whole claim above
/// and the two readings differ. On macOS the agent's version collapses the
/// firmlinked `/System/Volumes/Data/...` alias onto the short spelling; this
/// one did not, so `--add-dir /System/Volumes/Data/Users/x/repo` was *signed
/// into the session record* in a form `runtime_launch` then re-resolved to a
/// different string — and a grant whose recorded spelling no longer resolves
/// to itself is dropped on resume with "it now resolves to …, so it is no
/// longer the directory that was approved". That message exists to report a
/// symlink planted over an approved directory; here it fired on an honest
/// grant, and the boundary silently narrowed.
///
/// One body, and that is the half of the fix that lasts. There are two ways a
/// human grants a root — this flag and `App::add_dir_command` — and the
/// correction above landed on only this one, leaving the slash command on
/// `Path::canonicalize` with the identical consequence. Two spellings of one
/// rule cannot be kept in step by a comment; they can by having one.
pub(crate) fn resolve_grant_dir(candidate: &Path) -> Result<PathBuf, GrantDirError> {
    let canonical =
        deep_code_agent::canonicalize(candidate).map_err(GrantDirError::Unresolvable)?;
    if !canonical.is_dir() {
        return Err(GrantDirError::NotADirectory);
    }
    Ok(canonical)
}

/// Resolve and collect one `--add-dir` grant (see [`resolve_grant_dir`]).
fn push_add_dir(add_dirs: &mut Vec<PathBuf>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        eprintln!("--add-dir needs a directory path");
        std::process::exit(2);
    }
    let canonical = match resolve_grant_dir(Path::new(trimmed)) {
        Ok(path) => path,
        Err(GrantDirError::Unresolvable(error)) => {
            eprintln!("--add-dir {trimmed} cannot be resolved: {error}");
            std::process::exit(2);
        }
        Err(GrantDirError::NotADirectory) => {
            eprintln!("--add-dir {trimmed} is not a directory");
            std::process::exit(2);
        }
    };
    if !add_dirs.contains(&canonical) {
        add_dirs.push(canonical);
    }
}

/// Parse the TUI flags (`--new`, `-c`/`--continue`, `-r`/`--resume [id]`) into
/// a [`StartupIntent`]. Last intent wins; unknown args abort with usage.
fn parse_tui_args(args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let mut intent = StartupIntent::New;
    let mut add_dirs: Vec<PathBuf> = Vec::new();
    let mut positional = Vec::new();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--new" => intent = StartupIntent::New,
            "--continue" | "-c" => intent = StartupIntent::ContinueLatest,
            "--resume" | "-r" => {
                if index + 1 < args.len() && !args[index + 1].starts_with('-') {
                    index += 1;
                    intent = StartupIntent::ResumeId(args[index].clone());
                } else {
                    intent = StartupIntent::ResumePicker;
                }
            }
            value if value.starts_with("--resume=") => {
                let id = value.trim_start_matches("--resume=");
                intent = if id.is_empty() {
                    StartupIntent::ResumePicker
                } else {
                    StartupIntent::ResumeId(id.to_string())
                };
            }
            "--add-dir" => {
                if index + 1 < args.len() {
                    index += 1;
                    push_add_dir(&mut add_dirs, &args[index]);
                } else {
                    eprintln!("--add-dir needs a directory path");
                    std::process::exit(2);
                }
            }
            value if value.starts_with("--add-dir=") => {
                push_add_dir(&mut add_dirs, value.trim_start_matches("--add-dir="));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    if !positional.is_empty() {
        eprintln!(
            "Unknown arguments: {}. Try `{prog} --help`.",
            positional.join(" ")
        );
        print_usage();
        std::process::exit(2);
    }

    CliArgs {
        mode: RunMode::Tui { intent, add_dirs },
    }
}

fn parse_doctor_command(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let mut json = false;
    while let Some(arg) = args.first().cloned() {
        match arg.as_str() {
            "--json" => {
                json = true;
                args.remove(0);
            }
            other => {
                eprintln!("Unknown doctor argument '{other}'. Usage: {prog} doctor [--json]");
                std::process::exit(2);
            }
        }
    }
    CliArgs {
        mode: RunMode::Doctor { json },
    }
}

fn parse_serve_command(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let mut host = "127.0.0.1".to_string();
    let mut port = 7878u16;
    let mut auth_token = None;
    let mut resume = None;
    // None = not given on CLI → fall back to env below.
    let mut approval_mode: Option<bool> = None;
    let mut add_dirs: Vec<PathBuf> = Vec::new();

    while let Some(arg) = args.first().cloned() {
        match arg.as_str() {
            "--add-dir" => {
                args.remove(0);
                let value = require_value(&mut args, "--add-dir");
                push_add_dir(&mut add_dirs, &value);
            }
            // The `=` spelling too: tui and -p accept it, and a flag that
            // parses in two entry points but errors in the third reads like a
            // typo on the user's side rather than the truth (an omission here).
            value if value.starts_with("--add-dir=") => {
                args.remove(0);
                push_add_dir(&mut add_dirs, value.trim_start_matches("--add-dir="));
            }
            "--approval-mode" => {
                args.remove(0);
                let value = require_value(&mut args, "--approval-mode");
                approval_mode = Some(match value.as_str() {
                    "autonomous" => true,
                    "interactive" => false,
                    other => {
                        eprintln!(
                            "Invalid --approval-mode '{other}'. Use 'interactive' or 'autonomous'."
                        );
                        std::process::exit(2);
                    }
                });
            }
            "--host" => {
                args.remove(0);
                host = require_value(&mut args, "--host");
            }
            "--port" => {
                args.remove(0);
                port = require_value(&mut args, "--port")
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Invalid --port value");
                        std::process::exit(2);
                    });
            }
            "--auth-token" => {
                args.remove(0);
                auth_token = Some(require_value(&mut args, "--auth-token"));
            }
            "--resume" => {
                args.remove(0);
                resume = Some(require_value(&mut args, "--resume"));
            }
            other => {
                eprintln!(
                    "Unknown serve argument '{other}'. Usage: {prog} serve [--host HOST] [--port PORT] [--auth-token TOKEN] [--resume ID] [--approval-mode interactive|autonomous] [--add-dir DIR]..."
                );
                std::process::exit(2);
            }
        }
    }

    // CLI flag wins; otherwise DEEP_CODE_APPROVAL_MODE=autonomous; else interactive.
    let autonomous_approvals = approval_mode.unwrap_or_else(|| {
        std::env::var("DEEP_CODE_APPROVAL_MODE")
            .map(|value| value.eq_ignore_ascii_case("autonomous"))
            .unwrap_or(false)
    });

    CliArgs {
        mode: RunMode::Serve {
            host,
            port,
            auth_token,
            resume,
            autonomous_approvals,
            add_dirs,
        },
    }
}

fn parse_eval_command(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let mut subset = "lite".to_string();
    // dev(23 题)是默认:便宜、适合联调,避免误触 300 题的 test 全量。
    let mut split = "dev".to_string();
    let mut sample = None;
    let mut parallel = 1;
    let mut json = false;
    let mut markdown = false;
    let mut timeout_secs = 300;
    let mut out_dir = PathBuf::from("eval-out");
    let mut resume = false;

    while let Some(arg) = args.first().cloned() {
        match arg.as_str() {
            "--subset" => {
                args.remove(0);
                subset = require_value(&mut args, "--subset");
            }
            "--split" => {
                args.remove(0);
                split = require_value(&mut args, "--split");
            }
            "--out" => {
                args.remove(0);
                out_dir = PathBuf::from(require_value(&mut args, "--out"));
            }
            "--resume" => {
                args.remove(0);
                resume = true;
            }
            "--sample" => {
                args.remove(0);
                sample = Some(
                    require_value(&mut args, "--sample")
                        .parse()
                        .unwrap_or_else(|_| {
                            eprintln!("Invalid --sample value");
                            std::process::exit(2);
                        }),
                );
            }
            "--parallel" => {
                args.remove(0);
                parallel = require_value(&mut args, "--parallel")
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Invalid --parallel value");
                        std::process::exit(2);
                    });
            }
            "--json" => {
                json = true;
                args.remove(0);
            }
            "--markdown" => {
                markdown = true;
                args.remove(0);
            }
            "--timeout" => {
                args.remove(0);
                timeout_secs = require_value(&mut args, "--timeout")
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Invalid --timeout value");
                        std::process::exit(2);
                    });
            }
            other => {
                eprintln!(
                    "Unknown eval argument '{other}'. Usage: {prog} eval \
[--subset lite|verified] [--split dev|test] [--sample N] [--parallel N] \
[--json] [--markdown] [--timeout SECS] [--out DIR] [--resume]"
                );
                std::process::exit(2);
            }
        }
    }

    CliArgs {
        mode: RunMode::Eval(EvalArgs {
            subset,
            split,
            sample,
            parallel,
            json,
            markdown,
            timeout_secs,
            out_dir,
            resume,
        }),
    }
}

/// Parse `github install [flags]` / `github status`.
fn parse_github_command(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let usage = format!(
        "Usage: {prog} github install [--with-app] [--app-id ID --app-private-key FILE] \
[--ref REF] [--lang zh|en] [--permission-mode MODE] [--path FILE] [--force] [--print] \
[--skip-secrets]\n       {prog} github status"
    );

    let Some(subcommand) = args.first().cloned() else {
        eprintln!("{usage}");
        std::process::exit(2);
    };
    args.remove(0);

    match subcommand.as_str() {
        "status" => {
            if !args.is_empty() {
                eprintln!("Usage: {prog} github status");
                std::process::exit(2);
            }
            CliArgs {
                mode: RunMode::Github(GithubCommand::Status),
            }
        }
        "install" => {
            let mut install = InstallArgs::default();
            while let Some(arg) = args.first().cloned() {
                args.remove(0);
                match arg.as_str() {
                    "--with-app" => install.with_app = true,
                    "--force" => install.force = true,
                    "--print" | "--dry-run" => install.print_only = true,
                    "--skip-secrets" => install.skip_secrets = true,
                    "--app-id" => install.app_id = Some(require_value(&mut args, "--app-id")),
                    "--app-private-key" => {
                        install.app_key_file =
                            Some(PathBuf::from(require_value(&mut args, "--app-private-key")));
                    }
                    "--ref" => {
                        let value = require_value(&mut args, "--ref");
                        install.workflow_ref = Some(
                            crate::github::parse_workflow_ref(&value).unwrap_or_else(|| {
                                eprintln!(
                                    "Invalid --ref '{value}'. Use a branch or tag name \
                                     (letters, digits, '.', '_', '-', '/')."
                                );
                                std::process::exit(2);
                            }),
                        );
                    }
                    // Validated here, like `-p`'s own `--permission-mode`, and
                    // unlike the raw strings these used to be. The value is
                    // interpolated into the generated workflow unquoted, so an
                    // unvalidated one had two ways to go wrong: a plain typo
                    // (`acceptEdits`) shipped a file whose misconfiguration
                    // only showed up in someone else's CI run, and a value
                    // carrying `:` or a newline broke — or extended — the YAML.
                    // Parsing to an enum here makes what reaches the file one
                    // of a fixed set of tokens by construction, so neither is
                    // reachable rather than merely unlikely.
                    "--lang" => {
                        let value = require_value(&mut args, "--lang");
                        install.lang = Some(Lang::from_tag(&value).unwrap_or_else(|| {
                            eprintln!("Invalid --lang '{value}'. Use 'zh' or 'en'.");
                            std::process::exit(2);
                        }));
                    }
                    "--permission-mode" => {
                        let value = require_value(&mut args, "--permission-mode");
                        install.permission_mode =
                            Some(PermissionMode::parse(&value).unwrap_or_else(|| {
                                eprintln!(
                                    "Invalid --permission-mode '{value}'. Use 'default', \
                                     'accept_edits', or 'yolo'."
                                );
                                std::process::exit(2);
                            }));
                    }
                    "--path" => {
                        install.path = Some(PathBuf::from(require_value(&mut args, "--path")))
                    }
                    "--api-key" => install.api_key = Some(require_value(&mut args, "--api-key")),
                    other => {
                        eprintln!("Unknown install argument '{other}'.");
                        eprintln!("{usage}");
                        std::process::exit(2);
                    }
                }
            }
            CliArgs {
                mode: RunMode::Github(GithubCommand::Install(install)),
            }
        }
        other => {
            eprintln!("Unknown github subcommand '{other}'. Use install or status.");
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
}

fn require_value(args: &mut Vec<String>, flag: &str) -> String {
    if args.is_empty() {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    }
    args.remove(0)
}

fn parse_session_command(mut args: Vec<String>) -> CliArgs {
    let prog = program_name();
    let Some(subcommand) = args.first().cloned() else {
        eprintln!("Usage: {prog} session <list|resume|delete|export|handoff> [id]");
        print_session_usage();
        std::process::exit(2);
    };
    args.remove(0);

    match subcommand.as_str() {
        "list" => {
            if !args.is_empty() {
                eprintln!("Usage: {prog} session list");
                std::process::exit(2);
            }
            CliArgs {
                mode: RunMode::SessionList,
            }
        }
        "resume" => {
            let Some(id) = args.first().cloned() else {
                eprintln!("Usage: {prog} session resume <id>");
                std::process::exit(2);
            };
            if args.len() > 1 {
                eprintln!("Usage: {prog} session resume <id>");
                std::process::exit(2);
            }
            CliArgs {
                mode: RunMode::Tui {
                    intent: StartupIntent::ResumeId(id),
                    add_dirs: Vec::new(),
                },
            }
        }
        "delete" => {
            let Some(id) = args.first().cloned() else {
                eprintln!("Usage: {prog} session delete <id>");
                std::process::exit(2);
            };
            if args.len() > 1 {
                eprintln!("Usage: {prog} session delete <id>");
                std::process::exit(2);
            }
            CliArgs {
                mode: RunMode::SessionDelete { id },
            }
        }
        "handoff" | "export" => {
            let [id] = args.as_slice() else {
                eprintln!("Usage: {prog} session {subcommand} <id>");
                std::process::exit(2);
            };
            let id = id.clone();
            CliArgs {
                mode: if subcommand == "handoff" {
                    RunMode::SessionHandoff { id }
                } else {
                    RunMode::SessionExport { id }
                },
            }
        }
        other => {
            eprintln!("Unknown session subcommand '{other}'. Use list, resume, delete, or export.");
            std::process::exit(2);
        }
    }
}

pub fn workspace_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|error| {
        eprintln!("failed to resolve workspace: {error}");
        std::process::exit(1);
    })
}

/// How the JS launcher tells the binary what the user actually typed. See
/// [`program_name`].
pub(crate) const PROGRAM_NAME_ENV: &str = "DEEP_CODE_PROGRAM_NAME";

/// The name the user actually invoked us by.
///
/// Distribution makes this necessary: the npm package installs the binary as
/// `deepcode`, while `cargo build` produces `deep-code`. Hardcoding either one
/// tells half the users to run a command that does not exist on their machine.
///
/// `argv[0]` alone stopped answering the question once the npm package grew a JS
/// launcher. npm links `deepcode` at `bin/deepcode`, and that launcher spawns
/// the downloaded binary under the deliberately distinct name `deepcode-bin`
/// so a download can never clobber the launcher — after which `argv[0]` is
/// `deepcode-bin`, a command on nobody's PATH, and it went into every usage
/// line, `--version`, and every "Try `… --help`" error. Those are the first
/// lines a new user reads. So the launcher passes the name it was invoked as
/// through [`PROGRAM_NAME_ENV`], and that wins over `argv[0]`; a `cargo`-built
/// binary sets nothing and keeps reading `argv[0]` exactly as before.
///
/// Neither source is under this process's control and both land on a terminal,
/// so both are neutralized and bounded — a command name is a word, not a
/// paragraph, and not a cursor-positioning escape.
pub(crate) fn program_name() -> String {
    resolve_program_name(
        env::var(PROGRAM_NAME_ENV).ok(),
        env::args_os().next().map(PathBuf::from).and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        }),
    )
}

/// [`program_name`]'s rule, against explicit inputs — the same seam
/// `Lang::resolve` keeps behind `Lang::from_env`, because both answers come out
/// of the process environment and a test that sets one is a test that races
/// every other test in the binary.
fn resolve_program_name(override_name: Option<String>, argv0: Option<String>) -> String {
    /// Long enough for any real command name, short enough that nothing can
    /// spend this as a line of its own.
    const MAX_CHARS: usize = 32;
    override_name
        .filter(|name| !name.trim().is_empty())
        .or(argv0)
        .map(|name| {
            deep_code_agent::neutralize_display_text(name.trim())
                .chars()
                .take(MAX_CHARS)
                .collect::<String>()
        })
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "deepcode".to_string())
}

/// The `-p` flag list, one group per line, in the order `--help` shows them.
///
/// One source for two surfaces: `--help` prints the groups on their own lines,
/// and the usage line [`parse_print_args`] dumps on a bad argv joins them into
/// one. They used to be written twice by hand and had drifted — `--help` was
/// missing `--add-dir` and `[--new | -c | --resume ID]` and abbreviated the
/// permission modes to `MODE`, so the help a user asked for was *less*
/// complete than the help they got by mistyping a flag.
///
/// `pub(crate)` only so `contract_docs` can hold the README's flag list to the
/// same set of flags the parser accepts.
pub(crate) const PRINT_FLAG_GROUPS: [&str; 4] = [
    "[PROMPT] [--output-format text|json|stream-json]",
    "[--permission-mode default|accept_edits|yolo] [--timeout SECS]",
    "[--verbose] [--add-dir DIR]...",
    "[--new | -c | --resume ID]",
];

/// Every `-p` flag on one line: the error-path usage.
fn print_flag_groups() -> String {
    PRINT_FLAG_GROUPS.join(" ")
}

/// The `-p` exit codes, rendered from the constants the headless run actually
/// returns, so the help cannot go on naming a code the process stopped using.
fn print_exit_codes() -> String {
    format!(
        "exit {EXIT_OK} finished | {EXIT_FAILURE} error | {EXIT_USAGE} usage \
| {EXIT_TIMEOUT} timeout | {EXIT_INTERRUPT} interrupt"
    )
}

/// The `--help` body.
///
/// English, like every other line this binary prints outside the TUI. It was
/// the one surface that mixed: an English header over Chinese annotations,
/// with `/lang` and `DEEP_CODE_LANG` unable to touch either — so the first
/// thing a new user saw contradicted the rule
/// `the_age_column_is_english_like_every_other_column` states for the rest of
/// the CLI. The TUI stays bilingual; these are the command-line surfaces.
fn usage_text() -> String {
    let prog = program_name();
    let mut lines = vec![
        "Commands:".to_string(),
        format!("  {prog}                # new session"),
        format!("  {prog} -c             # continue the latest session in this workspace"),
        format!("  {prog} -r             # pick a session to resume"),
        format!(
            "  {prog} --add-dir DIR  # extra writable directory (repeatable; works with -p/serve, saved with the session)"
        ),
        format!(
            "  {prog} -p \"PROMPT\"    # headless one-shot: the answer on stdout, diagnostics on stderr"
        ),
        format!(
            "                          #   piped stdin is attached as DATA below the instruction"
        ),
        format!("                          #   {}", print_exit_codes()),
    ];
    // One group per line, the same groups the error path joins: a flag added
    // to `PRINT_FLAG_GROUPS` appears here without anyone remembering to.
    for (index, group) in PRINT_FLAG_GROUPS.iter().enumerate() {
        if index == 0 {
            lines.push(format!("  {prog} -p {group}"));
        } else {
            lines.push(format!("              {group}"));
        }
    }
    lines.extend([
        format!("  {prog} github install [--with-app]   # install the CI bot into this repo (--print to preview)"),
        format!("  {prog} github status                 # show the CI bot's status"),
        format!("  {prog} doctor [--json]"),
        format!("  {prog} serve [--host HOST] [--port PORT]"),
        format!("  {prog} session list|resume|delete|export|handoff"),
        format!("  {prog} eval [--subset lite] [--split dev|test] [--sample N] [--parallel N]"),
        "              [--timeout SECS] [--out DIR] [--resume] [--json] [--markdown]".to_string(),
        String::new(),
        format!("  {prog} --help | --version"),
    ]);
    lines.join("\n")
}

/// Usage on the error path: stderr, because the caller exits non-zero.
fn print_usage() {
    eprintln!("{}", usage_text());
}

fn print_session_usage() {
    let prog = program_name();
    let workspace = workspace_root();
    eprintln!("{}", format_sessions_storage_note(&workspace, &prog));
    eprintln!("Examples:");
    eprintln!("  {prog} session list");
    eprintln!("  {prog} session resume <session_id>");
    eprintln!("  {prog} session export <session_id>");
    eprintln!("  {prog} session handoff <session_id>");
    eprintln!("  {prog} -c            # continue the latest session");
    eprintln!("  {prog} -r            # pick a session to resume");
}

#[cfg(test)]
mod tests;
