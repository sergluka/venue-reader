"""Compare the server's instruction counts on two isolated source snapshots."""

import argparse
import json
import os
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path

import instruction_snapshots as snapshots

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "tools/instructions"
LIMIT = Fraction(101, 100)
RUNNER = "0.20.1"
SYMBOL = "venue_reader_measure"


@dataclass(frozen=True)
class Case:
    name: str
    size: int
    lines: int
    length: int
    digest: str


def manifest(path=PACKAGE / "cases.txt"):
    cases = []
    for line in path.read_text().splitlines():
        name, size, lines, length, digest = line.split()
        cases.append(Case(name, int(size), int(lines), int(length), digest))
    if not cases or len({(case.name, case.size) for case in cases}) != len(cases):
        raise ValueError("empty or duplicate case in manifest")
    return cases


def select(cases, name, size):
    selected = [
        case
        for case in cases
        if (name is None or name == case.name) and (size is None or size == case.size)
    ]
    if not selected:
        raise ValueError(
            f"no matching cases for --case {name} --size {size} (see {PACKAGE}/cases.txt)"
        )
    return selected


def output(command, **kwargs):
    process = subprocess.run(command, check=False, capture_output=True, text=True, **kwargs)
    if process.returncode:
        reason = process.stderr.strip() or process.stdout.strip()
        raise ValueError(f"{command[0]} exited {process.returncode}: {reason[-1200:]}")
    return process.stdout.strip()


def profiler(toolchain):
    target_dir = ROOT / "target/instructions"
    command = [
        "cargo",
        "bench",
        "--locked",
        "--no-run",
        "--bench",
        "profile",
        "--manifest-path",
        str(PACKAGE / "Cargo.toml"),
        "--target-dir",
        str(target_dir),
        "--message-format=json-render-diagnostics",
    ]
    env = snapshots.build_environment(toolchain)
    data = subprocess.check_output(command, cwd=ROOT, env=env)
    return snapshots.bench_executable(data, "profile", target_dir)


def validate(binary, case):
    actual = output([binary, case.name, str(case.size), "--verify"])
    expected = f"{case.lines} {case.length} {case.digest}"
    if actual != expected:
        raise ValueError(f"corpus changed: expected {expected}, got {actual[:120]}")


def count(summary, binary, case, home):
    data = json.loads(summary)
    if (
        data["module_path"] != "profile::instructions::stage"
        or Path(data["output_dir"]) != home / "profile/instructions/stage"
        or data["baselines"] != [None, None]
    ):
        raise ValueError("unexpected benchmark identity, output path or stale baseline")
    (profile,) = data["profiles"]
    if profile["tool"] != "Callgrind":
        raise ValueError("Callgrind result required")
    total = profile["data"]["total"]["metrics"]["Ir"]["values"]["new"]
    if type(total) is not int or total <= 0:
        raise ValueError("missing or nonpositive instruction count")
    seen = set()
    measured = []
    for part in profile["data"]["parts"]:
        run = part["tool_run"]["new"]
        if run["command"] != f"{binary} {case.name} {case.size}":
            raise ValueError("profile does not match the selected executable and case")
        identity = (run["pid"], run["thread"], run["part"])
        if any(type(field) is not int or field < 0 for field in identity) or identity in seen:
            raise ValueError(f"invalid or duplicate Callgrind part: {identity}")
        seen.add(identity)
        value = part["metrics"]["Ir"]["values"]["new"]
        if type(value) is not int or value < 0:
            raise ValueError(f"invalid instruction count for Callgrind part {identity}")
        if value:
            measured.append((run["thread"], value))
    if measured != [(1, total)]:
        raise ValueError(f"unexpected per-thread instruction counts: {measured}")
    return total


def measure(driver, binary, case, home):
    home.mkdir()
    env = {key: value for key, value in os.environ.items() if not key.startswith("GUNGRAUN_")}
    env.update(
        VR_INSTRUCTION_BINARY=str(binary),
        VR_INSTRUCTION_CASE=case.name,
        VR_INSTRUCTION_SIZE=str(case.size),
    )
    summary = output(
        [
            driver,
            "--bench",
            "--output-format=json",
            "--home",
            home,
            "--callgrind-args=--separate-threads=yes",
        ],
        env=env,
        cwd=ROOT,
    )
    return count(summary, binary, case, home)


@dataclass(frozen=True)
class Attempt:
    base: int
    candidate: int

    @property
    def ratio(self):
        return Fraction(self.candidate, self.base)


def verdict(attempts):
    middle = sorted(attempts, key=lambda pair: pair.ratio)[len(attempts) // 2]
    # The same revision varying by more than the tolerance invalidates the comparison.
    for values in ([pair.base for pair in attempts], [pair.candidate for pair in attempts]):
        if Fraction(max(values), min(values)) > LIMIT:
            return middle, "UNSTABLE"
    return middle, "REGRESSION" if middle.ratio > LIMIT else "PASS"


def compare(case, binaries, driver, folder):
    attempts = []
    try:
        for binary in binaries:
            validate(binary, case)
        for index in range(3):
            values = [
                measure(driver, binary, case, folder / f"{index}-{side}")
                for side, binary in enumerate(binaries)
            ]
            attempts.append(Attempt(*values))
            if index == 0 and attempts[0].ratio <= LIMIT:
                break
        return attempts, None
    except (OSError, ValueError, KeyError, TypeError) as error:
        return attempts, str(error)


def report(case, result):
    attempts, error = result
    label = f"{case.name:26} {case.size:>7} {case.lines:>7} {case.length:>9}"
    if error is not None:
        print(f"{label}  INVALID  {error}", flush=True)
        status = 2
    else:
        pair, outcome = verdict(attempts)
        delta = pair.candidate - pair.base
        print(
            f"{label} {pair.base:>12} {pair.candidate:>12} {delta:>+12}"
            f" {float(pair.ratio - 1):>+9.4%} {pair.base / case.size:>11.2f}"
            f" {pair.candidate / case.size:>14.2f}  1%  {outcome}",
            flush=True,
        )
        status = {"PASS": 0, "REGRESSION": 1, "UNSTABLE": 2}[outcome]
    if len(attempts) > 1 or (attempts and error):
        for index, pair in enumerate(attempts, 1):
            print(f"  pair {index}: {pair.base} -> {pair.candidate} ({float(pair.ratio - 1):+.5%})")
    return status


def verify_cases(selected):
    print("Native verification only (no instruction counts)", flush=True)
    binary = snapshots.build_benchmark(ROOT)
    status = 0
    for case in selected:
        try:
            validate(binary, case)
        except (OSError, ValueError) as error:
            print(f"{case.name} {case.size}  INVALID  {error}", flush=True)
            status = 2
        else:
            print(f"{case.name} {case.size}  PASS", flush=True)
    return status


def run(args, folder):
    cases = manifest()
    selected = select(cases, args.case, args.size)
    scope = "FULL"
    if args.case is not None or args.size is not None:
        scope = f"PARTIAL case={args.case or '*'} size={args.size or '*'}"
    print(f"{scope}  {len(selected)}/{len(cases)} cases", flush=True)
    if args.verify_only:
        return verify_cases(selected)
    for name in ("valgrind", "gungraun-runner"):
        version = output([name, "--version"])
        if name == "gungraun-runner" and version != f"gungraun-runner {RUNNER}":
            raise ValueError(f"need gungraun-runner {RUNNER}, found {version}")
        print(version)
    pair = snapshots.prepare(ROOT, folder, args.base, args.candidate)
    print(f"Rust {pair.toolchain}   harness {pair.harness_hash}")
    print(f"Base      {pair.base.revision}  {pair.base.source_hash}")
    print(f"Candidate {pair.candidate.revision}  {pair.candidate.source_hash}", flush=True)
    driver = profiler(pair.toolchain)
    binaries = snapshots.build(pair)
    for binary in binaries:
        symbols = output(["nm", "--defined-only", binary]).splitlines()
        if sum(line.endswith(" " + SYMBOL) for line in symbols) != 1:
            raise ValueError(f"expected exactly one {SYMBOL} symbol in {binary}")
    print(
        "Case                       Records   Lines     Bytes      Base Ir Candidate Ir"
        "        Delta    Change   Base Ir/n Candidate Ir/n Max  Result",
        flush=True,
    )
    status = 0
    with ThreadPoolExecutor(max_workers=3) as pool:
        jobs = {}
        for case in selected:
            directory = Path(tempfile.mkdtemp(dir=folder))
            jobs[case] = pool.submit(compare, case, binaries, driver, directory)
        for case, job in jobs.items():
            try:
                result = job.result()
            except Exception as error:  # noqa: BLE001 - Keep other rows after a worker crash.
                result = [], f"{type(error).__name__}: {error}"
            status = max(status, report(case, result))
    return status


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", help="base revision (default: merge base of HEAD and master)")
    parser.add_argument("--candidate", help="candidate revision (default: working tree)")
    parser.add_argument(
        "--verify-only", action="store_true", help="verify this checkout without profiling"
    )
    parser.add_argument("--case", help=f"exact case id from {PACKAGE}/cases.txt")
    parser.add_argument("--size", type=int, help="logical record count")
    try:
        args = parser.parse_args()
        if args.verify_only and (args.base is not None or args.candidate is not None):
            parser.error("--verify-only checks the current checkout without --base or --candidate")
        with tempfile.TemporaryDirectory(prefix="venue-reader-instructions-") as directory:
            return run(args, Path(directory).resolve())
    except Exception as error:  # noqa: BLE001 - Reserve exit 1 for confirmed regressions.
        print(f"Invalid comparison: {type(error).__name__}: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
