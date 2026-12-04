import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from compare_inventory import binary_digest, capture_changes, read_turn, run_trial, update_report
from inventory_task import LOCAL, PATCHES, create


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

    def test_worktree_check_needs_both_fingerprints(self):
        path = self.directory / "events.ndjson"
        for before, final, expected in [("old", "old", True), ("old", "new", False),
                                        (None, "new", None), ("old", None, None), (None, None, None),
                                        (" ", " ", None), (1, True, None)]:
            with self.subTest(before=before, final=final):
                details = {"command": "npm test", "exit_code": 1}
                terminal = {"status": "finished"}
                if before is not None:
                    details["tree_before"] = before
                if final is not None:
                    terminal["task"] = {"current_tree": final}
                result = {"tool_name": "shell", "details": details}
                events = [("tool.finished", {"result": result}), ("print.result", terminal)]
                path.write_text("".join(json.dumps({"item": {"kind": k, "payload": v}}) + "\n" for k, v in events))
                turn = read_turn(path)
                self.assertEqual(turn["test_exits"], [1])
                self.assertIs(turn["test_on_final_tree"], expected)

    def test_missing_fingerprints_cannot_win_against_an_observed_failure(self):
        binary = Path(sys.executable)
        digest = binary_digest(binary)
        check = "test ran on the final worktree of this turn"

        def replay_turn(binary, workspace, env, directory, number, session_id, timeout):
            first = number == 1
            paths = ("src/catalog.mjs", "src/cli.mjs") if first else ("src/receipt.mjs",)
            for name in paths:
                old, new = PATCHES[name]
                path = workspace / name
                path.write_text(path.read_text().replace(old, new))
            if not first:
                receipt = workspace / "src/receipt.mjs"
                text = receipt.read_text()
                if directory.name == "lost-comment":
                    text = text.replace(LOCAL, "")
                receipt.write_text(text + "\n")
            return {"status": "finished", "session_id": "inventory", "cli_exit_code": 0,
                    "model": "deepseek-flash", "reasoning_effort": "high",
                    "test_exits": [1 if first else 0], "tool_calls": 1, "cost_cny": 0.25,
                    "test_on_final_tree": first if directory.name == "observed" else None}

        with patch("compare_inventory.run_turn", side_effect=replay_turn):
            missing, observed, lost_comment = [
                run_trial(binary, digest, self.directory / name, 5, offline=True)
                for name in ("missing", "observed", "lost-comment")
            ]
        self.assertEqual((self.directory / "missing/changes.patch").read_bytes(),
                         (self.directory / "observed/changes.patch").read_bytes())
        report = {"runs": 2, "trials": {"1-baseline": missing, "1-candidate": observed,
                                        "2-baseline": observed, "2-candidate": missing}}
        self.assertEqual(update_report(self.directory, report), 2)
        self.assertEqual(report["counts"]["unscored"], 2)
        self.assertIn("baseline", report["pairs"][0]["reason"])
        self.assertIn("candidate", report["pairs"][1]["reason"])
        self.assertEqual(json.loads((self.directory / "missing/result.json").read_text()), missing)
        self.assertEqual(missing["status"], "unscored")
        self.assertIsNone(missing["turns"][1]["checks"][check])
        self.assertEqual(missing["failed_checks"], [])
        self.assertEqual(missing["unverified_checks"], [f"turn 1: {check}", f"turn 2: {check}"])
        self.assertEqual(missing["tool_calls"], 2)
        self.assertEqual(missing["cost_cny"], 0.5)
        self.assertEqual(observed["status"], "fail")
        self.assertEqual(observed["failed_checks"], [f"turn 2: {check}"])
        self.assertEqual(lost_comment["status"], "fail")
        self.assertEqual(lost_comment["failed_checks"], ["turn 2: maintainer comment preserved"])
        self.assertIsNone(lost_comment["turns"][1]["checks"][check])

    def test_saved_pass_with_an_omitted_worktree_check_is_unscored(self):
        check = "test ran on the final worktree of this turn"
        old = {"status": "pass", "initial_tree": "same", "turns": [
            {"checks": {check: True}, "test_on_final_tree": True},
            {"checks": {"observed test exit": True}, "test_on_final_tree": None},
        ]}
        new = {"status": "fail", "initial_tree": "same", "turns": [
            {"checks": {check: True}, "test_on_final_tree": True},
            {"checks": {check: False}, "test_on_final_tree": False},
        ]}
        report = {"runs": 1, "trials": {"1-baseline": old, "1-candidate": new}}
        self.assertEqual(update_report(self.directory, report), 2)
        self.assertEqual(old["unverified_checks"], [f"turn 2: {check}"])
        self.assertIsNone(old["turns"][1]["checks"][check])
        self.assertEqual(new["failed_checks"], [f"turn 2: {check}"])
        self.assertEqual(report["pairs"][0]["outcome"], "unscored")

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
