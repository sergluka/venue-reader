# Contributing

Use the [bug report form](https://github.com/sergluka/venue-reader/issues/new?template=bug_report.yml)
for reproducible failures. Include server/client versions, operating system,
installation method, expected/actual behavior and a minimal synthetic example.
Discuss substantial changes in an issue before implementation.

Protocol behavior, dictionaries and tests must come from public specifications
or independently created synthetic data. Include source links. Do not submit
private logs or dictionaries, even with names and values removed.
The server must remain independent of editor identity; adapt to advertised LSP
capabilities.

Report suspected vulnerabilities using the [security policy](SECURITY.md).
Debug and trace output can contain document contents; do not attach it by default.

Run the source checks before submitting a change:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
ruff check tools
python3 -m unittest discover -s tools
```

Run `cargo deny check` after dependency changes and refresh the dependency
notices.

Keep affected README/wiki documentation consistent with current behavior.
The [contributor reference](https://github.com/sergluka/venue-reader/wiki/Contributing)
covers pull-request preparation, documentation tests and dependency notices.

## Check instruction counts

### Local prerequisites

Run this optional check on Linux (tested on x86-64). You need the following
tools on your `PATH`.

- Valgrind with the Callgrind tool
- GNU `nm` from Binutils
- Git and Python 3.11 or later
- rustup, Cargo and the Rust version pinned in [rust-toolchain.toml](rust-toolchain.toml)
- `gungraun-runner` 0.20.1, matching the [benchmark package](tools/instructions/Cargo.toml)

Install the runner once, then verify the profiling tools.

```sh
cargo install --locked gungraun-runner --version 0.20.1
valgrind --tool=callgrind --help > /dev/null
nm --version
gungraun-runner --version
```

### Run locally

Run one of these commands from the repository root. Use trusted revisions
only. Cargo runs build scripts from both source trees.

```sh
python3 tools/check_instructions.py
python3 tools/check_instructions.py --case fix-all-dense --size 100000
python3 tools/check_instructions.py --base master --candidate HEAD
```

By default the command compares the merge base of HEAD and local master
with current files, including uncommitted changes and non-ignored new
source files. Both builds use the invoking checkout's pinned Rust version,
fixtures and benchmark adapters. Each uses its own lockfile and dictionaries.
The tool can add the measurement hooks to compatible older revisions in
temporary directories. An incompatible source layout, profile or compiler
override can invalidate the comparison.

The `rules-*` and `analysis-limit` cases require both revisions to expose the same
built-in rule IDs in the order expected by the benchmark. Adding, removing,
renaming or reordering a rule invalidates these cases across that change.
Update the coverage assertion and fixtures together when the registry changes.

The full run builds two optimized binaries and can take several minutes.
Use `--case` with an exact name from [cases.txt](tools/instructions/cases.txt)
or `--size` with a logical record count. Combining them selects their
intersection. A filtered report is marked `PARTIAL`. Focused batches use 200
records. Document cases use 10,000 and 100,000 records. Multiline DATA can
make the physical line count larger.

The command checks corpus hashes, expected results and relevant LSP
exchanges separately. Each row measures Callgrind instruction reads (Ir)
for one synchronous operation and shows totals and Ir per record.
No quiet host or CPU pinning is required. Measure latency separately.

An increase above 1% triggers two more pairs for that row. The displayed
pair has the median percentage change. If either side's maximum exceeds
its minimum by more than 1%, the row is `UNSTABLE`. The process exits
with 0 for a pass, 1 for a confirmed regression and 2 for an invalid,
incomplete or unstable comparison. Exit 2 takes precedence. Check the
whole table for regressions even when another row fails validation.

### Run manually on GitHub

Open **Actions → Instruction-count benchmarks → Run workflow** and select
a trusted branch. Leave the case blank and size set to `all` for the full
suite. The same filters apply to every job.

Linux x86-64, macOS Intel, macOS Apple Silicon and Windows x86-64 each
build the selected commit and verify the workloads without a profiler.
To repeat this check locally with Python and Rust, run
`python3 tools/check_instructions.py --verify-only` from the checkout.

A separate Linux job compares instruction counts against the merge base
with `origin/master`. If that is the selected commit, it uses the first
parent instead. Set `base` to a trusted commit SHA, tag or `origin/branch`
to override the baseline. This input applies only to the Linux comparison.
Each job writes its results to the run summary. Pushes and pull requests
do not trigger this workflow.

## Review JSON response snapshots

Run the integration suite for the response you changed, for example
`cargo test --locked --test decode`. A mismatch fails the test and shows the
JSON diff. Locally, insta writes a pending `.snap.new` beside the accepted
fixture in `tests/snapshots/`.

Compare each change with the intended LSP contract. Use `cargo insta review`
to accept or reject it, then rerun the suite and commit the accepted `.snap`
files with the tests. The review command was tested with cargo-insta 1.42.2
and insta 1.49.0. Running the tests only requires Cargo and the crate dependencies.
