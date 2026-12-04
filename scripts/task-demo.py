"""Replay a coding handoff through the installed CLI, sandbox and session store."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import os
import subprocess
import tempfile
import threading
import time

from inventory_task import PATCHES, PROMPT, STEER, create, grade_workspace

HOLD = "Keep the receipt labels and my local comment. Inspect the failed assertion and stop before editing."


def patch(path):
    old, new = PATCHES[path]
    return "apply_patch", {"path": path, "old": old, "new": new}


class DemoModel(BaseHTTPRequestHandler):
    """Fixed tool choices; all reads, edits, tests and persistence belong to Deep Code."""
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = body["messages"]
        if self.server.control:
            if messages[-1]["role"] == "user":
                delta = {"tool_calls": [{"index": 0, "id": "check", "type": "function",
                         "function": {"name": "shell", "arguments": json.dumps({"command": "npm test"})}}]}
                reason = "tool_calls"
            else:
                delta, reason = {"content": "Done"}, "stop"
        elif "Session handover" in messages[0]["content"]:
            # Deliberately omit evidence. The runtime can still recover the originals.
            delta, reason = {"content": "Inventory migration in progress. Consult the recorded tools."}, "stop"
            self.server.folds += 1
        else:
            users = [m["content"] for m in messages if m["role"] == "user"]
            prompt = users[-1] if users else ""
            phase = "fix" if prompt == STEER or "继续" in prompt else "first"
            hold = prompt == HOLD or "保留标签" in prompt
            first = [
                ("grep_files", {"pattern": "catalog[.]mjs|function lookup", "context_lines": 4}),
                ("read_file", {"path": "spec/stock.test.mjs"}),
                patch("src/catalog.mjs"), patch("src/cli.mjs"),
                ("shell", {"command": "npm test"}),
            ]
            fixes = [
                ("read_file", {"path": "src/receipt.mjs"}),
                patch("src/receipt.mjs"), ("shell", {"command": "npm test"}),
            ]
            if hold and self.server.steps["first"] >= len(first):
                phase = "hold"
            steps = {"first": first, "fix": fixes, "hold": [
                ("grep_files", {"path": "spec", "pattern": "receipt keeps its labels"}),
                ("read_file", {"path": "src/receipt.mjs"}),
            ]}[phase]
            step = self.server.steps[phase]
            if step < len(steps):
                name, args = steps[step]
                self.server.steps[phase] += 1
                delta = {"tool_calls": [{"index": 0, "id": f"{phase}-{step}", "type": "function",
                          "function": {"name": name, "arguments": json.dumps(args)}}]}
                reason = "tool_calls"
                if self.server.interactive:
                    time.sleep(0.7)
            else:
                delta, reason = {"content": "Done"}, "stop"
        frame = json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]})
        payload = f"data: {frame}\n\ndata: [DONE]\n\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


def demo(binary, replay, control, require_task):
    lab = Path(tempfile.mkdtemp(prefix="deepcode-task-demo-")).resolve()
    root, profile = lab / "inventory", lab / "home"
    create(root)
    print(f"演示工作区  {root}", flush=True)
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("DEEP_CODE_", "DEEPSEEK_"))}
    env.update(HOME=str(profile), USERPROFILE=str(profile),
               DEEPSEEK_API_KEY="local-demo-only", DEEP_CODE_MODEL="deepseek-flash")
    server = ThreadingHTTPServer(("127.0.0.1", 0), DemoModel)
    server.steps = {"first": 0, "fix": 0, "hold": 0}
    server.folds = 0
    server.control = control
    server.interactive = not (replay or control)
    config = profile / ".deep-code/config.toml"
    config.parent.mkdir(parents=True)
    config.write_text(f'[provider]\nbase_url="http://127.0.0.1:{server.server_port}"\n'
                      '[approval]\ndefault_mode="accept_edits"\nauto_allow=["shell","job"]\n'
                      '[sandbox]\nnetwork="never"\n[context]\ncompaction_threshold=1600\n[ui]\nlanguage="zh"\n')
    threading.Thread(target=server.serve_forever, daemon=True).start()

    def run(*args, capture=False):
        return subprocess.run([str(binary), *args], cwd=root, env=env, check=True, text=True,
                              stdout=subprocess.PIPE if capture else None,
                              stdin=subprocess.DEVNULL if capture else None)

    try:
        if control:
            for label, expected in [("red", 1), ("green", 0)]:
                if label == "green":
                    for name, (old, new) in PATCHES.items():
                        path = root / name
                        path.write_text(path.read_text().replace(old, new))
                raw = run("-p", "Run npm test and report the result.", "--output-format",
                          "stream-json", "--timeout", "45", capture=True).stdout
                (lab / f"{label}.ndjson").write_text(raw)
                items = [json.loads(line)["item"] for line in raw.splitlines()]
                receipt = next(i["payload"]["result"]["details"] for i in items
                               if i["kind"] == "tool.finished")
                report = next(i["payload"] for i in items if i["kind"] == "print.result")
                assert receipt["exit_code"] == expected
                assert report["status"] == "finished" and report["result"] == "Done"
                if require_task or "task" in report:
                    assert report["task"]["commands"][-1]["exit_code"] == expected
                print(f"{label}  {report['status']}  {report['result']}  工具退出码 {expected}  "
                      f"最终报告含 task={('task' in report)}")
            print(f"完整事件  {lab}")
            return
        if replay:
            session_id = None
            for index, prompt in enumerate([PROMPT, HOLD, STEER]):
                args = ["--resume", session_id] if session_id else []
                result = json.loads(run(*args, "-p", prompt, "--output-format", "json",
                                        "--timeout", "45", capture=True).stdout)
                (lab / f"round-{index+1}.json").write_text(json.dumps(result, indent=2))
                print(f"第 {index+1} 轮  {result['status']}  {result['result']}")
                assert result["status"] == "finished"
                session_id = result["session_id"]
                if index == 0:
                    verify_workspace(root, first_batch=True)
            if not server.folds:
                raise RuntimeError("Expected an actual context compaction")
        else:
            print("第一次打开后输入「第一批先让 catalog.lookup 区分零值和缺货，改接口和 CLI 后跑 npm test」。\n"
                  "可以在工具运行时输入「保留标签和我的注释，先交接」。\n"
                  "看到 npm test 退出 1 后，输入 /handoff 查看记录，再连续按两次 Ctrl+C 退出。\n"
                  "脚本会重开原会话。输入「继续修正 receipt 并重跑 npm test」，再用 /handoff 查看复验结果。\n"
                  "再次按两次 Ctrl+C 退出后会输出同一会话的机器记录。", flush=True)
            run()
            run("-c")
            listing = run("session", "list", capture=True).stdout
            session_id = next(line.split("\t")[0] for line in listing.splitlines() if "\t" in line)
        report = json.loads(run("session", "handoff", session_id, capture=True).stdout)
        (lab / "handoff.json").write_text(json.dumps(report, ensure_ascii=False, indent=2))
        print(f"起点已有改动  {report['baseline']['dirty_paths']}")
        for cmd in report["commands"]:
            if cmd["check"]:
                print(f"{cmd['cwd']}  {cmd['command']}  exit {cmd['exit_code']}  tree {cmd.get('tree_before')}")
                if cmd["diagnostic"]:
                    print(cmd["diagnostic"])
        print(f"交接 JSON  {lab/'handoff.json'}\n实际压缩次数  {server.folds}")
        if replay:
            checks = [c for c in report["commands"] if c["check"]]
            assert [c["exit_code"] for c in checks] == [1, 0]
            assert checks[0]["later_edit"] and checks[0]["tree_before"] != checks[1]["tree_before"]
            assert checks[1]["tree_before"] == report["current_tree"] and not checks[1]["later_edit"]
            assert not report["pending_checks"] and not report["unknown_calls"]
            assert report["baseline"]["dirty_paths"] == ["src/receipt.mjs"]
            assert [e["path"] for e in report["edits"]] == list(PATCHES)
            assert report["requests"] == [PROMPT, HOLD, STEER]
            verify_workspace(root)
    finally:
        server.shutdown()
        server.server_close()


def verify_workspace(root, *, first_batch=False):
    checks, output = grade_workspace(root, first_batch=first_batch)
    failed = [name for name, passed in checks.items() if not passed]
    if failed:
        raise RuntimeError(f"Inventory acceptance failed: {', '.join(failed)}\n{output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    default_binary = Path(__file__).resolve().parents[1] / "target/debug/deep-code"
    parser.add_argument("--binary", type=Path, default=default_binary)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--replay", action="store_true", help="run the fixed scenario and assert the independent acceptance checks")
    group.add_argument("--control", action="store_true", help="compare pass/fail receipts when the model always answers Done, including with an older --binary")
    group.add_argument("--fixture", type=Path, help="create only the fixture for a real DeepSeek run")
    args = parser.parse_args()
    if args.fixture:
        create(args.fixture)
        print(PROMPT, STEER, sep="\n\n")
    else:
        binary = args.binary.resolve()
        demo(binary, args.replay, args.control, require_task=binary == default_binary.resolve())
