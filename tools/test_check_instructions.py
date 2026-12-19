"""Exercise the local instruction gate without a profiler or Rust toolchain."""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

import check_instructions as gate

CASE = gate.Case("scan", 10000, 10625, 800000, "abc")
BINARIES = (Path("base"), Path("candidate"))


def profile():
    metrics = {"Ir": {"values": {"new": 123}}}
    run = {"command": "base scan 10000", "pid": 42, "thread": 1, "part": 1}
    return {
        "module_path": "profile::instructions::stage",
        "output_dir": "fresh/profile/instructions/stage",
        "baselines": [None, None],
        "profiles": [
            {
                "tool": "Callgrind",
                "data": {
                    "total": {"metrics": metrics},
                    "parts": [{"metrics": metrics, "tool_run": {"new": run}}],
                },
            }
        ],
    }


class Profiler(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.driver = self.root / "target/instructions/release/deps/profile-123"
        self.driver.parent.mkdir(parents=True)
        self.driver.touch()
        self.artifact = {
            "reason": "compiler-artifact",
            "target": {"name": "profile", "kind": ["bench"]},
            "executable": str(self.driver),
        }
        root = patch.object(gate, "ROOT", self.root)
        root.start()
        self.addCleanup(root.stop)

    def test_build_ignores_inherited_rustflags(self):
        inherited = {
            "CARGO_HOME": str(Path.cwd()),
            "RUSTUP_TOOLCHAIN": "other",
            "RUSTFLAGS": "--invalid-flag",
            "CARGO_ENCODED_RUSTFLAGS": "--invalid-flag",
        }
        with (
            patch.dict(os.environ, inherited, clear=True),
            patch.object(Path, "home", side_effect=AssertionError("CARGO_HOME is set")),
            patch.object(
                gate.subprocess, "check_output", return_value=json.dumps(self.artifact).encode()
            ) as cargo,
        ):
            self.assertEqual(gate.profiler("1.98.0"), self.driver)
        env = cargo.call_args.kwargs["env"]
        self.assertEqual(env["RUSTUP_TOOLCHAIN"], "1.98.0")
        self.assertNotIn("RUSTFLAGS", env)
        self.assertNotIn("CARGO_ENCODED_RUSTFLAGS", env)

    def test_rejects_wrong_artifacts(self):
        outside = self.root / "target/profile"
        outside.touch()
        for change in (
            {"target": {"name": "profile", "kind": ["bin"]}},
            {"target": {"name": "other", "kind": ["bench"]}},
            {"executable": str(outside)},
            {"executable": str(self.driver.parent)},
            {"executable": str(self.driver.with_name("missing"))},
        ):
            output = json.dumps({**self.artifact, **change}).encode()
            with (
                self.subTest(change=change),
                patch.dict(os.environ, {"CARGO_HOME": str(self.root)}, clear=True),
                patch.object(gate.subprocess, "check_output", return_value=output),
                self.assertRaisesRegex(ValueError, "executable"),
            ):
                gate.profiler("1.98.0")


class Results(unittest.TestCase):
    def count(self, data):
        return gate.count(json.dumps(data), BINARIES[0], CASE, Path("fresh"))

    def test_identity(self):
        self.assertEqual(self.count(profile()), 123)
        for key, value in [
            ("module_path", "other"),
            ("output_dir", "old"),
            ("baselines", [None, "old"]),
            ("profiles", []),
            ("profiles", profile()["profiles"] * 2),
        ]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.count({**profile(), key: value})

    def test_metrics_and_attribution(self):
        for value in [None, False, 0, -1, 123.0, "123"]:
            data = profile()
            data["profiles"][0]["data"]["total"]["metrics"]["Ir"]["values"]["new"] = value
            with self.subTest(value=value), self.assertRaises(ValueError):
                self.count(data)
        for key, value in [("thread", 2), ("command", "base scan 100000")]:
            data = profile()
            data["profiles"][0]["data"]["parts"][0]["tool_run"]["new"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.count(data)
        data = profile()
        data["profiles"][0]["data"]["parts"] *= 2
        with self.assertRaises(ValueError):
            self.count(data)

    def test_idle_parts_require_valid_counts_and_unique_identities(self):
        data = profile()
        parts = data["profiles"][0]["data"]["parts"]
        run = parts[0]["tool_run"]["new"]
        counts = {"new": 0}
        idle = {**run, "thread": 2}
        parts.append({"tool_run": {"new": idle}, "metrics": {"Ir": {"values": counts}}})
        self.assertEqual(self.count(data), 123)
        for value in [None, False, "", -1, 0.0]:
            counts["new"] = value
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "count"):
                self.count(data)
        counts["new"] = 0
        idle.update(run)
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.count(data)
        for key in ("pid", "thread", "part"):
            idle.update(run)
            idle[key] += 1
            self.assertEqual(self.count(data), 123)

    def test_invalid_corpus_prevents_profiling(self):
        with (
            patch.object(gate, "output", return_value="10000 800000 abc"),
            patch.object(gate, "measure") as measure,
        ):
            attempts, error = gate.compare(CASE, BINARIES, None, Path())
            self.assertEqual(attempts, [])
            self.assertIn("corpus changed", error)
            measure.assert_not_called()


class Comparison(unittest.TestCase):
    def compare(self, values, expected):
        with (
            patch.object(gate, "validate"),
            patch.object(gate, "measure", side_effect=values) as measure,
        ):
            attempts, error = gate.compare(CASE, BINARIES, None, Path())
        self.assertIsNone(error)
        self.assertEqual(measure.call_count, len(values))
        pair, verdict = gate.verdict(attempts)
        self.assertEqual(verdict, expected)
        return pair

    def test_cutoff(self):
        large = 10**18
        for delta in [-1, 0]:
            self.compare([large, large * 101 // 100 + delta], "PASS")
        self.compare([large, large * 101 // 100 + 1] * 3, "REGRESSION")

    def test_confirmation_uses_the_median_pair(self):
        pair = self.compare([1000, 1012, 1005, 1013, 1002, 1015], "REGRESSION")
        self.assertEqual(pair, gate.Attempt(1000, 1012))
        self.compare([1000, 1011, 1000, 1010, 1000, 1009], "PASS")
        self.compare([1000, 1020, 1000, 1000, 1000, 1000], "UNSTABLE")
        self.compare([1000, 1020, 1020, 1020, 1000, 1020], "UNSTABLE")

    def test_missing_confirmation(self):
        with (
            patch.object(gate, "validate"),
            patch.object(gate, "measure", side_effect=[1000, 1011, ValueError("no result")]),
        ):
            attempts, error = gate.compare(CASE, BINARIES, None, Path())
        self.assertEqual(attempts, [gate.Attempt(1000, 1011)])
        self.assertEqual(error, "no result")


class NativeVerification(unittest.TestCase):
    def invoke(self, *args, fail=None):
        selected = []
        cases = {(case.name, case.size): case for case in gate.manifest()}

        def verify(command):
            binary, name, size, flag = command
            self.assertEqual((binary, flag), (Path("native"), "--verify"))
            case = cases[name, int(size)]
            selected.append(case)
            if name == fail:
                return "changed corpus"
            return f"{case.lines} {case.length} {case.digest}"

        stream = io.StringIO()
        with (
            patch.object(sys, "argv", ["check_instructions.py", "--verify-only", *args]),
            patch.object(gate.snapshots, "build_benchmark", return_value=Path("native")) as build,
            patch.object(gate, "output", side_effect=verify),
            redirect_stdout(stream),
            redirect_stderr(stream),
        ):
            status = gate.main()
        build.assert_called_once_with(gate.ROOT)
        return status, stream.getvalue(), selected

    def test_native_selection(self):
        status, text, selected = self.invoke("--case", "fix-all-dense", "--size", "100000")
        self.assertEqual(status, 0)
        self.assertEqual(selected, gate.select(gate.manifest(), "fix-all-dense", 100000))
        self.assertIn("PARTIAL", text)
        self.assertIn("no instruction counts", text)
        self.assertIn("fix-all-dense 100000  PASS", text)

    def test_failed_case_does_not_skip_remaining_cases(self):
        status, text, selected = self.invoke(fail="heartbeat")
        self.assertEqual(status, 2)
        self.assertEqual(selected, gate.manifest())
        self.assertIn("heartbeat 200  INVALID", text)
        self.assertIn("fix-all-dense 100000  PASS", text)

    def test_rejects_revision_arguments(self):
        for flag in ("--base", "--candidate"):
            with self.subTest(flag=flag), self.assertRaises(SystemExit) as error:
                self.invoke(flag, "HEAD")
            self.assertEqual(error.exception.code, 2)


class Command(unittest.TestCase):
    def invoke(self, *args, bad=None, regression=None, crash=None):
        def simulate(case, *unused):
            if case.name == crash:
                raise RuntimeError("worker failed")
            if case.name == bad:
                return [], "missing result"
            if case.name == regression:
                return [gate.Attempt(100, 102)] * 3, None
            return [gate.Attempt(100, 90)], None

        side = gate.snapshots.Snapshot(Path(), "revision", "digest")
        pair = gate.snapshots.Pair(side, side, "harness", "1.98.0")
        stream = io.StringIO()
        with (
            patch.object(sys, "argv", ["check_instructions.py", *args]),
            patch.object(gate.snapshots, "prepare", return_value=pair),
            patch.object(gate.snapshots, "build", return_value=BINARIES),
            patch.object(gate, "profiler"),
            patch.object(gate, "compare", side_effect=simulate),
            patch.object(
                gate,
                "output",
                side_effect=[
                    "valgrind",
                    f"gungraun-runner {gate.RUNNER}",
                    "T " + gate.SYMBOL,
                    "T " + gate.SYMBOL,
                ],
            ),
            redirect_stdout(stream),
            redirect_stderr(stream),
        ):
            status = gate.main()
        return status, stream.getvalue()

    def test_unexpected_command_failure_is_invalid(self):
        with patch.object(gate, "run", side_effect=AttributeError("setup failed")):
            status, text = self.invoke()
        self.assertEqual(status, 2)
        self.assertIn("Invalid comparison", text)
        self.assertIn("setup failed", text)

    def test_worker_failure_keeps_later_rows_and_overrides_regression(self):
        status, text = self.invoke(crash="heartbeat", regression="cache-hit")
        self.assertEqual(status, 2)
        self.assertRegex(text, r"heartbeat .*INVALID .*worker failed")
        self.assertRegex(text, r"cache-hit .*REGRESSION")
        self.assertRegex(text, r"fix-all-dense +100000 .*PASS")

    def test_full_report_and_exit_precedence(self):
        status, text = self.invoke(regression="heartbeat", bad="cache-hit")
        self.assertEqual(status, 2)
        self.assertIn("FULL  69/69", text)
        self.assertRegex(text, r"Base Ir +Candidate Ir +Delta")
        self.assertRegex(text, r"Base Ir/n +Candidate Ir/n +Max")
        self.assertIn("REGRESSION", text)
        self.assertIn("pair 3: 100 -> 102", text)
        self.assertIn("INVALID", text)
        self.assertIn("fix-all-dense", text)
        self.assertRegex(text, r"scan +10000 +10625 +\d+ +100 +90 +-10 +-10.0000%")
        self.assertEqual(self.invoke(regression="heartbeat")[0], 1)
        self.assertEqual(self.invoke()[0], 0)

    def test_subsets(self):
        for args, count in [
            (["--case", "scan"], 2),
            (["--size", "100000"], 25),
            (["--case", "scan", "--size", "10000"], 1),
        ]:
            with self.subTest(args=args):
                status, text = self.invoke(*args, regression="heartbeat")
                self.assertEqual(status, 0)
                self.assertIn("PARTIAL", text)
                self.assertIn(f"{count}/69", text)
        self.assertEqual(self.invoke("--case", "heartbeat", bad="heartbeat")[0], 2)
        for args in [["--case", "missing"], ["--size", "0"], ["--case", "scan", "--size", "200"]]:
            status, text = self.invoke(*args)
            self.assertEqual(status, 2)
            self.assertIn("no matching cases", text)
