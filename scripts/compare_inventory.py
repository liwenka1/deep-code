"""Compare two local Deep Code binaries on the same two-turn inventory migration."""
import argparse
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from inventory_model import scripted_model
from inventory_task import PROMPT, STEER, TEST_NAMES, create, grade_workspace


MODEL = "deepseek-flash"
EFFORT = "high"
DEEPSEEK_ENDPOINT = "https://api.deepseek.com/beta"
STEPS_PER_TURN = 24
WORKTREE_CHECK = "test ran on the final worktree of this turn"
GRADER_FLAGS = ["--permission", "--allow-fs-read=.", "--test-isolation=none"]
ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BINARY = ROOT / "target/debug" / ("deep-code.exe" if os.name == "nt" else "deep-code")


def write_json(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    tmp.replace(path)


def read_turn(path):
    """Use the CLI's terminal report and actual tool results from this turn only."""
    report = None
    tool_calls = 0
    test_exits = []
    last_test_tree = None
    failure_kind = None
    with path.open(encoding="utf-8") as events:
        for line in events:
            item = json.loads(line)["item"]
            kind, data = item["kind"], item["payload"]
            if kind == "tool.started":
                tool_calls += 1
            elif kind == "tool.finished":
                result = data["result"]
                if result.get("tool_name") in ("shell", "job"):
                    details = result.get("details") or {}
                    stream = details.get("stdout")
                    output = (stream.get("text") or "") if isinstance(stream, dict) else str(stream or "")
                    command = (details.get("command") or "").split()
                    if command in (["npm", "test"], ["npm", "run", "test"]) or all(
                        name in output for name in TEST_NAMES
                    ):
                        if details.get("exit_code") is not None:
                            test_exits.append(details["exit_code"])
                            last_test_tree = details.get("tree_before")
            elif kind == "error":
                failure_kind = data.get("kind")
            elif kind == "print.result":
                if report is not None:
                    raise ValueError("duplicate print.result")
                report = data
    if report is None:
        raise ValueError("missing print.result")
    telemetry = report.get("telemetry") or {}
    final_tree = (report.get("task") or {}).get("current_tree")
    test_on_final_tree = None
    if all(isinstance(tree, str) and tree.strip() for tree in (last_test_tree, final_tree)):
        test_on_final_tree = last_test_tree == final_tree
    return {
        "status": report["status"], "error": report.get("error"), "failure_kind": failure_kind,
        "session_id": report.get("session_id"), "tool_calls": tool_calls, "test_exits": test_exits,
        "test_on_final_tree": test_on_final_tree,
        "model": telemetry.get("effective_model"), "reasoning_effort": telemetry.get("reasoning_effort"),
        "cost_cny": (report.get("cost") or {}).get("cny") if report.get("usage") else None,
    }


def run_turn(binary, workspace, env, directory, number, session_id, timeout):
    args = [binary]
    if session_id:
        args.extend(["--resume", session_id])
    args.extend(["-p", (PROMPT, STEER)[number - 1], "--output-format", "stream-json",
                 "--timeout", str(timeout)])
    events = directory / f"turn-{number}.ndjson"
    with events.open("wb") as out, (directory / f"turn-{number}.stderr").open("wb") as err:
        process = subprocess.run(args, cwd=workspace, env=env, stdin=subprocess.DEVNULL,
                                 stdout=out, stderr=err, timeout=timeout + 30)
    turn = read_turn(events)
    turn["cli_exit_code"] = process.returncode
    return turn


def trial_environment(home, server):
    config = home / ".deep-code" / "config.toml"
    config.parent.mkdir(parents=True)
    temporary = home.parent / "tmp"
    temporary.mkdir()
    endpoint = f"http://127.0.0.1:{server.server_port}" if server else DEEPSEEK_ENDPOINT
    config.write_text(f'[provider]\nbase_url="{endpoint}"\n'
                      '[approval]\ndefault_mode="accept_edits"\nauto_allow=["shell","job"]\n'
                      f'[sandbox]\nnetwork="never"\n[budget]\nturn_steps={STEPS_PER_TURN}\n')
    keys = ["PATH", "SystemRoot", "ComSpec", "PATHEXT", "LANG"]
    if not server:
        keys.extend(("SSL_CERT_FILE", "SSL_CERT_DIR", "HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY",
                     "https_proxy", "http_proxy", "all_proxy", "no_proxy"))
    env = {k: os.environ[k] for k in keys if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(temporary),
               TMP=str(temporary), TEMP=str(temporary), DEEP_CODE_MODEL=MODEL,
               DEEP_CODE_REASONING_EFFORT=EFFORT, DEEP_CODE_DISABLE_WEB="1",
               DEEPSEEK_API_KEY="local-only" if server else os.environ["DEEPSEEK_API_KEY"])
    return env


def capture_changes(directory, workspace, initial_tree=None):
    # Keep the grader's index, configuration and objects outside the agent's repository.
    git_dir = directory / "grader.git"
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot") if k in os.environ}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_DEFAULT_HASH="sha1")
    if initial_tree is None:
        subprocess.run(["git", "init", "--bare", "--quiet", "--template=", str(git_dir)], env=env, check=True)

    def git(*args, stdout=subprocess.DEVNULL):
        return subprocess.run(["git", "--git-dir", str(git_dir), "--work-tree", str(workspace),
                               "-c", "core.autocrlf=false", *args],
                              cwd=workspace, env=env, stdout=stdout, check=True)

    git("add", "-A", "--", ".", ":(exclude,glob)**/.deep-code/**")
    if initial_tree is None:
        return git("write-tree", stdout=subprocess.PIPE).stdout.decode().strip()
    with (directory / "changes.patch").open("wb") as patch:
        git("diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv", initial_tree, stdout=patch)


def score_trial_checks(trial):
    """Combine the completed checks and preserve any runtime or artifact failure."""
    failed = []
    unverified = []
    for number, turn in enumerate(trial["turns"], 1):
        checks = turn.get("checks")
        if checks is None:
            continue
        # Older reports omitted this check when either fingerprint was missing.
        checks.setdefault(WORKTREE_CHECK, turn.get("test_on_final_tree"))
        for name, passed in checks.items():
            if passed is False:
                failed.append(f"turn {number}: {name}")
            elif passed is None:
                unverified.append(f"turn {number}: {name}")
    trial["failed_checks"] = failed
    trial["unverified_checks"] = unverified
    if trial["status"] in ("finished", "pass"):
        if failed:
            trial["status"] = "fail"
        elif unverified:
            trial["status"] = "unscored"
            trial["reason"] = "insufficient evidence for " + ", ".join(unverified)
        else:
            trial["status"] = "pass"


def run_trial(binary, expected_digest, directory, timeout, offline):
    workspace = directory / "inventory"
    trial = {"status": "unscored", "turns": [], "directory": directory.name}
    started = time.monotonic()
    initial_tree = None
    try:
        trial["base_commit"] = create(workspace)
        if binary_digest(binary) != expected_digest:
            raise ValueError("executable has changed since the comparison started")
        initial_tree = capture_changes(directory, workspace)
        trial["initial_tree"] = initial_tree
        session = None
        service = scripted_model() if offline else nullcontext()
        with service as server:
            env = trial_environment(directory / "home", server)
            for number in (1, 2):
                turn = run_turn(binary, workspace, env, directory, number, session, timeout)
                trial["turns"].append(turn)
                if turn["status"] != "finished":
                    trial["reason"] = turn["error"] or turn["status"]
                    if turn["status"] in ("incomplete", "timeout") or turn["failure_kind"] == "step_limit":
                        trial["status"] = "fail"
                    break
                if turn["cli_exit_code"] or not turn["session_id"]:
                    raise ValueError("finished turn lacks a successful exit or a session ID")
                if (turn["model"], turn["reasoning_effort"]) != (MODEL, EFFORT):
                    raise ValueError(f"unexpected model settings: {turn['model']}, {turn['reasoning_effort']}")
                first = number == 1
                checks, output = grade_workspace(workspace, first_batch=first, node_options=GRADER_FLAGS)
                checks["observed test exit"] = turn["test_exits"][-1:] == [1 if first else 0]
                if not first:
                    checks["resumed the original session"] = turn["session_id"] == session
                session = turn["session_id"]
                turn["checks"] = checks
                (directory / f"turn-{number}.tap").write_text(output, encoding="utf-8")
            else:
                trial["status"] = "finished"
        if binary_digest(binary) != expected_digest:
            raise ValueError("executable changed during this trial")
    except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError) as error:
        trial["status"] = "unscored"
        trial["reason"] = str(error)
    if initial_tree:
        try:
            capture_changes(directory, workspace, initial_tree)
        except (OSError, subprocess.SubprocessError) as error:
            trial["patch_error"] = str(error)
            trial["status"] = "unscored"
    trial["elapsed_seconds"] = round(time.monotonic() - started, 2)
    turns = trial["turns"]
    trial["tool_calls"] = sum(t["tool_calls"] for t in turns) if trial["status"] != "unscored" else None
    trial["cost_cny"] = None
    if trial["status"] != "unscored" and turns and all(t["cost_cny"] is not None for t in turns):
        trial["cost_cny"] = sum(t["cost_cny"] for t in turns)
    score_trial_checks(trial)
    write_json(directory / "result.json", trial)
    return trial


def binary_digest(path):
    with path.open("rb") as binary:
        digest = hashlib.sha256()
        for block in iter(lambda: binary.read(1024 * 1024), b""):
            digest.update(block)
        return digest.hexdigest()


def update_report(directory, report):
    for trial in report["trials"].values():
        if trial.get("turns") and "unverified_checks" not in trial:
            score_trial_checks(trial)
    outcomes = {("pass", "pass"): "both_pass", ("fail", "pass"): "candidate_only",
                ("pass", "fail"): "baseline_only", ("fail", "fail"): "both_fail"}
    counts = dict.fromkeys([*outcomes.values(), "unscored", "pending"], 0)
    pairs = []
    for run in range(1, report["runs"] + 1):
        old = report["trials"].get(f"{run}-baseline")
        new = report["trials"].get(f"{run}-candidate")
        pair = {"run": run}
        if old is None or new is None:
            outcome = "pending"
        elif "unscored" in (old["status"], new["status"]):
            outcome = "unscored"
            pair["reason"] = " | ".join(
                f"{label} ({trial.get('reason') or trial.get('patch_error') or 'insufficient evidence'})"
                for label, trial in (("baseline", old), ("candidate", new)) if trial["status"] == "unscored"
            )
        elif not old.get("initial_tree") or old["initial_tree"] != new.get("initial_tree"):
            outcome = "unscored"
            pair["reason"] = "initial worktrees differ or could not be verified"
        else:
            outcome = outcomes.get((old["status"], new["status"]), "unscored")
        counts[outcome] += 1
        pair["outcome"] = outcome
        pairs.append(pair)
    report.update(pairs=pairs, counts=counts)
    write_json(directory / "report.json", report)
    if counts["unscored"] or counts["pending"]:
        return 2
    return int(bool(counts["baseline_only"] or counts["both_fail"]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path, help="baseline native executable")
    parser.add_argument("--candidate", type=Path, default=DEFAULT_BINARY)
    parser.add_argument("--runs", type=int, default=1, help="paired repetitions (default 1)")
    parser.add_argument("--timeout", type=int, default=180, help="seconds per turn (default 180)")
    parser.add_argument("--out", type=Path, help="new output directory (default: a temporary directory)")
    parser.add_argument("--offline", action="store_true", help="exercise the comparison with scripted responses")
    args = parser.parse_args()
    if args.runs < 1 or args.timeout < 1:
        parser.error("--runs and --timeout must be positive")
    if not args.offline and not os.environ.get("DEEPSEEK_API_KEY", "").strip():
        parser.error("set DEEPSEEK_API_KEY for a live comparison, or use --offline")
    binaries = {"baseline": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    for path in binaries.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"executable not available: {path}")
    if not all(shutil.which(tool) for tool in ("node", "npm", "git")):
        parser.error("the comparison requires Node.js, npm and Git")
    if subprocess.run(["node", *GRADER_FLAGS, "-e", ""], capture_output=True).returncode:
        parser.error("the independent grader needs Node.js with --permission and --test-isolation=none (use Node 24)")
    if args.out:
        directory = args.out.resolve()
        try:
            directory.mkdir(parents=True, mode=0o700, exist_ok=False)
        except OSError as error:
            parser.error(str(error))
    else:
        directory = Path(tempfile.mkdtemp(prefix="deepcode-inventory-compare-")).resolve()
    report = {"mode": "offline" if args.offline else "live", "model": MODEL, "reasoning_effort": EFFORT,
              "runs": args.runs, "seconds_per_turn": args.timeout, "steps_per_turn": STEPS_PER_TURN,
              "binaries": {k: {"path": str(v), "sha256": binary_digest(v)} for k, v in binaries.items()},
              "trials": {}}
    print(f"{report['mode']} · {directory}", flush=True)
    exit_code = update_report(directory, report)
    for run in range(1, args.runs + 1):
        for label in (("baseline", "candidate") if run % 2 else ("candidate", "baseline")):
            trial = run_trial(binaries[label], report["binaries"][label]["sha256"],
                              directory / f"{run}-{label}", args.timeout, args.offline)
            report["trials"][f"{run}-{label}"] = trial
            exit_code = update_report(directory, report)
            detail = trial.get("reason") or trial.get("patch_error") or ", ".join(trial["failed_checks"])
            cost = f"¥{trial['cost_cny']:.4f}" if trial["cost_cny"] is not None else "—"
            calls = trial["tool_calls"] if trial["tool_calls"] is not None else "—"
            print(f"{run} {label}  {trial['status']}  {trial['elapsed_seconds']}s  "
                  f"{calls} tools  {cost}  {detail}".rstrip(), flush=True)
    print("  ".join(f"{name}={count}" for name, count in report["counts"].items()))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
