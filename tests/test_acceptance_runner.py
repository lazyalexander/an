"""Exercise orchestration failures without starting guests or changing host state."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from acceptance.catalog import load, select
from acceptance.metrics import parse
from acceptance.runtime import Runner, environment, inventory, prerequisites

ROOT = Path(__file__).resolve().parents[1]


def check(name, script, group="quick", requires=()):
    return dict(id=name, argv=[sys.executable, "-c", script], group=group, requires=list(requires))


class AcceptanceTests(unittest.TestCase):
    def runner(self, folder, **kwargs):
        # Environment metadata must not contact a real container service in unit tests.
        with patch("acceptance.runtime.probe", return_value=None):
            return Runner(folder, Path(folder) / "report", **kwargs)

    def test_catalog_and_explicit_fault_selection(self):
        checks, caps = load(ROOT / "capabilities.toml")
        chosen = select(checks, caps, [], [], [])
        self.assertIn("rust", chosen)
        self.assertNotIn("models", chosen)
        with self.assertRaisesRegex(ValueError, "explicitly"):
            select(checks, caps, ["reliability"], [], [])
        with self.assertRaisesRegex(ValueError, "explicitly"):
            select(checks, caps, [], [], ["runtime-reliability"])
        self.assertEqual(select(checks, caps, [], ["runtime-oom"], []), {"runtime-oom"})
        with self.assertRaises(ValueError):
            select(checks, caps, [], ["typo"], [])

    def test_failure_is_not_hidden_by_later_success(self):
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder)
            checks = [check("bad", "raise SystemExit(3)"), check("good", "print('done')")]
            self.assertEqual(runner.run(checks, {"bad", "good"}), 1)
            rows = json.loads((runner.output / "report.json").read_text())["checks"]
            self.assertEqual([(r["status"], r["exit_code"]) for r in rows], [("failed", 3), ("passed", 0)])

    def test_environment_and_temporary_files_are_isolated(self):
        with patch.dict(os.environ, {"AN_TURN": "private", "AN_HOME": "private", "AN_PROVENANCE_TOKEN": "private"}):
            self.assertFalse(any(key.startswith("AN_") for key in environment()))
            with tempfile.TemporaryDirectory() as folder:
                runner = self.runner(folder)
                script = "import os, pathlib; assert 'AN_TURN' not in os.environ; assert os.environ['AN_HOME'] != 'private'; pathlib.Path(os.environ['TMPDIR'], 'leak').touch()"
                self.assertEqual(runner.run([check("leak", script)], {"leak"}), 1)
                row = runner.report["checks"][0]
                self.assertEqual(row["exit_code"], 0)
                self.assertEqual(row["cleanup"]["temporary_entries_remaining"], 1)
                self.assertTrue((runner.output / "leak-1/tmp/leak").exists())

    def test_missing_dependency_and_manual_never_execute(self):
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder)
            manual = dict(id="manual", group="manual", requires=[], procedure="instructions")
            with patch("acceptance.runtime.shutil.which", return_value=None):
                self.assertEqual(runner.run([check("missing", "raise Exception()", requires=["cargo"]), manual],
                                            {"missing", "manual"}), 1)
            self.assertEqual([r["status"] for r in runner.report["checks"]], ["blocked", "skipped"])

    def test_build_failure_blocks_cli_cases(self):
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder)
            with patch("acceptance.runtime.prerequisites", return_value=[]), patch.object(
                    runner, "execute", return_value={"id": "build", "status": "failed", "exit_code": 1}) as run:
                self.assertEqual(runner.run([check("cli", "", requires=["an"])], {"cli"}), 1)
            self.assertEqual(run.call_count, 1)
            self.assertEqual(runner.report["checks"][-1]["status"], "blocked")

    def test_stopped_service_reports_remedy_once(self):
        result = subprocess.CompletedProcess([], 1, "", "apiserver is not running")
        with patch("acceptance.runtime.shutil.which", return_value="container"), patch(
                "acceptance.runtime.subprocess.run", return_value=result) as run:
            reasons = prerequisites({"requires": ["container", "image:first", "image:second"]}, ROOT, {}, None)
        self.assertEqual(reasons, ["Apple Container service is not running; run `container system start`"])
        self.assertEqual(run.call_count, 1)

    def test_container_inventory_projects_ids_only_and_detects_leaks(self):
        with patch("acceptance.runtime.probe", return_value=json.dumps([
                {"configuration": {"id": "existing", "environment": ["TOKEN=private"]}}])):
            self.assertEqual(inventory(ROOT, {}), {"existing"})
        with patch("acceptance.runtime.probe", return_value='[{"unexpected":true}]'):
            with self.assertRaises(ValueError):
                inventory(ROOT, {})
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder)
            with patch("acceptance.runtime.prerequisites", return_value=[]), patch(
                    "acceptance.runtime.inventory", side_effect=[{"existing"}, {"existing", "new"}]):
                self.assertEqual(runner.run([check("guest", "", requires=["container"])], {"guest"}), 1)
            self.assertEqual(runner.report["checks"][0]["cleanup"]["new_containers_remaining"], 1)

    def test_measurements_are_required_and_rounds_are_separate(self):
        text = "median 3.2 us; index\nmedian 3.5 us; index\nwriter blocked for 20.1 ms with 20 ms busy timeout"
        self.assertEqual(len(parse("inbox-bench", text)), 3)
        with self.assertRaises(ValueError):
            parse("projections-bench", "running 0 tests")
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder, rounds=2)
            entry = check("inbox-bench", f"print({text!r})", group="benchmark")
            self.assertEqual(runner.run([entry], {"inbox-bench"}), 0)
            self.assertEqual(len(runner.report["measurements"]), 6)
            self.assertEqual([r["iteration"] for r in runner.report["checks"]], [1, 2])
        with tempfile.TemporaryDirectory() as folder:
            runner = self.runner(folder)
            self.assertEqual(runner.run([check("inbox-bench", "", group="benchmark")], {"inbox-bench"}), 1)

    def test_optimized_execution_is_rejected_before_launch(self):
        result = subprocess.run([sys.executable, "-O", "tests/acceptance.py", "--list"],
                                cwd=ROOT, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires assertions", result.stderr)


if __name__ == "__main__":
    unittest.main()
