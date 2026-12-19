use gungraun::prelude::*;
use gungraun::{Callgrind, EntryPoint};
use std::env;

#[binary_benchmark]
fn stage() -> gungraun::Command {
    gungraun::Command::new(env::var_os("VR_INSTRUCTION_BINARY").expect("benchmark executable"))
        .arg(env::var("VR_INSTRUCTION_CASE").expect("case"))
        .arg(env::var("VR_INSTRUCTION_SIZE").expect("record count"))
        .build()
}

binary_benchmark_group!(name = instructions, benchmarks = [stage]);

fn main() {
    // cargo test --all-targets starts harness-free benchmarks without a workload.
    if env::args_os().len() > 1 {
        run();
    }
}

fn run() {
    main!(
        config = BinaryBenchmarkConfig::default()
            .pass_through_env("VALGRIND_LIB")
            .tool(
                Callgrind::with_args(["cache-sim=no"])
                    .entry_point(EntryPoint::Custom("venue_reader_measure".into()))
            ),
        binary_benchmark_groups = instructions
    );
    main();
}
