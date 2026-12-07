# deepcode

AI coding assistant in your terminal — powered by DeepSeek.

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

Use the same command to update.

The `postinstall` step downloads the prebuilt binary for your platform from
[GitHub Releases](https://github.com/liwenka1/deep-code/releases) and verifies
its SHA-256 checksum. Then run:

```sh
deepcode
```

## Use it from your code

`deepcode -p "<instruction>"` runs one full turn without a terminal and prints the answer on
stdout — everything diagnostic goes to stderr, so it pipes cleanly. `--output-format json` turns
stdout into exactly one object to branch on:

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

- **Decide by `status`, not the exit code**: a cancelled turn exits `1`, not `124`.
- **Never use `-c` in a wrapper** — it means "the latest session in this workspace" and races.
  Start with `--new` (the default), keep `session_id`, continue with `--resume <id>`.
- **`denied_approvals > 0` is not a bad answer**: a tool was refused because no human was there
  to approve it, and a retry fails the same way.
- Pass a closed stdin when spawning with a positional prompt alone. Piped input, startup,
  turn execution, and output delivery all share the `--timeout` budget.
- **Headless runs have a finite default**: omitting `--timeout` uses a 900-second wall-clock
  ceiling, so an unattended wrapper cannot run forever by accident.

Exit codes: `0` finished / `1` error / `2` usage / `124` timeout / `130` Ctrl-C.

Full contract, flags and approval posture: [README](https://github.com/liwenka1/deep-code#driving-it-from-another-program)
(`deepcode --help` lists the flags for the exact version you installed).

## Supported platforms

| OS | Arch |
|----|------|
| macOS | arm64, x64 |
| Linux | arm64, x64 |
| Windows | x64 (arm64 via x64 emulation) |

## Notes

- The prebuilt binary runs directly without Node.js.
- If your network blocks GitHub, grab a binary from the
  [releases page](https://github.com/liwenka1/deep-code/releases) manually, or
  build from source: clone `liwenka1/deep-code` and run
  `cargo build --release -p deep-code-tui`.

## License

MIT
