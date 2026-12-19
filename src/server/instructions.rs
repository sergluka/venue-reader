//! Synchronous entry points for the instruction benchmarks.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use lsp_types::Uri;
use serde_json::{json, Value};

use super::diagnostics::instructions as diagnostics;
pub use super::diagnostics::instructions::{observe, Completion, Findings};
use super::dispatch::{Dispatched, Notices, Snapshot};
use super::{external, ServerState};

pub const URI: &str = "file:///instructions.fix";

pub fn initialize(route: &str) -> Value {
    json!({"capabilities":{
        "workspace":{
            "workspaceEdit":{"documentChanges":true},
            "applyEdit":matches!(route, "discovery" | "command")
        },
        "textDocument":{"codeAction":{
            "codeActionLiteralSupport":{"codeActionKind":{"valueSet":["source.fixAll"]}},
            "dataSupport":route == "resolve",
            "resolveSupport":{"properties":["edit"]}
        }}
    }})
}

pub fn open(text: &str) -> Value {
    json!({"textDocument":{"uri":URI,"version":1,"languageId":"fix","text":text}})
}

fn document(route: &str, text: &str) -> (ServerState, Uri) {
    let (sender, _receiver) = crossbeam_channel::unbounded::<lsp_server::Message>();
    let mut state = ServerState::with_loader(sender, external::Loader::start());
    state.on_initialize(&initialize(route));
    state.on_did_open(open(text));
    settle(&mut state);
    (state, URI.parse().unwrap())
}

fn settle(state: &mut ServerState) {
    while let Some(batch) = state.config.pending.as_mut() {
        let report = state
            .loader
            .reports
            .recv_timeout(Duration::from_secs(60))
            .unwrap();
        // Profiling can exhaust the interactive deadline before setup even starts.
        batch.started = std::time::Instant::now();
        state.on_configuration_report(report);
        assert!(state.fatal.is_none(), "{:?}", state.fatal);
    }
}

pub fn request() -> Value {
    let start = json!({"line":0,"character":0});
    json!({"textDocument":{"uri":URI},"range":{"start":start,"end":start},
        "context":{"diagnostics":[],"only":["source.fixAll"],"triggerKind":1}})
}

pub fn prepare_fix(route: &str, text: &str) -> impl FnOnce() -> (Vec<u8>, Snapshot) {
    let (mut state, _) = document(route, text);
    let actions = state.code_action_task_prepared(serde_json::from_value(request()).unwrap());
    let dispatched = match (route, actions) {
        ("eager" | "discovery", task) => task,
        ("resolve", Dispatched::Task(snapshot, run)) => {
            let actions = run(&snapshot, &mut Notices::collecting()).unwrap();
            state.code_action_resolve_task_owned(actions[0].clone())
        }
        ("command", Dispatched::Background(task)) => {
            let bytes = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap();
            let actions: Value = serde_json::from_slice(&bytes).unwrap();
            state.execute_repair_command(
                serde_json::from_value(actions[0]["command"].clone()).unwrap(),
            )
        }
        _ => panic!("unexpected Fix All dispatch for {route}"),
    };
    let Dispatched::Background(task) = dispatched else {
        panic!("expected a background task for {route}");
    };
    move || {
        let bytes = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap();
        (bytes, task.snapshot)
    }
}

pub fn before_edit(text: &str) -> (String, Value) {
    let first = text.lines().next().unwrap();
    let previous = format!("#{}", &text[first.len()..]);
    let change = json!({"textDocument":{"uri":URI,"version":2},
        "contentChanges":[{"range":{"start":{"line":0,"character":0},
            "end":{"line":0,"character":1}},"text":first}]});
    (previous, change)
}

fn snapshot(mode: &str, text: &str, validate: bool) -> (Uri, Snapshot, usize) {
    let edit = (mode == "edited").then(|| before_edit(text));
    let input = edit.as_ref().map_or(text, |(previous, _)| previous);
    let (mut state, uri) = document("", input);
    let cap = state
        .effective_config(&uri)
        .unwrap()
        .limits
        .diagnostics_per_document;
    let snapshot = state.snapshot_for(&uri).unwrap();
    assert_eq!(snapshot.population.count(), 0);
    if mode == "warm" || edit.is_some() {
        if validate {
            // Warm a viewport before the first full walk, then invalidate one of its lines.
            for line in snapshot.lines.iter().take(32) {
                snapshot.analysis(line);
            }
            drop(diagnostics::prepare(
                uri.clone(),
                snapshot.clone(),
                cap,
                false,
            )());
        } else {
            snapshot.records(&AtomicBool::new(false)).for_each(drop);
        }
    }
    let Some((_, change)) = edit else {
        return (uri, snapshot, cap);
    };
    let previous_context = snapshot.ctx.clone();
    drop(snapshot);
    state.on_did_change(change);
    settle(&mut state);
    let edited = state.snapshot_for(&uri).unwrap();
    assert_eq!(edited.version, 2);
    assert_eq!(
        &*edited.lines[0].bytes,
        text.lines().next().unwrap().as_bytes()
    );
    assert!(edited.lines[0].analysis_if_cached().is_none());
    if validate && !cfg!(feature = "bench-no-line-cache") {
        assert_eq!(
            edited
                .lines
                .iter()
                .filter(|line| line.analysis_if_cached().is_some())
                .count(),
            if std::sync::Arc::ptr_eq(&previous_context, &edited.ctx) {
                edited.lines.len().min(32) - 1
            } else {
                0
            }
        );
    }
    (uri, edited, cap)
}

pub fn prepare_records(
    mode: &str,
    text: &str,
) -> impl FnOnce() -> (Vec<(u32, u32, usize)>, Snapshot) {
    assert!(matches!(mode, "cold" | "warm" | "edited"));
    let (_, snapshot, _) = snapshot(mode, text, false);
    move || {
        let bounds = snapshot
            .records(&AtomicBool::new(false))
            .map(|record| (record.first.raw(), record.last.raw(), record.bytes.len()))
            .collect();
        (bounds, snapshot)
    }
}

pub fn prepare_diagnostics(mode: &str, text: &str) -> impl FnOnce() -> Findings {
    assert!(matches!(mode, "cold" | "edited" | "render"));
    let (uri, snapshot, cap) = snapshot(mode, text, true);
    diagnostics::prepare(uri, snapshot, cap, mode == "render")
}
