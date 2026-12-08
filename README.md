# deep-code

English | [简体中文](./README.zh-CN.md)

A DeepSeek-powered terminal coding agent, written in Rust. One small binary: streaming TUI, OS-level sandboxing, role-based sub-agents, and a safety-first execution policy.

## Highlights

**Small, fast, self-contained**

- Single native binary (~4–6 MB) per platform — no Node/Python runtime needed at run time. Prebuilt for macOS (arm64/x64), Linux (x64/arm64, glibc ≥ 2.35), and Windows (x64).
- The npm installer fetches the platform binary and verifies its SHA-256. musl hosts (Alpine and most slim images) are not supported yet — the installer detects and refuses them with a clear error instead of installing a broken binary.

**Safety-first execution**

- **Three permission modes.** Cycle with Shift+Tab. Once the YOLO warning and key hint appear, press F2 followed by F7 to confirm. Press Shift+Tab again to skip YOLO and return to `default`.
  - `default` prompts for calls that reach approval without standing consent. File reads, local search and commands that match a trust rule run directly.
  - `accept_edits` also approves workspace edits, bounded filesystem commands such as `mkdir src/x`, and child dispatches that grant only workspace writes.
  - `yolo` approves all remaining calls eligible for automatic approval and gives sandboxed commands network access unless `[sandbox] network = "never"`.

  Write-root requests and unauthorized irreversible outward commands, such as package publishing or force pushes, require explicit approval in every interactive mode. Unattended runs deny those requests. The global `[sandbox] allow_irreversible` setting can pre-authorize a command class. Policy denials apply in all three modes.
- **OS sandbox (macOS / Linux)** — shell/job commands run inside macOS Seatbelt or Linux Landlock+seccomp: writes confined to the workspace, any root you granted (`--add-dir`, `/add-dir`, an approved `request_write_root`), the command's own cwd and the system temp dirs, **no network by default**. With `network = "prompt"`, declare egress for commands that need it (installs, `git push`, dev servers). Outside YOLO, these calls need approval unless standing consent covers them. `[sandbox] network = prompt|always|never` tunes this, and project-level config can only tighten it. If no sandbox backend is available, commands are refused rather than silently run bare. `[sandbox] mode = "off"` is the one deliberate exception on the other side of that: for a host where the boundary is already provided outside this process (a container, a micro-VM, a disposable CI runner), it runs commands bare instead of refusing, is settable only from the global layer, is reported by `deepcode doctor`, carries a permanent `[unsandboxed]` marker in the status line, and is refused outright by the eval harness.
  When running as root on macOS or Linux, set a custom `TMPDIR` to its physical path. The sandbox recognizes standard OS aliases for system temp directories.
  **On Linux, how completely writes are confined depends on your kernel**: Landlock gained the right governing `truncate(2)` in ABI 3 (Linux 6.2) and the one governing device `ioctl(2)` in ABI 5 (Linux 6.10), and a right the kernel cannot express is one it never checks. The two gaps are not the same gap, so they are not reported as one. Below 6.2 (Ubuntu 22.04, Debian 12, RHEL 9) every other write outside the roots is still refused — create, delete, open-for-write — so the residual is destructive (a file outside the roots can be emptied), never disclosing. Below 6.10 (Ubuntu 24.04 and most current distros) the path-write boundary is fully intact; what goes unchecked is `ioctl` on a device node, so the reach is bounded by which devices your user can open rather than by which paths were granted — and the `/dev` nodes this sandbox grants for redirection are granted *without* the ioctl right (on kernels that enforce it, this deliberately breaks pty allocation inside the sandbox — expect/pexpect-style tools — and the model is told that refusal is by design, not a path denial to fix with `/add-dir`). `deepcode doctor` names the exact gaps, the approval panel says "partial sandbox" rather than "sandboxed execution", and the model's tool description carries the sentence for the gap you actually have — it is the one issuing the write, so it is the last place a gap may be rounded, in either direction. The network guarantee is unaffected: seccomp denies the `socket`/`connect` syscalls outright, with no per-kernel right to negotiate; `io_uring` is denied under every policy (a syscall filter never sees ring submissions, so leaving it reachable would have made that denial advisory); and the syscalls that hand over another process's memory or an already-open socket — `process_vm_readv`, `pidfd_getfd` and friends — are denied alongside `ptrace`. Unprivileged user namespaces are closed in all three spellings — `unshare`/`setns` refused outright, `clone(CLONE_NEWUSER)` refused by argument filter, `clone3` answered with ENOSYS so every libc falls back to the filterable `clone(2)`; the practical cost is that browser sandboxes launched inside the agent sandbox (Puppeteer/Playwright headless Chromium) need `--no-sandbox`, the same flag they already need on distros that restrict unprivileged userns.
  **Windows, please read**: only Job Object process-tree containment exists there — **file writes and network are not restricted**, and the `network` setting is a no-op. The deny floor and the approval gate still apply, but "out-of-workspace writes get blocked for you" does not hold on Windows. `deepcode doctor` reports exactly what is enforced on your machine.
- **Deny floor** — catastrophic commands are hard-refused at any tier and cannot be allow-listed: `rm -rf` on system roots, disk formatting (`format C:`, volume-GUID/device-path/`\\?\` spellings, `diskpart`), registry deletion, and friends — including their Windows spellings.
- **Model-requested write grants** — when a task genuinely needs a directory outside the granted roots, the model can call `request_write_root` with a stated reason; the approval panel shows the resolved directory and that reason (labelled as the model's claim), and you decide — a symlink spelling is resolved before you judge, the grant is re-checked against that exact resolution at approval time (a path swapped under the prompt is refused), and requests that cover the home directory or filesystem root, or that overlap a credential store (`~/.ssh`, the AWS/GCP/Azure trio, `~/.gnupg`, `~/Library/Keychains`, other agents' token stores, … and deep-code's own `~/.deep-code`, which holds the API key), bounce before you are even asked. That refusal is in-process, so it holds on every platform — and it is the floor's own work, not the sandbox's: on macOS the Seatbelt profile denies writes to the same list (by resolved path, so a symlinked `~/.aws` is covered), but on Linux this floor is the *only* one of the two, because Landlock is allow-list-only and cannot express a deny inside a granted root, and on Windows there is no filesystem confinement at all. One limit worth knowing: the floor refuses to *widen* the boundary onto those paths — it does not narrow anything, so a session started inside your home directory already has them writable. Approval widens the boundary live — no relaunch — and the grant persists with the session like an `--add-dir`, re-checked against this same floor on `-c` (the session file lives inside the workspace, so it is itself something the model can write). Denial grants nothing and tells the model not to ask again, though it can; what is guaranteed is that no channel auto-approves: not `yolo`, not the `auto` classifier, not config auto-allow, not session memory. `Enter` on that panel defaults to **deny**.
- **Trust that doesn't leak** — "always allow" for shell matches on command identity (program + subcommand): trusting `git push` does not wave through `git status`. Flags that change *what executes or where it writes* (`--config`, `--exec-path`, `--output`, `--target-dir`, …) break the trust match and re-prompt, and so does any operand that names a path outside the working directory by spelling (`git diff /dev/null ~/.ssh/id_rsa` asks; `git diff main..HEAD` does not) — the sandbox leaves reads open, so that spelling is the read fence. Shell metacharacters (`$`, backticks, redirection, brace expansion, glob patterns, subshells) route to approval instead of being parsed optimistically — the gate compares written text against its rules, and anything the shell would rewrite first is excluded rather than guessed at; which characters those are is checked against the real shell by a test, not remembered. Commands that run without a prompt — a trusted identity, a remembered session consent, an accept-edits file operation — are executed as the exact words the gate parsed, with no shell in between (`&&` and `;` are sequenced by deep-code itself); only a command a human approved as text gets shell semantics, because that text is what the human read.

**Sub-agents with real guardrails**

- Delegate investigation or implementation to child agents via one blocking `agent` tool call; issue several calls in one turn to run children in parallel.
  Six roles — `general` / `explore` / `plan` / `review` / `verifier` are strictly read-only; **only `implementer` can write**, and dispatching one is itself an approval point: the human authorizes the dispatch, the child's workspace writes then proceed unattended (on the tiers where writes would prompt).
  Network is dispatch-scoped the same way: children have **no network at all** unless dispatched with `network: true`, which is its own approval point (the prompt says what it means — anything the child reads may be sent to external hosts). A granted child gets `fetch_url`/`web_search` and egress for its allow-listed commands; the command allow-list itself never widens. A child also **inherits this session's permission mode**, which keeps the session's policy readings (egress, the sandbox switch) coherent — but inheritance is not capability. A child's own gated calls are decided by the unattended sub-agent policy, which never consults the mode, so a shell command outside the trusted list (`git push`, `npm run e2e`) is denied in **every** mode, `yolo` included. There are exactly two ways out, and both are decisions you make at dispatch time: `allow_commands` names command identities the child may run (`["git push"]` raises its own approval prompt naming them), and `network: true` grants egress. Without one of those the denial tells the child to report the need, and the **parent** — which does have the human, or the mode — runs it. A child still cannot be helped into an irreversible command: `allow_commands` cannot lift that floor either, so the parent runs those. Denied prompts inside a child state the real reason — auto-denied by policy, no user saw it — and name the recovery (work within the grant, or report back for a re-dispatch), instead of pretending a user refused. A child that runs out of its tool-call budget hands its **partial report** back with the failure, so the parent can continue from it rather than re-dispatching from zero. A *cancelled* child reports only that it was cancelled — the cancel is the user's own decision, and the parent is by definition still there to decide what happens next.
- Sub-agents inherit the parent agent's model and reasoning effort for their task requests. Live progress appears in the parent transcript as `[explore] +41s step 7/50: grep_files`.
- Child token spend is folded into the parent session's cost tracking.

**Sessions you can trust**

- Persistence with `-c` resume and the `-r` picker. `/restore` opens a round picker with prompt previews and workspace snapshot availability. Choose a saved point with Enter, or use `/restore 10` to open a new conversation with the messages, attachments, saved tool results, and workspace files through the end of round 10. Each copy has its own sibling directory and session ID. Open either directory to resume its conversation. Checkpoints use copy-on-write clones where the filesystem supports them (APFS, Btrfs, XFS).
- Context compaction runs near the window or on demand with `/compact [focus]`. DeepSeek writes a handover covering the task, changes, decisions and pending work. A long tool-running turn can fold earlier batches while keeping the original user instructions, steering messages and two most recent batches in context. An automatic in-turn handover replaces those records only when it reduces estimated input size. Original entries are available in the round history. Esc cancels a handover. A failed summary leaves the history available for a later attempt. Under session storage pressure the agent can use a mechanical summary to keep the record savable. `/status` shows costs per request, cache savings and sub-agent spend in your selected currency.
- Shell output past the inline window is saved to a file **in full** (64 MB per-stream cap, head kept) and the result names its path. For a failed command, the result also shows up to four numbered diagnostic lines per stream from before the displayed tail. Files under `.deep-code/spill/` are kept while the workspace has saved conversations so archived tool results can still be restored. In workspaces without saved conversations, runs idle for a week are cleaned up at launch. Checkpoints and default code search skip the spill directory.

**A TUI that stays honest**

- Streaming responses with DeepSeek reasoning, mouse scroll/select, paste folding, completion menus. Prompt history survives restarts (per workspace, the newest 100, under `~/.deep-code/prompt-history/`, text only — a paste over 64 KB is kept for the session only — and out of the model's reach), and Ctrl+R searches it backwards, readline style. Code blocks are syntax-highlighted (75 bundled grammars, 24-bit or 256-color to match the terminal), and pipe tables lay out as real columns — CJK-aware widths, cells wrapping in place, degrading to plain text when the window can't hold them. Type while the model streams — your input queues and is sent as a follow-up when the turn ends (mid-turn steering).
- Every `write_file`/`apply_patch` is followed in the transcript by the diff of what was actually written (coloured ± hunks; folded past 40 lines, click to open), in every permission tier — not only when an approval panel happened to show a preview. `/diff [path]` shows the working tree against `HEAD` the same way, with untracked files named. Approval panel shows a real change preview; running tools display their own elapsed clock (`agent … · 47s`) instead of a frozen screen; the status line stays minimal (tier, effective model, context usage).
- For multi-step work the model keeps a task list with `todo_write`; each update shows in the transcript as a checklist (done struck through, the current step bold), so a long turn reads as "step 3 of 7" rather than a stream of tool calls.
- Bilingual UI (English / 中文), hot-switchable with `/lang`. Graceful shutdown end to end: SIGTERM/SIGINT drain properly, and process groups are killed as a tree — no orphaned dev servers squatting on ports.

**Model and reasoning effort**

- DeepCode defaults to `deepseek-flash` with `high` reasoning effort. Use `/model` or set `provider.model` and `provider.reasoning_effort` to choose the model and effort.

**Image understanding**

- **Attach an image by pasting it, dropping a file in, typing `@` in the file menu, or `/image <path>`.** `Ctrl+V` reads the system clipboard and attaches whatever image it carries — a screenshot, a file copied in Finder, a picture copied out of another application — storing it under `<workspace>/.deep-code/images/`, content-addressed so pasting the same shot twice is one file. The terminal's **own** paste key can attach an image too, by two separate routes, and which one applies depends on whether the clipboard carries any text at all: for a file copied in Finder it does (the file's *name*), so a paste that is exactly an image name we cannot open sends us to the clipboard for the file itself; for a screenshot or a picture copied from an application the clipboard is pixels alone, leaving the terminal nothing to send — and a terminal that forwards the empty paste anyway is telling us a paste was requested, which is the second route. A terminal that stays silent in that case leaves `Ctrl+V` as the only key that works, so that is the one to reach for when you want certainty. Dragging a file in works as it always did, because a terminal hands a dropped file over as its path. The composer shows a `[图片 #N PNG]` chip where the image sits, and `/image` with no argument lists what is attached and where it lives.
- **Images become immutable observations when a turn starts or `read_file` reads them.** The transcript stores a content-addressed asset reference, so editing or deleting the source file does not change a past observation. Text and images stay in order, including native tool results with their original call IDs. Compaction preserves image source metadata without resending archived pixels.
- **DeepSeek validates the images selected for a new message.** If the submission fails, use `/retry` to bring its text and saved attachments back into the composer. The session keeps up to 32 recent drafts within a 4 MiB budget for their text, diagnostics, and attachment references. Image files are stored separately. Historical images can be omitted during replay, with the reason recorded. `[vision] detail` is sent to the provider (`low`, `original`, or `auto`). Uploaded bytes keep their original resolution. Assets under `<workspace>/.deep-code/images/` are not cleaned up automatically.
**Tool workflow**

- **Tool output has a bounded continuation path.** `read_file` returns text pages with `next_start_byte`, even for large files and long UTF-8 lines, and returns image files as visual observations. Oversized generic tool text is saved under `.deep-code/spill/tool-results/`; execution results report independent stdout/stderr windows and spill completeness. If spilling fails, `job action=tail stream=stdout|stderr start_byte=…` pages through the retained memory buffer with an explicit continuation cursor.
- **Commands accept bounded stdin.** `shell` sends optional `stdin` followed by EOF. `job` start can keep an input pipe with `interactive: true`; `input` sends exact bytes and `close_stdin` sends EOF. Each input is at most 64 KiB and passes the execution permission gate. These are pipes, so terminal-specific applications may require a future PTY backend.

## Install

The npm installer and launcher support Node.js 18 or newer. Use an npm version compatible with your Node.js version. For new setups, choose a maintained Node.js LTS release such as 22 or 24.

With npm 12 or newer, explicitly approve DeepCode's installation script. Use the same command with npm 11.16.0 or newer if `strict-allow-scripts=true` is enabled.

```sh
npm install -g --allow-scripts=@liwenkai/deepcode @liwenkai/deepcode@latest
```

With npm 11 or earlier, the default script policy lets you use the standard global install command.

```sh
npm install -g @liwenkai/deepcode@latest
```

Use the same command to update. The installed command is `deepcode`. The installation script downloads the platform binary from GitHub Releases and verifies its SHA-256 checksum.

The prebuilt binaries run directly without Node.js. [GitHub Releases](https://github.com/liwenka1/deep-code/releases)

## Quick start

```sh
deepcode            # start a new session
```

Set your DeepSeek API key on first run (or use the `DEEPSEEK_API_KEY` environment variable):

```
/apikey sk-...
```

## Usage

```
deepcode                 # new session
deepcode -c              # continue the latest session
deepcode -r              # pick a session to resume
deepcode --new           # explicitly new session
deepcode --add-dir DIR   # grant an extra writable directory (repeatable; works with -p/serve too)
deepcode -p "..."        # headless one-shot: run a full turn, print the answer (see below)
deepcode --help          # command overview (--version prints the version)
deepcode doctor [--json] # environment self-check
deepcode serve    # run as an HTTP server
deepcode eval            # SWE-bench rollout (see below)
deepcode session list|resume|delete|export
```

Common slash commands: `/help` `/model` `/apikey` `/lang` `/resume` `/clear` `/sessions` `/checkpoints` `/restore` `/agents` `/copy` `/add-dir` `/image` `/init` (`/model` opens the model/thinking picker; `/model <name>` switches directly, and `/help` lists everything plus keybindings).

### Working across sibling repos (`--add-dir`)

For "one project, several repos" setups (an SDK repo plus its host app), grant the sibling at launch:

```sh
cd ~/code/my-sdk
deepcode --add-dir ../host-app
```

- **Both layers open together**: the file tools accept **absolute paths** that land inside a granted directory (relative paths always resolve against the primary workspace; `..` and symlink escapes stay rejected), and the OS sandbox adds the directory as a write root — for shell commands, the credential-dir write denials (`~/.ssh` and friends) still outrank every grant. The built-in file tools are bounded by the granted roots themselves, so only grant trees you mean to hand over.
- **Grants persist with the session**: they are stored in the session record, so `deepcode -c` restores the same boundary; `--add-dir` on a resume merges in and is saved. The record sits inside the workspace, so it is a file the model can write — the grants in it therefore carry an HMAC keyed by `~/.deep-code/session-key`, and a list that does not verify is dropped on resume with a warning rather than restored — as is a list signed for a *different* workspace, so a record copied into another checkout cannot carry its grants there, and a recorded root whose spelling has come to resolve somewhere else (a symlink planted over an approved directory), which is dropped rather than silently redirected. (The key is out of reach of the model's file tools within the roots a session is given, and of a sandboxed shell on macOS. It is reachable three ways, each a consequence of something else stated on this page: a root **you** grant that contains it — a session started in `$HOME`, or `--add-dir ~` — because the floor deliberately does not police your own command line; a sandboxed shell on **Linux**, where Landlock cannot express a read denial, the same gap as Linux credential reads noted above; and any shell on **Windows**, which has no filesystem confinement at all. What the tag buys in all three is that forging a grant means reaching the key, rather than just writing the session file the model can already write.) To add a directory mid-task, run `/add-dir DIR` in the TUI — same validation, applied and persisted on the spot — or restart with `deepcode -c --add-dir DIR`; when the model hits the boundary itself it can ask via `request_write_root`, and approving that prompt is the same grant, applied and persisted the same way.
- **Grants follow the run**: within one `deepcode` run they stay with you — a new conversation started by `/clear` inherits the current grants (the startup banner and transcript always name the effective set).
- **Human decision only**: there is deliberately no config key for this — a grant is the launch flag, the `/add-dir` command typed at the keyboard, or your explicit approval of the model's `request_write_root` request. A malicious repo cannot self-grant through project config, and the request path has no automatic yes: no permission mode approves it (`yolo` included), config auto-allow and session memory are ignored for it, and its prompt deliberately offers no "approve for session".
- Checkpoints cover project files in the primary workspace. Git metadata, generated directories such as `target` and `node_modules`, and extra writable roots are outside their scope. Legacy checkpoints are listed as the start of their turn. Restore reports missing assets or history from older compactions that only saved a summary.
- On Unix, `/restore` creates the workspace root with owner-only access. Its subdirectories receive the default permissions for newly created directories. If your project relies on a custom mode such as `0555` for a read-only directory, reapply it in the restored copy.
- Set `enabled = false` under `[checkpoints]` in your global config to turn off automatic snapshots. Pure chat (`DEEP_CODE_DISABLE_TOOLS=1`) skips them automatically. Previously saved rounds remain available through `/restore`.
- Completed-round checkpoints are kept by default so older rounds stay restorable. To limit disk usage, set a positive `[checkpoints] max_snapshots` in the global config. The oldest workspace snapshots are removed when the limit is exceeded.
- New checkpoints skip `.turbo/cache` directories at any depth. `/checkpoints` shows the logical size of the captured regular files. Copy-on-write snapshots can share underlying disk blocks. Select an older checkpoint and press `s` to measure its size, or Esc to cancel. Older checkpoints remain restorable.
- With default retention on macOS and Linux, consecutive rounds can share one workspace snapshot after Deep Code verifies the files match. Each round still restores its own conversation. A positive `max_snapshots` keeps the configured per-round eviction order.
- Press `V` on a round in `/restore`, or use `/restore view 10`, to read its saved messages and tool records. Use Left and Right to move between entries. This also reads archived rounds in restored conversations.
- **Repeated write-boundary denials stop the turn.** The first denial tells the model it needs `request_write_root` to expand its write access. Three in one turn stop it and show you the same guidance.

### Headless one-shot (`-p`)

```sh
deepcode -p "summarize this repo"                # answer → stdout, all diagnostics → stderr
git diff | deepcode -p "write a commit message"  # stdin is attached as data below the instruction
deepcode -c -p "continue: add the tests"         # resume the latest session, then one shot
deepcode -p "fix this lint" --permission-mode accept_edits
deepcode -p "..." --output-format json           # one {"result","reasoning","cost",...} object
deepcode -p "..." --output-format stream-json    # NDJSON, same envelopes as the serve SSE
```

- **Same approval rules as the CI bot.** Headless runs deny calls that would prompt and write one stderr line per denial. Choose `--permission-mode default|accept_edits|yolo` or grant standing consent through `approval.auto_allow` or `DEEP_CODE_APPROVAL_AUTO_ALLOW`. Policy denials take precedence.
- **No tools at all**: `DEEP_CODE_DISABLE_TOOLS=1` (any non-empty value other than `0`/`false`/`off`/`no`) unmounts every tool — workspace, shell, web, skills and `todo_write` — so the turn is pure chat: the request carries no tool schemas, the model has nothing to call, and `deepcode doctor` reports `tools: enabled=false`. A desktop pet asks its question without handing a model your filesystem.
- **Exit codes**: `0` finished / `1` error / `2` usage / `124` timeout (`--timeout SECS`) / `130` Ctrl-C.
- When spawning a process with only a positional prompt, pass `Stdio::null()` or `stdin=subprocess.DEVNULL` so stdin reaches EOF immediately. Deep Code reads a pipe through EOF and attaches its data under a `--- stdin ---` marker. An open pipe waits up to the headless deadline.
- `--timeout` gives stdin, configuration, session loading, model and tool execution, and output delivery one wall-clock budget. The default is 900 seconds. Startup failures produce a JSON report or a single `print.result` envelope. A blocked output pipe exits with code `124`. A partially written JSON frame is the last frame on that pipe.
- One-shot runs persist a session too: stderr prints the id, and `deepcode -c` picks the thread up interactively any time. If session storage is unavailable at startup, the command exits `1` before sending the prompt to the model. History compacts before reaching the storage limits. If the final save still fails, the report has `status: "error"` and the process exits `1`; the last valid snapshot is retained.

### Driving it from another program

`-p` is a plain command: spawn it, read stdout, branch on `status`. With `--output-format json` stdout is exactly one object, and the table below — not the prose around it — is what a wrapper may rely on.

| field | type | notes |
| --- | --- | --- |
| `status` | string | `finished` / `incomplete` / `cancelled` / `timeout` / `error` — turn lifecycle |
| `task` | object | Session requests, observed edits and command attempts with scope, process status, exit code, later edits and transcript source. Streamed as `task.evidence` before the terminal event when available. |
| `result` | string | the answer; empty unless `status` is `finished` |
| `reasoning` | string | the turn's reasoning text, empty when the model emitted none |
| `error` | string (optional) | present exactly when `status` is not `finished` |
| `session_id` | string (optional) | persist it to continue this thread |
| `denied_approvals` | number | tool calls auto-denied because nobody was there to approve |
| `duration_ms` | number | wall clock for the turn |
| `cost` | object (optional) | `{ usd, cny }` |
| `usage` | object (optional) | token counts |

Use `/handoff` in the terminal or `deepcode session handoff <session_id>` in the same workspace to recover the original requests and tool evidence across compactions. The `baseline.dirty_paths` field lists changes present at session start. Each recorded file write and command points back to its tool call in `session export`. A check records the exact command and directory, process status, exit code, failure excerpt and available log paths. Compare `tree_before` with `current_tree` for ordinary primary Git workspaces. Missing tree IDs mean the source version is unknown. Each `pending_checks[].command_index` identifies a check scope requiring follow-up. Inspect the target of an `unknown_calls` entry before repeating it.

- **Decide by `status`, not by the exit code.** A cancelled turn exits `1`, not `124`: the exit code says how the process ended, `status` says what happened to the turn. The codes are listed in the headless section above.
- **Never use `-c` in a wrapper.** It means "the latest session in *this workspace*", so two calls racing on it adopt each other's thread. Start with `--new` (the default), keep `session_id`, continue with `--resume <id>`.
- **`denied_approvals > 0` is not a bad answer.** A tool was refused because no human was there to approve it, and retrying fails the same way — widen `--permission-mode` or `approval.auto_allow`, or report the refusal.
- `telemetry` also rides along as a diagnostic blob; it is not part of this contract.

To let the agent writing your integration know all of this, paste the block below into the instruction file it reads (`AGENTS.md`, `.cursor/rules`, …):

```text
Calling deep-code headless: spawn `deepcode -p "<instruction>" --timeout 300 --output-format json`
and branch on `.status`. `.result` is the answer; `.error` says why when it is not "finished".
`.denied_approvals > 0` means a tool was refused for want of a human — do not retry, fix the
permission posture. Start with `--new` and keep `.session_id`; never `-c` (workspace-wide latest,
races). With a positional prompt alone, pass a closed stdin. For a pipe, send EOF when all
data has been written. The timeout includes this wait. `deepcode --help` lists the current flags.
```

## Use it in CI (GitHub Actions)

Give any repository a `/deepcode` bot — comment → edit code → open a draft PR → reply in the thread — with one command:

```sh
cd your-repo
deepcode github install          # writes the workflow, sets the secret via your own gh login
deepcode github status           # show what is wired up
```

`--print` previews without writing; `--with-app` also walks you through a GitHub App (below). Commit the file, push, done. No hosted service, nothing for anyone to keep running.

By hand it is just this:

```yaml
on:
  issue_comment: { types: [created] }
jobs:
  deepcode:
    permissions: { contents: write, pull-requests: write, issues: write }
    uses: liwenka1/deep-code/.github/workflows/deepcode-bot.yml@main
    secrets:
      deepseek-api-key: ${{ secrets.DEEPSEEK_API_KEY }}
```

**Optional bot identity.** Without an App the bot works fine, acting as `github-actions[bot]`. Configuring your own GitHub App (`--with-app` walks you through it) buys two things: commits count toward contributors and comments carry a `[bot]` badge; and the bot's pushes trigger your other workflows, which a `GITHUB_TOKEN` push never does — meaning without an App, bot PRs get no CI checks.

Trigger prefix, who may trigger it, language, model and permission tier are all configurable — see the header of [`deepcode-bot.yml`](./.github/workflows/deepcode-bot.yml). The workflow logs the installed CLI version, whose default model applies when neither the caller nor the project selects one. For your own pipeline, use the installation command above and run `deepcode -p --output-format json`.

> **Think before widening who can trigger it.** Only the repository owner can by default (`allowed-associations`). Opening that up hands anyone who can comment the ability to run shell in your CI, next to your secrets. Safety rests on three legs — trusted triggers, the CLI's deny floor, and PRs never auto-merging — and removing one is not carried by the other two.

## Configuration

Config file: `~/.deep-code/config.toml` (see `config.example.toml` in the repo root).
Load order: built-in defaults → global → project `.deep-code/config.toml` → environment variables → CLI flags.

Common keys include `provider.model` (`pro`, `flash`, or a model ID listed by `deepcode doctor`), `provider.reasoning_effort` (`none`, `low`, `high`, or `max`), `cost.currency`, `approval.auto_allow` (exact tool names to pre-approve), and `ui.notifications`. Notifications are on by default and use BEL and OSC 9 desktop notifications where supported. They fire when a long turn or `/compact` finishes, including errors, or when approval is pending. `none` disables thinking.

> Keep the API key in an environment variable or the global config; `api_key` in project-level config is ignored, so it can't leak with the repo.

**Language servers.** `[lsp] enabled` controls post-edit diagnostics. Rust diagnostics are enabled by default. TypeScript/JavaScript diagnostics additionally require `DEEP_CODE_TRUST_TYPESCRIPT_LSP=1` (`true`/`on` also work) before launch: the language server may execute workspace TypeScript/plugin code outside the shell sandbox. Enable this only when you trust both the repository and the server/Node found through PATH. Project config and permission modes, including yolo, cannot grant this trust; without it edits still work and a warning explains why TS/JS diagnostics were skipped. See [SECURITY.md](./SECURITY.md) for the execution boundary and [TESTING.md](./TESTING.md) for the separate real-service canary.

**Web tools.** `web_search` and `fetch_url` are served by DeepSeek's Search & Fetch API when `provider.base_url` points at `api.deepseek.com` (the default) and a key is configured: search queries and fetched URLs go to DeepSeek — the same party that already receives your prompts — and `fetch_url` returns the page as Markdown, in chunks (`offset`) for long pages. The fetch itself, including any redirect it follows, happens on DeepSeek's network, so a hostname is resolved there; a literal private address, a URL with embedded credentials, and a host that resolves to a private address *here* are refused before anything is sent (a name from behind your firewall is not handed to a third party). A host this machine cannot resolve is left to the service — behind an egress proxy with no direct DNS that is the only answer that works. On any other endpoint `web_search` is unavailable (its description and its result both say so) and `fetch_url` fetches directly from this machine behind the SSRF guard, resolving the host, refusing anything that is not a public address, and pinning each redirect hop, with HTML reduced to text. Both prompt for approval like any other network call. `DEEP_CODE_DISABLE_WEB`: set to `1`/`true`/`on` to unmount them for offline or audited environments. `/status` shows `web=on (<backend>)|off`; `deepcode doctor` reports the same.

**Tools.** That switch is env-only for the same reason `DEEP_CODE_DISABLE_WEB` is: "no tools" is a property of how this one process was started, not of the workspace it was pointed at. `agent` is unmounted with the rest, and the prompt follows the registry — with no tool to call, the discipline blocks, the skills index and the workspace summary are left out rather than describing capabilities the session does not have. While it is off, `deepcode doctor`'s `skills` and `web` lines say those are not mounted either.

On macOS / Linux, shell/job commands run inside the OS sandbox with **no network by default** (see [Highlights](#highlights) for details). `[sandbox] network = prompt|always|never` tunes this, project config can only tighten. **On Windows there is no sandbox confinement** — the no-network and write-confinement guarantees do not apply (`network` is a no-op); declared network still routes to approval and the deny floor still applies. Run `deepcode doctor` for the ground truth on your machine.

## Project instructions (AGENTS.md)

Put what the model should know about a repository — build and test commands, conventions, layout, pitfalls — in an `AGENTS.md` at the workspace root. It is injected into the system prompt right after the assistant's identity line, for the main session and for every sub-agent it dispatches. A personal `~/.deep-code/AGENTS.md` is read first, for conventions that follow you across repositories.

- **Read once per conversation**: at startup, on `/clear`, and on resume. An edit takes effect in the next conversation, never mid-way — the prompt is a persisted record entry and the head of the provider's cached prefix.
- **Capped at 24,000 characters** across both files; past that the rest is dropped, with a note in the prompt and a launch warning. Aim for under 200 lines — adherence drops as the file grows.
- `/init` asks the model to draft one (or improve the one you have) after investigating the repository; the write goes through the normal approval gate. The welcome card shows which files were loaded and how many lines; `/context` shows the prompt itself.
- A `## Compact Instructions` section (`## 压缩说明` works too, at any heading level) is also handed to the compaction summarizer on every compaction — `/compact` or automatic, sub-agents included: what this project must never lose when history is folded — the unpushed commit list, the failing test names, decisions the user vetoed. It is the standing counterpart of a one-off `/compact <focus>`.
- **Instructions are context, not permission.** Nothing in `AGENTS.md` reaches the execution policy, the approval gate or the sandbox — a repository can tell the model how to work here, and cannot widen what it may do. A workspace `AGENTS.md` that is a symbolic link is refused (a checkout could point it at a private key, and the target would go to the provider on the first request). Only the primary workspace is read, not `--add-dir` roots.

## Extending (skills + shell)

deep-code **does not ship MCP**. It already has a shell, so the way to add a capability is **a script/command + a `SKILL.md`**: a one-line summary lives in the system prompt, the model reads the SKILL.md body on demand, then calls your script through the `shell` tool.

- **Discovery**: drop a `SKILL.md` with `name`/`description` frontmatter into a skills directory — `<workspace>/skills/<name>/` for skills that ship with the repository, or `~/.deep-code/skills/<name>/` for your own (a `<workspace>/.deep-code/skills/` tree is read too, but deep-code's own `.gitignore` there keeps it out of git). Skills are discovered at launch, `/clear` and resume; the one-line summary is always in the prompt, the body only enters context when asked for.
- **Reading**: the model fetches a skill's full instructions with the `skill` tool, by name — including skills under `~/.deep-code`, which no file tool and no sandboxed shell can reach. The file is re-read on each call, but refused if it no longer resolves to where it did at discovery (a manifest swapped for a symlink after launch is not instructions).
- **Running one yourself**: `/skill <name> [arguments]` sends the skill's instructions as your own prompt; `$ARGUMENTS` in the body is replaced by what you typed after the name (appended when there is no placeholder). Bare `/skill` lists what was discovered, and the completion menu offers the names after `/skill `.
- **Execution**: a capability is just a normal command (`psql`, `curl`, your own script, …) run through the `shell` tool — subject to the same approval gate and execution policy as everything else. This repository ships three of its own under [`skills/`](./skills): `preflight`, `release` and `review`.
- **Why no MCP**: for an agent that has a shell, the shell *is* the universal tool protocol. A few dozen tokens of SKILL.md summary loaded on demand beats keeping a full tool schema resident in every request. Pipe (`| head`, …) to trim results so only the relevant slice enters context. If you need an existing MCP-ecosystem server, use a host that speaks MCP — deep-code stays lean.

## Eval (SWE-bench)

Built-in SWE-bench rollout driver: pulls the official dataset, drives the agent through each task to produce patches, and writes an official-format `predictions.json`. **No local scoring** — a produced patch ≠ resolved; the real resolved rate comes from the official evaluation (sb-cli in the cloud, no local Docker).

```sh
# Requires a configured DeepSeek API key (errors out instead of dry-running)
deepcode eval --sample 2 --out eval-smoke  # shakedown: 2 tasks from the dev split
deepcode eval --out eval-dev              # full dev split (23 tasks, a few cents)
deepcode eval --split test --parallel 4 --timeout 900 --out eval-test  # full test split (300 tasks)
deepcode eval --sample 2 --out eval-smoke --resume    # resume the same 2-task run
```

After each completed task, eval saves `checkpoint.json`, `predictions.json` (official format), and `report.json` in `eval-out/` or the directory specified by `--out`. The report includes each task’s time, cost, effective model, and reasoning effort. Use the same options and `--out` with `--resume` to skip every saved result, including empty patches, timeouts, and errors. Resume validates the selected tasks and effective configuration. You can change the API key, which stays out of the checkpoint, as well as concurrency and report format. A fresh run refuses to overwrite an existing checkpoint or report. See the [eval guide](./crates/deep-code-eval/README.md) for recovery details.

Official scoring:

```sh
pip install sb-cli
sb-cli gen-api-key you@example.com   # one-time; after email verification export SWEBENCH_API_KEY=...
sb-cli submit swe-bench_lite dev --predictions_path eval-out/predictions.json --run_id my-run
```

Network note: the dataset comes from the HuggingFace datasets-server; some networks need `HTTPS_PROXY=http://127.0.0.1:<port>` or `DEEP_CODE_HF_BASE` pointed at a mirror. Parameter details in `crates/deep-code-eval/README.md`.

## Build from source

```sh
git clone https://github.com/liwenka1/deep-code
cd deep-code
cargo build --release -p deep-code-tui
# artifact: target/release/deep-code
```

## License

MIT
