"""Local scripted DeepSeek responses for the inventory scenario."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import time

from inventory_task import PATCHES, STEER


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


@contextmanager
def scripted_model(*, interactive=False, control=False):
    with ThreadingHTTPServer(("127.0.0.1", 0), DemoModel) as server:
        server.steps = {"first": 0, "fix": 0, "hold": 0}
        server.folds = 0
        server.control = control
        server.interactive = interactive
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()
