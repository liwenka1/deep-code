import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from compare_inventory import binary_digest, capture_changes, read_turn, run_trial, update_report
from inventory_task import create


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name).resolve()

    def test_each_planned_pair_has_exactly_one_outcome(self):
        report = {"runs": 6, "trials": {}}
        pairs = [("pass", "pass"), ("fail", "pass"), ("pass", "fail"),
                 ("fail", "fail"), ("unscored", "pass")]
        for run, (old, new) in enumerate(pairs, 1):
            for label, status in [("baseline", old), ("candidate", new)]:
                report["trials"][f"{run}-{label}"] = {"status": status, "initial_tree": "same"}
        self.assertEqual(update_report(self.directory, report), 2)
        self.assertEqual(report["counts"], dict(both_pass=1, candidate_only=1, baseline_only=1,
                                                both_fail=1, unscored=1, pending=1))
        report["runs"] = 3
        self.assertEqual(update_report(self.directory, report), 1)
        report["runs"] = 2
        self.assertEqual(update_report(self.directory, report), 0)
        report["trials"]["1-candidate"]["initial_tree"] = "different"
        self.assertEqual(update_report(self.directory, report), 2)

    def test_terminal_report_and_cost_must_be_observed(self):
        path = self.directory / "events.ndjson"
        event = {"item": {"kind": "tool.started", "payload": {}}}
        terminal = {"item": {"kind": "print.result", "payload": {"status": "finished", "cost": {"cny": 0}}}}
        def write(*events):
            path.write_text("".join(json.dumps(e) + "\n" for e in events))
        write(event)
        with self.assertRaisesRegex(ValueError, "missing print.result"):
            read_turn(path)
        write(event, terminal, terminal)
        with self.assertRaisesRegex(ValueError, "duplicate print.result"):
            read_turn(path)
        write(event, terminal)
        self.assertEqual(read_turn(path)["tool_calls"], 1)
        self.assertIsNone(read_turn(path)["cost_cny"])
        terminal["item"]["payload"].update(cost={"cny": 0.12}, usage={"prompt_tokens": 100})
        write(event, terminal)
        self.assertEqual(read_turn(path)["cost_cny"], 0.12)

    def test_a_test_exit_observed_before_a_later_edit_is_stale(self):
        result = {"tool_name": "shell", "details": {"command": "npm test", "exit_code": 1, "tree_before": "old"}}
        events = [("tool.finished", {"result": result}),
                  ("print.result", {"status": "finished", "task": {"current_tree": "new"}})]
        path = self.directory / "events.ndjson"
        path.write_text("".join(json.dumps({"item": {"kind": k, "payload": v}}) + "\n" for k, v in events))
        turn = read_turn(path)
        self.assertEqual(turn["test_exits"], [1])
        self.assertIs(turn["test_on_final_tree"], False)

    def test_provider_error_is_unscored_and_step_budget_exhaustion_fails(self):
        binary = Path(sys.executable)
        digest = binary_digest(binary)
        for kind, message, expected in [("execution", "HTTP 429", "unscored"),
                                        ("step_limit", "step budget exhausted", "fail")]:
            turn = {"status": "error", "error": message, "failure_kind": kind,
                    "tool_calls": 1, "cost_cny": None}
            with self.subTest(kind=kind), patch("compare_inventory.run_turn", return_value=turn):
                trial = run_trial(binary, digest, self.directory / kind, 5, offline=True)
                self.assertEqual(trial["status"], expected)
                self.assertEqual(trial["reason"], message)
                self.assertIsNone(trial["cost_cny"])

    def test_patch_includes_new_files_and_only_changes_since_the_dirty_start(self):
        root = self.directory / "inventory"
        create(root)
        tree = capture_changes(self.directory, root)
        (root / "new.mjs").write_text("export const changed = true;\n")
        (root / ".deep-code").mkdir()
        (root / ".deep-code/session.txt").write_text("private transcript")
        (root / ".gitignore").write_text("")
        capture_changes(self.directory, root, tree)
        patch = (self.directory / "changes.patch").read_text()
        self.assertIn("diff --git a/new.mjs b/new.mjs", patch)
        self.assertNotIn("a/src/receipt.mjs", patch)
        self.assertNotIn("private transcript", patch)
        self.assertEqual(subprocess.check_output(["git", "diff", "--cached"], cwd=root), b"")
