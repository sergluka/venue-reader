mod codec;
#[path = "../common/mod.rs"]
mod common;
mod documents;
mod lsp;

use std::hint::black_box;

type Check = Box<dyn FnOnce()>;
type Prepared = Box<dyn FnOnce() -> Check>;

fn operation<T: 'static>(
    run: impl FnOnce() -> T + 'static,
    check: impl FnOnce(T) + 'static,
) -> Prepared {
    Box::new(move || {
        let output = black_box(run());
        Box::new(move || check(output))
    })
}

// Callgrind toggles collection at this symbol in the optimized binary.
#[inline(never)]
#[no_mangle]
pub fn venue_reader_measure(work: Prepared) -> Check {
    black_box(work)()
}

fn corpus_info(bytes: &[u8]) {
    let rows = bytes.split_inclusive(|byte| *byte == b'\n').count();
    println!(
        "{rows} {} {:016x}",
        bytes.len(),
        xxhash_rust::xxh3::xxh3_64(bytes)
    );
}

fn corpus_lines(lines: impl IntoIterator<Item = impl AsRef<[u8]>>) {
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend_from_slice(line.as_ref());
        bytes.push(b'\n');
    }
    corpus_info(&bytes);
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    // Cargo appends --bench after the optional benchmark filter.
    let smoke = match args.as_slice() {
        [] => true,
        [flag] => matches!(flag.as_str(), "--bench" | "--nocapture"),
        [filter, flag] => !filter.starts_with('-') && flag == "--bench",
        _ => false,
    };
    if smoke {
        venue_reader_measure(codec::prepare("heartbeat", 200))();
        return;
    }
    let (case, size, verify) = match args.as_slice() {
        [case, size] => (case.as_str(), size, false),
        [case, size, flag] if flag == "--verify" => (case.as_str(), size, true),
        _ => panic!("expected <case> <size> [--verify]"),
    };
    let size = size.parse().expect("record count");
    let work = if case == "empty" {
        operation(|| (), |_| {})
    } else if let Some(mode) = case.strip_prefix("records-") {
        documents::records(mode, size)
    } else if let Some(kind) = case.strip_prefix("diagnostics-") {
        documents::diagnostics(kind, size, verify)
    } else if let Some(kind) = case.strip_prefix("fix-all-") {
        documents::fix_all(kind, size, verify)
    } else {
        codec::prepare(case, size)
    };
    let check = venue_reader_measure(work);
    check();
}
