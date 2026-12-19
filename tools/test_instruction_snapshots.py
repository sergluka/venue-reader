"""Portable snapshot tests. No compiler, profiler or changes to the invoking Git tree."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import instruction_snapshots as snapshots

MANIFEST = """[package]
name = "fixture"
version = "1.0.0"
edition = "2021"

[profile.release]
strip = true
"""
LOCK = """version = 4

[[package]]
name = "fixture"
version = "1.0.0"
"""
DIAGNOSTICS = (
    "mod cap;\n"
    "                self.publish_current(&uri, Some(total));\n"
    "                self.diagnostics.inflight.remove(&uri);\n"
)
OBSERVER = "instructions::completed(self, &uri, generation, total);"


@unittest.skipUnless(snapshots.tomllib, "requires Python 3.11+ or tomli")
class Snapshots(unittest.TestCase):
    def write(self, name, content):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode())

    def git(self, *args, data=None):
        return subprocess.check_output(
            ["git", "--no-optional-locks", *args], cwd=self.repo, input=data
        )

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "fixture", "--no-gpg-sign")

    def setUp(self):
        # Git can follow a parent repository's index or object store even with cwd set.
        environment = patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        for key in list(os.environ):
            if key.startswith("GIT_"):
                del os.environ[key]

        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.repo = self.directory / "fixture"
        self.repo.mkdir()
        self.git("init", "-q", "-b", "master")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.org")
        self.git("config", "core.autocrlf", "false")
        self.git("config", "core.hooksPath", "unused")
        self.write(".gitignore", "src/ignored.rs\n")
        self.write("Cargo.toml", MANIFEST)
        self.write("Cargo.lock", LOCK)
        self.write("rust-toolchain.toml", '[toolchain]\nchannel = "1.98.0"\n')
        self.write("src/server/mod.rs", "mod inlay_hint;\n")
        self.write("src/server/diagnostics.rs", DIAGNOSTICS)
        self.write("src/ctx.rs", "mod native;\n")
        self.write("src/ctx/native.rs", "pub fn scan(value: i32) -> i32 { value }\n")
        self.write("src/lib.rs", '#[cfg(test)] compile_error!("test-only code");\npub mod ctx;\n')
        self.write("xml/fixture.xml", "<original/>")
        self.write("benches/common/mod.rs", "")
        self.commit()
        self.git("checkout", "-qb", "candidate")
        self.write("src/ctx/instructions.rs", "pub fn run() -> i32 { super::native::scan(1) }\n")
        self.write("src/server/instructions.rs", "")
        self.write("src/server/diagnostics/instructions.rs", "")
        self.write(
            "benches/instructions/main.rs", "fn main() { fixture::ctx::instructions::run(); }"
        )

    def state(self):
        return self.git("status", "--porcelain"), (self.repo / ".git/index").read_bytes()

    def prepare(self, **refs):
        directory = Path(tempfile.mkdtemp(dir=self.directory))
        original = self.state()
        try:
            return snapshots.prepare(self.repo, directory, **refs)
        finally:
            self.assertEqual(self.state(), original)

    def test_inherited_git_environment_preserves_outer_repository(self):
        self.git("config", "user.name", "Outer")
        self.write("src/outer.rs", "outer")
        self.commit()
        metadata = self.repo / ".git"

        def outer_state():
            return self.git("rev-parse", "HEAD"), [
                (metadata / name).read_bytes() for name in ("HEAD", "config", "index")
            ]

        before = outer_state()
        inherited = {
            "GIT_DIR": str(metadata),
            "GIT_WORK_TREE": str(self.repo),
            "GIT_INDEX_FILE": str(metadata / "index"),
            "GIT_OBJECT_DIRECTORY": str(metadata / "objects"),
        }
        with patch.dict(os.environ, inherited):
            inner = Snapshots()
            try:
                inner.setUp()
                inner.git("checkout", "-q", "master")
                inner.write("src/inner.rs", "inner")
                inner.commit()
                inner.write("src/ignored.rs", "staged despite ignore rule")
                inner.git("add", "-f", "src/ignored.rs")
                inner.write("src/new.rs", "untracked")
                expected = inner.prepare()
                with patch.dict(os.environ, inherited):
                    pair = snapshots.prepare(inner.repo, inner.directory)
                    for key, value in inherited.items():
                        self.assertEqual(os.environ[key], value)
                self.assertEqual(pair.base.revision, expected.base.revision)
                self.assertEqual(pair.base.source_hash, expected.base.source_hash)
                self.assertEqual(pair.candidate.source_hash, expected.candidate.source_hash)
                self.assertTrue((pair.candidate.path / "src/ignored.rs").exists())
                self.assertTrue((pair.candidate.path / "src/new.rs").exists())
                self.assertFalse((pair.base.path / "src/outer.rs").exists())
            finally:
                inner.doCleanups()
            self.assertEqual(os.environ["GIT_DIR"], inherited["GIT_DIR"])
        self.assertEqual(outer_state(), before)

    def test_merge_base_and_dirty_tree(self):
        self.write("src/branch.rs", "branch")
        self.commit()
        self.write("src/added.rs", "staged")
        self.git("add", "src/added.rs")
        self.write("xml/fixture.xml", "<staged/>")
        self.git("add", "xml")
        self.write("xml/fixture.xml", "<unstaged/>")
        self.write("Cargo.lock", LOCK + "# candidate\n")
        self.write("src/new file.rs", "untracked")
        (self.repo / "src/ctx/native.rs").unlink()
        self.write("src/ignored.rs", "ignored")
        self.write("src/tool.log", "log")
        pair = self.prepare()
        self.assertEqual(pair.base.revision, self.git("rev-parse", "master").decode().strip())
        self.assertFalse((pair.base.path / "src/branch.rs").exists())
        self.assertEqual((pair.base.path / "Cargo.lock").read_text(), LOCK)
        self.assertEqual((pair.base.path / "xml/fixture.xml").read_text(), "<original/>")
        candidate = pair.candidate.path
        self.assertEqual((candidate / "Cargo.lock").read_text(), LOCK + "# candidate\n")
        self.assertEqual((candidate / "xml/fixture.xml").read_text(), "<unstaged/>")
        self.assertEqual((candidate / "src/added.rs").read_text(), "staged")
        self.assertEqual((candidate / "src/new file.rs").read_text(), "untracked")
        for missing in ("src/ctx/native.rs", "src/ignored.rs", "src/tool.log"):
            self.assertFalse((candidate / missing).exists())
        self.write("target/release/instructions", "generated")
        self.write("tools/instructions/target/other", "generated")
        self.assertEqual(self.prepare().candidate.source_hash, pair.candidate.source_hash)

    def test_pre_feature_and_existing_hooks_on_either_side(self):
        initial = self.prepare()
        self.assertEqual(initial.base.source_hash, initial.candidate.source_hash)
        for name in ("Cargo.toml", "src/server/mod.rs", "src/server/diagnostics.rs", "src/ctx.rs"):
            self.write(name, (initial.candidate.path / name).read_text())
        self.commit()
        self.write("src/ctx/instructions.rs", "updated adapter")
        self.write("src/ctx/native.rs", "unstaged private signature")
        for base, candidate in (("master", "HEAD"), ("HEAD", "master")):
            pair = self.prepare(base=base, candidate=candidate)
            self.assertNotEqual(pair.harness_hash, initial.harness_hash)
            for side in (pair.base, pair.candidate):
                self.assertEqual(side.source_hash, initial.base.source_hash)
                self.assertEqual(
                    (side.path / "src/ctx/instructions.rs").read_text(), "updated adapter"
                )
                diagnostics = (side.path / "src/server/diagnostics.rs").read_text()
                self.assertEqual(diagnostics.count(OBSERVER), 1)
                self.assertEqual(diagnostics.count("pub mod instructions;"), 1)

    def test_ambiguous_or_incompatible_hooks(self):
        for content in (
            DIAGNOSTICS * 2,
            DIAGNOSTICS + OBSERVER,
            DIAGNOSTICS.replace("Some(total)", "None"),
            DIAGNOSTICS + "mod instructions;\n",
        ):
            self.write("src/server/diagnostics.rs", content)
            with self.subTest(content=content), self.assertRaises(ValueError):
                self.prepare()
        self.commit()
        with self.assertRaises(ValueError):
            self.prepare(base="HEAD", candidate="master")

    def test_incompatible_target_or_feature(self):
        for extra in (
            '[features]\nbench-instructions = ["other"]\n',
            '[[bench]]\nname = "instructions"\nharness = true\n',
        ):
            self.write("Cargo.toml", MANIFEST + extra)
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                self.prepare()

    def test_conflict(self):
        identity = self.git("rev-parse", "HEAD:src/lib.rs").strip()
        self.git(
            "update-index",
            "--index-info",
            data=b"0 " + identity + b"\tsrc/lib.rs\n" + b"100644 " + identity + b" 2\tsrc/lib.rs\n",
        )
        with self.assertRaisesRegex(ValueError, "conflict"):
            self.prepare()

    def test_changes_during_copy(self):
        self.write("src/lib.rs", "initial edit")
        read_commit = snapshots._committed

        def change(root, revision):
            self.write("src/lib.rs", "concurrent edit")
            return read_commit(root, revision)

        with (
            patch.object(snapshots, "_committed", change),
            self.assertRaisesRegex(ValueError, "changed"),
        ):
            self.prepare()

    def test_inherited_profile_and_flags(self):
        env = {"CARGO_HOME": str(self.directory / "cargo")}
        with patch.object(snapshots, "build_environment", return_value=env):
            self.write("Cargo.toml", MANIFEST + 'lto = "thin"\n')
            with self.assertRaisesRegex(ValueError, "profiles"):
                snapshots.build(self.prepare())
            self.write("Cargo.toml", MANIFEST)
            self.write(".cargo/config.toml", '[build]\nrustflags = ["--cfg", "test"]\n')
            with self.assertRaisesRegex(ValueError, "rustflags"):
                snapshots.build(self.prepare())


class Build(unittest.TestCase):
    def test_extract_executable_from_cargo(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name).resolve()
        target = root / "target"
        target.mkdir()
        executable = target / "instructions-123"
        executable.touch()
        artifact = {
            "reason": "compiler-artifact",
            "target": {"name": "instructions", "kind": ["bench"]},
            "executable": str(executable),
        }
        output = json.dumps(artifact).encode() + b"\n"
        with patch.object(subprocess, "check_output", return_value=output) as cargo:
            self.assertEqual(snapshots.build_benchmark(root), executable)
            self.assertNotIn("--target", cargo.call_args.args[0])
            self.assertEqual(snapshots.build_benchmark(root, {}, "host"), executable)
            command = cargo.call_args.args[0]
            self.assertEqual(command[command.index("--target") + 1], "host")
            self.assertIn("--no-run", command)
            self.assertIn("--locked", command)
            self.assertIn("profile.bench.strip=false", command)
            for invalid in (b"", output + output):
                cargo.return_value = invalid
                with self.assertRaisesRegex(ValueError, "executable"):
                    snapshots.build_benchmark(root, {}, "host")

    def test_toolchain_and_flags(self):
        inherited = {
            "HOME": str(Path.home()),
            "USERPROFILE": str(Path.home()),
            "RUSTUP_TOOLCHAIN": "other",
            "RUSTFLAGS": "-g",
            "CARGO_ENCODED_RUSTFLAGS": "-g",
        }
        with patch.dict(os.environ, inherited, clear=True):
            env = snapshots.build_environment("1.98.0")
            self.assertEqual(env["RUSTUP_TOOLCHAIN"], "1.98.0")
            self.assertNotIn("RUSTFLAGS", env)
            self.assertNotIn("CARGO_ENCODED_RUSTFLAGS", env)
            os.environ["CARGO_PROFILE_BENCH_OPT_LEVEL"] = "0"
            with self.assertRaisesRegex(ValueError, "CARGO_PROFILE_BENCH_OPT_LEVEL"):
                snapshots.build_environment("1.98.0")
