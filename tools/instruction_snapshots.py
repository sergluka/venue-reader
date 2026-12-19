"""Prepare and compile two isolated server trees with the invoking benchmark code."""

import hashlib
import io
import json
import os
import re
import subprocess
from dataclasses import dataclass
from pathlib import Path

try:
    import tomllib
except ImportError:
    try:
        import tomli as tomllib
    except ImportError:
        tomllib = None

INPUTS = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "build.rs",
    "src",
    "benches",
    "xml",
    "schema",
    ".cargo/config",
    ".cargo/config.toml",
)
FEATURE = "bench-instructions"
TARGET = """[[bench]]
name = "instructions"
path = "benches/instructions/main.rs"
harness = false
required-features = ["bench-instructions"]
"""
ADAPTERS = (
    "src/server/instructions.rs",
    "src/server/diagnostics/instructions.rs",
    "src/ctx/instructions.rs",
)
MODULE = '#[cfg(feature = "bench-instructions")]\npub mod instructions;\n'
PUBLISH = "                self.publish_current(&uri, Some(total));\n"
OBSERVER = (
    '                #[cfg(feature = "bench-instructions")]\n'
    "                instructions::completed(self, &uri, generation, total);\n"
)
HOOKS = (
    ("src/server/mod.rs", "mod inlay_hint;\n", MODULE, ""),
    ("src/ctx.rs", "", MODULE.replace("pub mod", "#[doc(hidden)]\npub mod"), "mod native;\n"),
    ("src/server/diagnostics.rs", "mod cap;\n", MODULE, ""),
    (
        "src/server/diagnostics.rs",
        PUBLISH,
        OBSERVER,
        "                self.diagnostics.inflight.remove(&uri);\n",
    ),
)


@dataclass(frozen=True)
class Snapshot:
    path: Path
    revision: str
    source_hash: str


@dataclass(frozen=True)
class Pair:
    base: Snapshot
    candidate: Snapshot
    harness_hash: str
    toolchain: str


def _toml(data: bytes):
    if tomllib is None:
        raise ValueError("use Python 3.11+ or install tomli")
    return tomllib.loads(data.decode())


def _git(root, *arguments, data=None):
    # Git hooks can export another repository's index, object store and worktree.
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    return subprocess.check_output(
        ["git", "--no-optional-locks", *arguments], cwd=root, input=data, env=env
    )


def _commit(root, ref):
    return (
        _git(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}").decode().strip()
    )


def _committed(root, revision):
    objects = {}
    listing = _git(root, "ls-tree", "-rz", revision, "--", *INPUTS)
    for entry in listing.split(b"\0")[:-1]:
        info, name = entry.split(b"\t", 1)
        mode, _, object_id = info.split()
        if mode not in (b"100644", b"100755"):
            raise ValueError(f"unsupported snapshot entry {name!r}")
        filename = os.fsdecode(name)
        if Path(filename).anchor or ".." in Path(filename).parts:
            raise ValueError(f"unsafe snapshot entry {name!r}")
        objects[filename] = object_id

    # Read blobs directly. git archive can substitute or omit files via .gitattributes.
    batch = b"".join(identity + b"\n" for identity in objects.values())
    stream = io.BytesIO(_git(root, "cat-file", "--batch", data=batch))
    files = {}
    for name, identity in objects.items():
        object_id, kind, size = stream.readline().split()
        files[name] = stream.read(int(size))
        if object_id != identity or kind != b"blob" or stream.read(1) != b"\n":
            raise ValueError(f"unexpected Git object for {name}")
    return files


def _working(root, inputs):
    if _git(root, "ls-files", "-u", "--", *inputs):
        raise ValueError("unresolved conflicts in build inputs")
    listing = _git(
        root, "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *inputs
    )
    files = {}
    for entry in listing.split(b"\0")[:-1]:
        name = os.fsdecode(entry)
        path = root / name
        if path.resolve() != path or path.is_symlink():
            raise ValueError(f"unsupported link {name}")
        if path.is_file() and not name.endswith((".log", ".snap.new", ".pyc")):
            files[name] = path.read_bytes()
    return files


def _digest(files):
    digest = hashlib.sha256()
    for name, content in sorted(files.items()):
        digest.update(os.fsencode(name) + b"\0" + hashlib.sha256(content).digest())
    return digest.hexdigest()


def _manifest(content):
    newline = b"\r\n" if b"\r\n" in content else b"\n"
    manifest = _toml(content)
    features = manifest.setdefault("features", {})
    if features.get(FEATURE, []) != [] or FEATURE in features.get("default", []):
        raise ValueError("incompatible bench-instructions feature")
    if FEATURE not in features:
        header = b"[features]" + newline
        if header not in content:
            content += newline + header
        section = content.index(header) + len(header)
        boundary = content.find(newline + newline, section)
        index = section
        if boundary >= 0 and newline + b"[" not in content[section:boundary]:
            index = boundary + len(newline)
        content = content[:index] + b"bench-instructions = []" + newline + content[index:]
        features[FEATURE] = []

    benches = manifest.setdefault("bench", [])
    expected = _toml(TARGET.encode())["bench"][0]
    matches = [
        bench
        for bench in benches
        if bench.get("name") == "instructions" or bench.get("path") == expected["path"]
    ]
    if not matches:
        target = TARGET.encode().replace(b"\n", newline)
        if benches:
            header = b"[[bench]]" + newline
            content = content.replace(header, target + newline + header, 1)
        else:
            content += newline + target
        benches.insert(0, expected)
    elif matches != [expected]:
        raise ValueError("incompatible instructions target")
    if _toml(content) != manifest:
        raise ValueError("unexpected changes to Cargo.toml")
    return content


def _overlay(files, harness):
    for name in ("Cargo.toml", "Cargo.lock", "benches/common/mod.rs", *(hook[0] for hook in HOOKS)):
        if name not in files:
            raise ValueError(f"missing snapshot input {name}")
    if files["benches/common/mod.rs"] != harness["benches/common/mod.rs"]:
        raise ValueError("incompatible benches/common/mod.rs")
    files["Cargo.toml"] = _manifest(files["Cargo.toml"])
    for name, before, addition, after in HOOKS:
        # Match complete lines even when an anchor starts the file.
        content = "\n" + files[name].decode()
        newline = "\r\n" if "\r\n" in content else "\n"
        marker = "instructions::completed" if addition == OBSERVER else "mod instructions"
        site = "\n" + (before + after).replace("\n", newline)
        installed = "\n" + (before + addition + after).replace("\n", newline)
        if marker in content:
            if content.count(marker) != 1 or content.count(installed) != 1:
                raise ValueError(f"incompatible {marker} in {name}")
        elif site in content and content.find(site) == content.rfind(site):
            content = content.replace(site, installed)
        else:
            raise ValueError(f"ambiguous or missing insertion site for {marker} in {name}")
        files[name] = content[1:].encode()
    # Only replace the dedicated modules and benchmark sources.
    for name in list(files):
        if name.startswith("benches/instructions/") and name.endswith(".rs"):
            del files[name]
    files.update(harness)


def prepare(root: Path, directory: Path, base=None, candidate=None) -> Pair:
    root = root.resolve()
    head = _commit(root, "HEAD")
    if base is None:
        base = _git(root, "merge-base", head, "refs/heads/master").decode().strip()
    base = _commit(root, base)
    candidate = _commit(root, candidate) if candidate is not None else None
    inputs = (
        INPUTS
        if candidate is None
        else (*ADAPTERS, "benches/instructions", "benches/common/mod.rs", "rust-toolchain.toml")
    )
    working = _working(root, inputs)
    harness = {
        name: data
        for name, data in working.items()
        if name.startswith("benches/instructions/") and name.endswith(".rs")
    }
    for name in (
        *ADAPTERS,
        "benches/instructions/main.rs",
        "benches/common/mod.rs",
        "rust-toolchain.toml",
    ):
        if name not in working:
            raise ValueError(f"missing benchmark input {name}")
    for name in (*ADAPTERS, "benches/common/mod.rs"):
        harness[name] = working[name]
    channel = _toml(working["rust-toolchain.toml"]).get("toolchain", {}).get("channel")
    if not isinstance(channel, str) or not re.fullmatch(r"\d+\.\d+\.\d+", channel):
        raise ValueError("rust-toolchain.toml must pin a Rust release")

    def snapshot(side, revision):
        files = working.copy() if revision is None else _committed(root, revision)
        _overlay(files, harness)
        path = directory.resolve() / side
        path.mkdir(parents=True)
        for name, content in files.items():
            destination = path / name
            destination.parent.mkdir(exist_ok=True, parents=True)
            destination.write_bytes(content)
        source = {name: data for name, data in files.items() if name not in harness}
        return Snapshot(path, revision or f"working tree @ {head}", _digest(source))

    pair = Pair(snapshot("base", base), snapshot("candidate", candidate), _digest(harness), channel)
    if _working(root, inputs) != working or _commit(root, "HEAD") != head:
        raise ValueError("build inputs changed during snapshot")
    return pair


def build_environment(toolchain):
    env = os.environ.copy()
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_TARGET_DIR"):
        env.pop(key, None)
    for key in env:
        if key == "CARGO_BUILD_JOBS":
            continue
        if key.startswith(("CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_")) or key in {
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_INCREMENTAL",
        }:
            raise ValueError(f"unset {key} before measuring")
    env["RUSTUP_TOOLCHAIN"] = toolchain
    cargo_home = Path(env["CARGO_HOME"]) if "CARGO_HOME" in env else Path.home() / ".cargo"
    env["CARGO_HOME"] = str(cargo_home.resolve())
    return env


def _settings(snapshot, env):
    manifest = _toml((snapshot.path / "Cargo.toml").read_bytes())
    profiles = manifest.get("profile", {})
    # Cargo inherits bench from release. The command always overrides strip.
    settings = {}
    for key in ("release", "bench"):
        settings[key] = dict(profiles.get(key, {}))
        settings[key].pop("strip", None)
        if "inherits" in settings[key]:
            raise ValueError(f"unsupported profile.{key}.inherits")
    directories = [snapshot.path, *snapshot.path.parents]
    for folder in [Path(env["CARGO_HOME"]), *(path / ".cargo" for path in directories)]:
        for name in ("config", "config.toml"):
            path = folder / name
            if not path.is_file():
                continue
            config = _toml(path.read_bytes())
            build = config.get("build", {})
            targets = config.get("target", {}).values()
            if (
                config.keys() & {"env", "include"}
                or config.get("profile", {}).keys() & {"release", "bench"}
                or build.keys() - {"jobs", "rustflags"}
            ):
                raise ValueError(f"unsupported Cargo build settings in {path}")
            for section in (build, *targets):
                flags = section.get("rustflags", [])
                if flags and not (
                    isinstance(flags, list)
                    and len(flags) == 2
                    and flags[0] == "-C"
                    and isinstance(flags[1], str)
                    and flags[1].startswith("link-arg=--ld-path=")
                ):
                    raise ValueError(f"unsupported rustflags in {path}")
            settings.setdefault("configs", []).append(config)
    return settings


def bench_executable(output, name, target_dir):
    executables = []
    for line in output.splitlines():
        message = json.loads(line)
        if message["reason"] != "compiler-artifact":
            continue
        target = message["target"]
        if target["name"] == name and target["kind"] == ["bench"] and message["executable"]:
            executables.append(Path(message["executable"]))
    if (
        len(executables) != 1
        or not executables[0].is_file()
        or not executables[0].resolve().is_relative_to(target_dir.resolve())
    ):
        raise ValueError(f"expected one {name} executable in {target_dir}")
    return executables[0]


def build_benchmark(root, env=None, host=None):
    target_dir = root / "target"
    command = [
        "cargo",
        "bench",
        "--locked",
        "--no-run",
        "--bench",
        "instructions",
        "--features",
        FEATURE,
        "--config",
        "profile.bench.strip=false",
        "--target-dir",
        str(target_dir),
        "--message-format=json-render-diagnostics",
    ]
    if host:
        command.extend(["--target", host])
    output = subprocess.check_output(command, cwd=root, env=env)
    return bench_executable(output, "instructions", target_dir)


def build(pair: Pair) -> tuple[Path, Path]:
    env = build_environment(pair.toolchain)
    if _settings(pair.base, env) != _settings(pair.candidate, env):
        raise ValueError("incompatible Cargo profiles or configuration")
    version = subprocess.check_output(["rustc", "-vV"], env=env, text=True)
    host = re.search(r"^host: (\S+)$", version, flags=re.MULTILINE)
    if not host or f"release: {pair.toolchain}" not in version.splitlines():
        raise ValueError(f"expected rustc {pair.toolchain} with a host target")
    return (
        build_benchmark(pair.base.path, env, host[1]),
        build_benchmark(pair.candidate.path, env, host[1]),
    )
