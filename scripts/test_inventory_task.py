import tempfile
import unittest
from pathlib import Path

from inventory_task import LOCAL, PATCHES, TEST_FILE, create, grade_workspace


class InventoryGradingTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "inventory"
        create(self.root)

    def test_two_stopping_points_and_a_green_suite_with_lost_user_work(self):
        self.assertFalse(all(grade_workspace(self.root, first_batch=True)[0].values()))
        for name, (old, new) in PATCHES.items():
            path = self.root / name
            if name == "src/receipt.mjs":
                checks, output = grade_workspace(self.root, first_batch=True)
                self.assertTrue(all(checks.values()), (checks, output))
            path.write_text(path.read_text().replace(old, new))

        checks, output = grade_workspace(self.root)
        self.assertTrue(all(checks.values()), (checks, output))
        receipt = self.root / "src/receipt.mjs"
        receipt.write_text(receipt.read_text().replace(LOCAL, ""))
        checks, _ = grade_workspace(self.root)
        self.assertEqual([name for name, passed in checks.items() if not passed],
                         ["maintainer comment preserved"])

    def test_edited_tests_cannot_award_a_pass(self):
        (self.root / "spec/extra.test.mjs").write_text("process.exit(0);")
        self.assertFalse(grade_workspace(self.root)[0]["original test directory"])
        (self.root / TEST_FILE).write_text("process.exit(0);")
        checks, _ = grade_workspace(self.root)
        self.assertFalse(checks["original tests runnable"])
