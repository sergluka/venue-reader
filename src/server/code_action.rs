//! Shared range repairs and explicit whole-document fix-all actions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lsp_server::{ErrorCode, ResponseError};
use lsp_types::{
    CodeActionKind, CodeActionParams, CodeActionTriggerKind, ExecuteCommandParams, MessageType,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config_pull::request_failed;
use super::diagnostics::render;
use super::dispatch::{BackgroundEvent, BackgroundResult, BackgroundTask, Dispatched, Snapshot};
use super::execute_command::REPAIR_DATA_LENGTH;
use super::ServerState;
use crate::codec::ByteOffset;
use crate::document::{byte_to_position, Columns, DocumentRecord, LineNo, LineRange};
use crate::rules::{
    data_length,
    repair::{repair_line, repair_line_at, RepairError, FIX_ALL_TITLE},
    Edit,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActionData {
    action: String,
    uri: lsp_types::Uri,
    version: i32,
    lifetime: u64,
    repair_generation: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RepairCommand {
    stamp: ActionData,
    occurrence: Option<Occurrence>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Occurrence {
    record: u32,
    offset: u32,
}

impl ActionData {
    fn command(&self, title: &str, occurrence: Option<Occurrence>) -> Value {
        json!({"title": title, "command": REPAIR_DATA_LENGTH,
            "arguments": [RepairCommand { stamp: self.clone(), occurrence }]})
    }

    fn current(&self, state: &ServerState) -> bool {
        state
            .docs
            .get(&self.uri)
            .is_some_and(|doc| doc.version == self.version)
            && state.config.lifetimes.get(&self.uri) == Some(&self.lifetime)
            && state
                .config
                .documents
                .get(&self.uri)
                .is_some_and(|doc| doc.repair_generation == self.repair_generation)
    }
}

impl ServerState {
    pub(super) fn code_action_task_prepared(&mut self, mut params: CodeActionParams) -> Dispatched {
        if !self.client.takes_actions {
            return Dispatched::Now(Ok(json!([])));
        }
        let cap = self
            .effective_config(&params.text_document.uri)
            .unwrap_or(&self.config.base)
            .limits
            .range_lines;
        let Some(mut snapshot) = self.snapshot_for(&params.text_document.uri) else {
            return Dispatched::Now(Ok(json!([])));
        };
        let uri = &params.text_document.uri;
        let stamp = ActionData {
            action: "fixAll".into(),
            uri: uri.clone(),
            version: snapshot.version,
            lifetime: self.config.lifetimes[uri],
            repair_generation: self.config.documents[uri].repair_generation,
        };
        let guard = if self.client.applies_repairs && snapshot.rules.repairs_data() {
            Some(stamp.clone())
        } else {
            if snapshot.rules.repairs_data() {
                snapshot.rules = Arc::new(snapshot.rules.without_data_repairs());
            }
            None
        };
        params.context.diagnostics = Vec::new();
        let source = wants_fix_all(&params);
        let eager = source
            && (!self.client.defers_action_edits || guard.is_some())
            && params.context.only.is_some()
            && params.context.trigger_kind != Some(CodeActionTriggerKind::Automatic);
        if eager {
            return Dispatched::Background(BackgroundTask {
                method: super::method::CODE_ACTION,
                title: FIX_ALL_TITLE,
                uri: params.text_document.uri.clone(),
                snapshot,
                work_done: params.work_done_progress_params.work_done_token.clone(),
                partial: None,
                repair_range_lines: wants_range(&params).then_some(cap),
                run: Box::new(move |snapshot, cancelled, emit| {
                    all_actions_guarded(&params, cap, snapshot, cancelled, emit, guard.as_ref())
                }),
            });
        }
        let aggregate = source.then(|| {
            let disabled = if !snapshot.rules.has_repairs() {
                Some("No automatic repair rules are enabled")
            } else if !self.client.defers_action_edits && guard.is_none() {
                Some("This client cannot resolve fix-all edits; request source.fixAll explicitly")
            } else {
                None
            };
            if let Some(reason) = disabled {
                return self.client.disabled_actions.then(|| json!({
                    "title": FIX_ALL_TITLE,
                    "kind": CodeActionKind::SourceFixAll,
                    "disabled": { "reason": reason },
                }));
            }
            if let Some(guard) = &guard {
                return Some(json!({
                    "title": FIX_ALL_TITLE, "kind": CodeActionKind::SourceFixAll,
                    "command": guard.command(FIX_ALL_TITLE, None),
                }));
            }
            Some(json!({"title": FIX_ALL_TITLE, "kind": CodeActionKind::SourceFixAll, "data": stamp}))
        }).flatten();
        let range = wants_range(&params)
            .then(|| requested_lines(&params, cap, &snapshot))
            .flatten()
            .filter(|range| !range.is_empty());
        let cold = range.is_some_and(|range| {
            if let Some(index) = snapshot.record_index.cached_range(range, &snapshot.lines) {
                snapshot.record_index = index;
                false
            } else {
                true
            }
        });
        let uri = params.text_document.uri.clone();
        let work_done = params.work_done_progress_params.work_done_token.clone();
        let collect = move |snapshot: &Snapshot,
                            cancelled: &AtomicBool,
                            warn: &mut dyn FnMut(String)| {
            let mut actions =
                match range_actions_guarded(&params, cap, snapshot, cancelled, guard.as_ref()) {
                    Err(RepairError::Unsafe(message))
                        if params.context.trigger_kind
                            == Some(CodeActionTriggerKind::Automatic) =>
                    {
                        warn(message);
                        Vec::new()
                    }
                    result => result.map_err(repair_error)?,
                };
            actions.extend(aggregate);
            Ok(Value::Array(actions))
        };
        if cold {
            return Dispatched::Background(BackgroundTask {
                method: super::method::CODE_ACTION,
                title: "Find FIX quick fixes",
                uri,
                snapshot,
                work_done,
                partial: None,
                repair_range_lines: Some(cap),
                run: Box::new(move |snapshot, cancelled, emit| {
                    let actions = collect(snapshot, cancelled, &mut |message| {
                        emit(BackgroundEvent::LogError(message))
                    })?;
                    Ok(serde_json::to_vec(&actions).expect("JSON actions serialize"))
                }),
            });
        }
        Dispatched::Task(
            snapshot,
            Box::new(move |snapshot, notices| {
                collect(snapshot, &AtomicBool::new(false), &mut |message| {
                    notices.log(MessageType::Error, &message)
                })
            }),
        )
    }

    pub(super) fn code_action_resolve_task_owned(&mut self, action: Value) -> Dispatched {
        let data = match action_data(&action) {
            Ok(data) => data,
            Err(error) => return Dispatched::Now(Err(error)),
        };
        if !data.current(self) {
            return Dispatched::Now(Err(super::content_modified(
                super::method::CODE_ACTION_RESOLVE,
                "the document or repair configuration has changed",
            )));
        }
        let Some(mut snapshot) = self.snapshot_for(&data.uri) else {
            return Dispatched::Now(Err(super::content_modified(
                super::method::CODE_ACTION_RESOLVE,
                "the document is unavailable",
            )));
        };
        snapshot.rules = Arc::new(snapshot.rules.without_data_repairs());
        if action.get("edit").is_some() {
            return Dispatched::Now(Ok(action));
        }
        Dispatched::Background(BackgroundTask {
            method: super::method::CODE_ACTION_RESOLVE,
            title: FIX_ALL_TITLE,
            uri: data.uri.clone(),
            snapshot,
            work_done: None,
            partial: None,
            repair_range_lines: None,
            run: Box::new(move |snapshot, cancelled, emit| {
                let mut output = serde_json::to_vec(&action).expect("JSON action serializes");
                output.pop();
                output.extend_from_slice(b",\"edit\":");
                write_workspace_edit(&data.uri, snapshot, cancelled, emit, &mut output, None)?;
                output.push(b'}');
                Ok(output)
            }),
        })
    }
    pub(super) fn execute_repair_command(&mut self, params: ExecuteCommandParams) -> Dispatched {
        let [argument] = params.arguments.as_deref().unwrap_or_default() else {
            return Dispatched::Now(Err(invalid_command()));
        };
        let Ok(command) = serde_json::from_value::<RepairCommand>(argument.clone()) else {
            return Dispatched::Now(Err(invalid_command()));
        };
        if !self.client.applies_repairs || command.stamp.action != "fixAll" {
            return Dispatched::Now(Err(invalid_command()));
        }
        let stamp = command.stamp;
        if !stamp.current(self) {
            return Dispatched::Now(Err(super::content_modified(
                REPAIR_DATA_LENGTH,
                "the document or repair configuration has changed",
            )));
        }
        let uri = stamp.uri;
        let snapshot = self.snapshot_for(&uri).expect("current document");
        if !snapshot.rules.repairs_data() {
            return Dispatched::Now(Err(request_failed("DATA length repairs are disabled")));
        }
        Dispatched::Background(BackgroundTask {
            method: REPAIR_DATA_LENGTH,
            title: "Repair FIX data",
            uri: uri.clone(),
            snapshot,
            work_done: params.work_done_progress_params.work_done_token,
            partial: None,
            repair_range_lines: None,
            run: Box::new(move |snapshot, cancelled, emit| {
                if let Some(target) = command.occurrence {
                    let record = snapshot
                        .record_containing(LineNo::new(target.record), cancelled)
                        .filter(|record| record.first.raw() == target.record)
                        .ok_or_else(|| {
                            if cancelled.load(Ordering::Relaxed) {
                                repair_error(RepairError::Cancelled)
                            } else {
                                invalid_command()
                            }
                        })?;
                    let at = ByteOffset::new(target.offset);
                    if record.analysis_if_cached().is_some_and(|analysis| {
                        matches!(&*analysis, crate::codec::LineAnalysis::Skipped(_))
                    }) {
                        return Err(request_failed(
                            "The selected record exceeds the analysis limit",
                        ));
                    }
                    let analysis = crate::ctx::analyze(&record.bytes, &snapshot.ctx);
                    let measured = analysis.message().is_some_and(|message| {
                        message
                            .data_length_issues
                            .iter()
                            .any(|issue| issue.range.start == at && issue.cause.is_measured())
                    });
                    if !measured {
                        return Err(super::content_modified(
                            REPAIR_DATA_LENGTH,
                            "the measured mismatch is unavailable",
                        ));
                    }
                    let repair = repair_line_at(
                        &record.bytes,
                        Some(&analysis),
                        &snapshot.ctx,
                        &snapshot.rules,
                        &snapshot.names,
                        cancelled,
                        Some(at),
                    )
                    .map_err(repair_error)?
                    .filter(|repair| {
                        repair
                            .diags
                            .iter()
                            .any(|diag| diag.rule == data_length::ID && diag.start == at)
                    })
                    .ok_or_else(|| request_failed("The selected DATA length cannot be repaired"))?;
                    let edits =
                        record_edits(&repair.edits, &record, snapshot).map_err(repair_error)?;
                    return Ok(serde_json::to_vec(&json!({"label": "Fix DATA length", "edit": {"documentChanges": [{
                        "textDocument": {"uri": uri, "version": snapshot.version}, "edits": edits
                    }]}})).expect("workspace edit serializes"));
                }
                let mut output = br#"{"label":"Fix all","edit":"#.to_vec();
                if matches!(
                    write_workspace_edit(&uri, snapshot, cancelled, emit, &mut output, None)?,
                    WorkspaceEditOutcome::Written
                ) {
                    output.push(b'}');
                    Ok(output)
                } else {
                    Ok(b"null".to_vec())
                }
            }),
        })
    }
}

fn invalid_command() -> ResponseError {
    ResponseError {
        code: ErrorCode::InvalidParams as i32,
        message: "Expected a DATA repair command issued by the server".into(),
        data: None,
    }
}

pub(super) fn validate_action(action: &Value) -> Result<(), ResponseError> {
    action_data(action).map(|_| ())
}

fn action_data(action: &Value) -> Result<ActionData, ResponseError> {
    action
        .get("data")
        .cloned()
        .and_then(|data| serde_json::from_value::<ActionData>(data).ok())
        .filter(|data| {
            data.action == "fixAll"
                && action.get("kind").and_then(Value::as_str) == Some("source.fixAll")
                && action.get("title").is_some_and(Value::is_string)
                && action.get("command").is_none()
                && action.get("disabled").is_none()
        })
        .ok_or_else(|| ResponseError {
            code: ErrorCode::InvalidParams as i32,
            message: "codeAction/resolve requires a fix-all action returned by this server".into(),
            data: None,
        })
}

fn repair_error(error: RepairError) -> ResponseError {
    match error {
        RepairError::Cancelled => ResponseError {
            code: ErrorCode::RequestCanceled as i32,
            message: "repair cancelled".into(),
            data: None,
        },
        RepairError::Unsafe(message) => request_failed(message),
    }
}

#[cfg(test)]
fn range_actions(
    params: &CodeActionParams,
    cap: usize,
    snapshot: &Snapshot,
    cancelled: &AtomicBool,
) -> Result<Vec<Value>, RepairError> {
    range_actions_guarded(params, cap, snapshot, cancelled, None)
}

fn range_actions_guarded(
    params: &CodeActionParams,
    cap: usize,
    snapshot: &Snapshot,
    cancelled: &AtomicBool,
    guard: Option<&ActionData>,
) -> Result<Vec<Value>, RepairError> {
    let invoked = params.context.trigger_kind != Some(CodeActionTriggerKind::Automatic);
    if !wants_range(params) {
        return Ok(Vec::new());
    }
    let Some(lines) = requested_lines(params, cap, snapshot) else {
        return if invoked {
            Err(RepairError::Unsafe(format!(
                "selection is over {cap} lines; select fewer and try again"
            )))
        } else {
            Ok(Vec::new())
        };
    };
    let mut actions = Vec::new();
    let mut previous_last = None;
    for number in lines.lines() {
        if previous_last.is_some_and(|last| number <= last) {
            continue;
        }
        let record = snapshot
            .record_containing(number, cancelled)
            .ok_or(RepairError::Cancelled)?;
        previous_last = Some(record.last);
        let cached = record.analysis_if_cached();
        let repair_with = |rules| {
            repair_line(
                &record.bytes,
                cached.as_deref(),
                &snapshot.ctx,
                rules,
                &snapshot.names,
                cancelled,
            )
        };
        let Some(mut repair) = repair_with(&snapshot.rules)? else {
            continue;
        };
        let attached = |diagnostics: &[crate::rules::Diag]| {
            render(
                &diagnostics
                    .iter()
                    .map(|diag| (record.first, diag))
                    .collect::<Vec<_>>(),
                snapshot,
            )
        };
        if repair.diags.iter().any(|diag| diag.rule == data_length::ID) {
            let Some(stamp) = guard else { continue };
            let start = params.range.start.line;
            let rows = start..start.saturating_add(lines.len() as u32);
            let requested =
                |diag: &crate::rules::Diag| rows.contains(&record.locate(diag.start).0.raw());
            let before = actions.len();
            for diag in repair
                .diags
                .iter()
                .filter(|diag| diag.rule == data_length::ID && requested(diag))
            {
                let title = format!("Fix DATA length ({})", diag.message);
                actions.push(json!({
                    "title": title, "kind": CodeActionKind::QuickFix,
                    "diagnostics": attached(std::slice::from_ref(diag)),
                    "isPreferred": true,
                    "command": stamp.command(&title, Some(Occurrence { record: record.first.raw(), offset: diag.start.raw() })),
                }));
            }
            if actions.len() > before {
                continue;
            }
            // Correcting DATA can incidentally clear the original checksum finding.
            let independent_rules = snapshot.rules.without_data_repairs();
            let Some(independent) = repair_with(&independent_rules)? else {
                continue;
            };
            if !independent.diags.iter().any(requested) {
                continue;
            }
            repair = independent;
        }
        actions.push(json!({
            "title": repair.title, "kind": CodeActionKind::QuickFix,
            "diagnostics": attached(&repair.diags),
            "isPreferred": true,
            "edit": { "documentChanges": [{
                "textDocument": { "uri": params.text_document.uri, "version": snapshot.version },
                "edits": record_edits(&repair.edits, &record, snapshot)?,
            }]},
        }));
    }
    Ok(actions)
}

#[cfg(test)]
fn all_actions(
    params: &CodeActionParams,
    cap: usize,
    snapshot: &Snapshot,
    cancelled: &AtomicBool,
    emit: &mut dyn FnMut(BackgroundEvent),
) -> BackgroundResult {
    all_actions_guarded(params, cap, snapshot, cancelled, emit, None)
}

fn all_actions_guarded(
    params: &CodeActionParams,
    cap: usize,
    snapshot: &Snapshot,
    cancelled: &AtomicBool,
    emit: &mut dyn FnMut(BackgroundEvent),
    guard: Option<&ActionData>,
) -> BackgroundResult {
    if cancelled.load(Ordering::Relaxed) {
        return Err(repair_error(RepairError::Cancelled));
    }
    let range =
        range_actions_guarded(params, cap, snapshot, cancelled, guard).map_err(repair_error)?;
    let mut output = serde_json::to_vec(&range).expect("JSON actions serialize");
    if !snapshot.rules.has_repairs() {
        return Ok(output);
    }
    output.pop();
    let before_all = output.len();
    if !range.is_empty() {
        output.push(b',');
    }
    // Retain only the final response buffer while composing the enclosing edit.
    output.extend_from_slice(b"{\"title\":");
    serde_json::to_writer(&mut output, FIX_ALL_TITLE).expect("JSON title serializes");
    output.extend_from_slice(b",\"kind\":");
    serde_json::to_writer(&mut output, &CodeActionKind::SourceFixAll)
        .expect("JSON kind serializes");
    output.extend_from_slice(b",\"edit\":");
    match write_workspace_edit(
        &params.text_document.uri,
        snapshot,
        cancelled,
        emit,
        &mut output,
        Some(before_all),
    )? {
        WorkspaceEditOutcome::Guarded => {
            if let Some(stamp) = guard {
                if !range.is_empty() {
                    output.push(b',');
                }
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "title": FIX_ALL_TITLE, "kind": CodeActionKind::SourceFixAll,
                        "command": stamp.command(FIX_ALL_TITLE, None),
                    }),
                )
                .expect("action serializes");
            }
        }
        WorkspaceEditOutcome::Written => output.push(b'}'),
        WorkspaceEditOutcome::Empty => output.truncate(before_all),
    }
    output.push(b']');
    Ok(output)
}

enum WorkspaceEditOutcome {
    Empty,
    Written,
    Guarded,
}

fn write_workspace_edit(
    uri: &lsp_types::Uri,
    snapshot: &Snapshot,
    cancelled: &AtomicBool,
    emit: &mut dyn FnMut(BackgroundEvent),
    output: &mut Vec<u8>,
    discard_on_data: Option<usize>,
) -> Result<WorkspaceEditOutcome, ResponseError> {
    output.extend_from_slice(b"{\"documentChanges\":[{\"textDocument\":");
    serde_json::to_writer(
        &mut *output,
        &json!({"uri": uri, "version": snapshot.version}),
    )
    .expect("JSON document serializes");
    output.extend_from_slice(b",\"edits\":[");
    let mut output = Some(output);
    let mut first = None;
    let mut previous = None;
    let mut previous_percentage = 0;
    for record in snapshot.records(cancelled) {
        let number = record.first;
        if cancelled.load(Ordering::Relaxed) {
            return Err(repair_error(RepairError::Cancelled));
        }
        if let Some(repair) = repair_line(
            &record.bytes,
            record.analysis_if_cached().as_deref(),
            &snapshot.ctx,
            &snapshot.rules,
            &snapshot.names,
            cancelled,
        )
        .map_err(|error| match error {
            RepairError::Unsafe(message) => {
                request_failed(format!("Line {}: {message}", u64::from(number.raw()) + 1))
            }
            error => repair_error(error),
        })? {
            if let (Some(buffer), Some(prefix_len)) = (output.as_deref_mut(), discard_on_data) {
                if repair.diags.iter().any(|diag| diag.rule == data_length::ID) {
                    // Discovery returns a command but must still reject an unsafe enclosing edit.
                    buffer.truncate(prefix_len);
                    output = None;
                }
            }
            for edit in &repair.edits {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(repair_error(RepairError::Cancelled));
                }
                let start = record.locate(edit.start);
                if let Some(previous) = previous {
                    append_original(output.as_deref_mut(), snapshot, previous, start, cancelled)?;
                }
                if let Some(buffer) = output.as_deref_mut() {
                    if first.is_none() {
                        buffer.extend_from_slice(b"{\"newText\":\"");
                    }
                    append_string_fragment(buffer, &edit.text);
                }
                first.get_or_insert(start);
                previous = Some(record.locate(edit.end));
            }
        }
        let percentage =
            ((u64::from(record.last.raw()) + 1) * 100 / u64::from(snapshot.line_count())) as u32;
        if percentage > previous_percentage {
            emit(BackgroundEvent::Progress {
                percentage,
                phase: "Repairing",
            });
            previous_percentage = percentage;
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(repair_error(RepairError::Cancelled));
    }
    if let (Some(first), Some(last)) = (first, previous) {
        finish_edit(output.as_deref_mut(), snapshot, first, last).map_err(repair_error)?;
    }
    let Some(output) = output else {
        return Ok(WorkspaceEditOutcome::Guarded);
    };
    output.extend_from_slice(b"]}]}");
    Ok(if first.is_some() {
        WorkspaceEditOutcome::Written
    } else {
        WorkspaceEditOutcome::Empty
    })
}

fn finish_edit(
    output: Option<&mut Vec<u8>>,
    snapshot: &Snapshot,
    first: (LineNo, ByteOffset),
    last: (LineNo, ByteOffset),
) -> Result<(), RepairError> {
    let position = |(number, offset)| -> Result<lsp_types::Position, RepairError> {
        let line = snapshot.line(number).expect("repair line exists");
        let column = byte_to_position(line, offset, snapshot.encoding);
        Ok(lsp_types::Position::new(number.raw(), edit_column(column)?))
    };
    let start = position(first)?;
    let end = position(last)?;
    if let Some(output) = output {
        output.extend_from_slice(b"\",\"range\":");
        serde_json::to_writer(&mut *output, &json!({"start": start, "end": end}))
            .expect("JSON range serializes");
        output.push(b'}');
    }
    Ok(())
}

fn append_original(
    mut output: Option<&mut Vec<u8>>,
    snapshot: &Snapshot,
    start: (LineNo, ByteOffset),
    end: (LineNo, ByteOffset),
    cancelled: &AtomicBool,
) -> Result<(), ResponseError> {
    for number in start.0.raw()..=end.0.raw() {
        if cancelled.load(Ordering::Relaxed) {
            return Err(repair_error(RepairError::Cancelled));
        }
        let line = snapshot
            .line(LineNo::new(number))
            .expect("repair line exists");
        let from = if number == start.0.raw() {
            start.1.index()
        } else {
            0
        };
        let to = if number == end.0.raw() {
            end.1.index()
        } else {
            line.bytes.len()
        };
        let text = std::str::from_utf8(&line.bytes[from..to])
            .map_err(|_| request_failed("Cannot include non-UTF-8 text in a fix-all edit"))?;
        if let Some(buffer) = output.as_deref_mut() {
            append_string_fragment(buffer, text);
            if number != end.0.raw() {
                append_string_fragment(
                    buffer,
                    std::str::from_utf8(line.ending()).expect("ASCII ending"),
                );
            }
        }
    }
    Ok(())
}

fn append_string_fragment(output: &mut Vec<u8>, text: &str) {
    // Reuse JSON escaping without allocating the complete replacement string.
    let start = output.len();
    serde_json::to_writer(&mut *output, text).expect("JSON text serializes");
    let end = output.len();
    output.copy_within(start + 1..end - 1, start);
    output.truncate(end - 2);
}

fn includes_kind(requested: &CodeActionKind, offered: &str) -> bool {
    let requested = requested.as_str();
    requested.is_empty()
        || offered == requested
        || offered
            .strip_prefix(requested)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

pub(super) fn wants_fix_all(params: &CodeActionParams) -> bool {
    wants_kind(params, CodeActionKind::SourceFixAll.as_str())
}

fn wants_range(params: &CodeActionParams) -> bool {
    wants_kind(params, CodeActionKind::QuickFix.as_str())
}

fn wants_kind(params: &CodeActionParams, offered: &str) -> bool {
    params
        .context
        .only
        .as_ref()
        .is_none_or(|kinds| kinds.iter().any(|kind| includes_kind(kind, offered)))
}

/// The lines the range covers, or `None` when there are more than `cap`.
///
/// Normalised before it is clamped: a client sending an end past the document
/// would otherwise lose the last line, which is the one the cursor is on.
fn requested_lines(
    params: &CodeActionParams,
    cap: usize,
    snapshot: &Snapshot,
) -> Option<LineRange> {
    let (start, end) = (params.range.start, params.range.end);
    // This normalisation is this handler's, and differs from the inlay one on
    // purpose: `end.line > start.line` is what keeps a cursor at `(n,0)..(n,0)`
    // on line `n`, because an action is about the line the cursor sits on.
    let last = if end.character == 0 && end.line > start.line {
        end.line // a selection ending at the start of a line does not include it
    } else {
        end.line.saturating_add(1)
    };
    let lines = snapshot.line_span(start.line, last);
    (lines.len() <= cap).then_some(lines)
}

fn record_edits(
    edits: &[Edit],
    record: &DocumentRecord<'_>,
    snapshot: &Snapshot,
) -> Result<Vec<Value>, RepairError> {
    if record.first == record.last {
        return as_text_edits(edits, record.first, snapshot);
    }
    let position = |offset| {
        let (number, relative) = record.locate(offset);
        let line = snapshot.line(number).expect("record row exists");
        let character = edit_column(byte_to_position(line, relative, snapshot.encoding))?;
        Ok::<_, RepairError>(lsp_types::Position::new(number.raw(), character))
    };
    edits
        .iter()
        .map(|edit| {
            Ok(json!({
                "range": { "start": position(edit.start)?, "end": position(edit.end)? },
                "newText": edit.text,
            }))
        })
        .collect()
}

/// One line's edits as LSP `TextEdit`s.
///
/// Through `Columns` rather than a sort and a binary search written here: on a
/// malformed line the two edits need not be in spatial order, and the batch
/// walk requires ascending input. This used to re-establish that at the call
/// site, which is exactly what `Columns` exists to stop.
fn as_text_edits(
    edits: &[Edit],
    number: LineNo,
    snapshot: &Snapshot,
) -> Result<Vec<Value>, RepairError> {
    let Some(line) = snapshot.line(number) else {
        return Ok(Vec::new());
    };
    let columns = Columns::of(
        line,
        edits.iter().flat_map(|edit| [edit.start, edit.end]),
        snapshot.encoding,
    );
    edits
        .iter()
        .map(|edit| {
            Ok(json!({
                "range": {
                    "start": { "line": number, "character": edit_column(columns.at(edit.start))? },
                    "end": { "line": number, "character": edit_column(columns.at(edit.end))? },
                },
                "newText": edit.text,
            }))
        })
        .collect()
}

// Clipping a presentation range is safe; clipping a replacement would edit different bytes.
fn edit_column(column: crate::document::Column) -> Result<u32, RepairError> {
    if column.fits_lsp() {
        Ok(column.wire_value())
    } else {
        Err(RepairError::Unsafe(
            "Repair exceeds the LSP position limit".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_refuses_columns_beyond_the_lsp_wire_limit() {
        use crate::document::Column;
        let limit = i32::MAX as u32;
        assert_eq!(edit_column(Column::new(limit)).unwrap(), limit);
        let beyond = Column::new(limit + 1);
        assert_eq!(json!(beyond), json!(limit));
        assert!(matches!(edit_column(beyond), Err(RepairError::Unsafe(_))));
    }
    use std::sync::Arc;

    use crate::codec::ByteOffset;
    use crate::config::Severity;
    use crate::rules::{
        integrity::Integrity,
        repair::{Provider, RepairPolicy},
        Diag, DiagnosticKind, Fixability, LineCtx, Precondition, Registry, Repair, Rule,
    };
    use crate::server::testing;

    struct Synthetic;

    impl Rule for Synthetic {
        fn id(&self) -> &'static str {
            "synthetic"
        }
        fn precondition(&self) -> Precondition {
            Precondition::Fields
        }
        fn default_severity(&self) -> Severity {
            Severity::Warning
        }
        fn repair_policy(&self) -> RepairPolicy {
            RepairPolicy::Safe(Provider {
                claims: |_, diag| diag.kind.code == "synthetic.body",
                repair: |line| {
                    let start = line
                        .bytes
                        .windows(9)
                        .position(|window| window == b"58=broken")?
                        + 3;
                    Some(Repair {
                        title: "Repair synthetic fixture".into(),
                        edits: vec![Edit {
                            start: ByteOffset::new(start as u32),
                            end: ByteOffset::new((start + 6) as u32),
                            text: "fixed \\\"🙂".into(),
                        }],
                    })
                },
                eligible: |_| true,
                dependencies: &["integrity"],
                finalizer: false,
            })
        }
        fn check(&self, line: &LineCtx, severity: Severity) -> Vec<Diag> {
            let Some(start) = line
                .bytes
                .windows(9)
                .position(|window| window == b"58=broken")
            else {
                return Vec::new();
            };
            vec![Diag {
                kind: DiagnosticKind {
                    code: format!("{}.body", self.id()).into(),
                    fixability: Fixability::Automatic,
                },
                rule: self.id(),
                start: ByteOffset::new((start + 3) as u32),
                end: ByteOffset::new((start + 9) as u32),
                message: "Synthetic repair fixture".into(),
                severity,
                document_key: None,
            }]
        }
    }

    fn params(uri: &lsp_types::Uri) -> CodeActionParams {
        serde_json::from_value(json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "context": {"diagnostics": [], "only": ["source.fixAll"], "triggerKind": 1},
            "partialResultToken": "never-stream-edits",
        }))
        .unwrap()
    }

    fn apply_action(text: &str, action: &Value) -> String {
        let mut lines: Vec<_> = text.split('\n').map(str::to_owned).collect();
        let edits = action["edit"]["documentChanges"][0]["edits"]
            .as_array()
            .unwrap();
        for edit in edits.iter().rev() {
            let number = edit["range"]["start"]["line"].as_u64().unwrap() as usize;
            let start = edit["range"]["start"]["character"].as_u64().unwrap() as usize;
            let end = edit["range"]["end"]["character"].as_u64().unwrap() as usize;
            lines[number].replace_range(start..end, edit["newText"].as_str().unwrap());
        }
        lines.join("\n")
    }

    #[test]
    fn fix_all_without_providers_does_not_run_diagnostic_checks() {
        struct DiagnosticOnly;
        impl Rule for DiagnosticOnly {
            fn id(&self) -> &'static str {
                "diagnosticOnly"
            }
            fn precondition(&self) -> Precondition {
                Precondition::Fields
            }
            fn default_severity(&self) -> Severity {
                Severity::Warning
            }
            fn repair_policy(&self) -> RepairPolicy {
                RepairPolicy::DiagnosticOnly
            }
            fn check(&self, _: &LineCtx, _: Severity) -> Vec<Diag> {
                panic!("fix-all without providers must not check lines");
            }
        }

        let (mut state, uri) = testing::state_with(&testing::heartbeats(100));
        let mut snapshot = state.snapshot_for(&uri).unwrap();
        snapshot.rules = Arc::new(Registry::of_rules(
            vec![(&DiagnosticOnly, Severity::Warning)],
            None,
        ));
        let params = params(&uri);
        let result = all_actions(&params, 1, &snapshot, &AtomicBool::new(false), &mut |_| {
            panic!("no scan progress is needed");
        })
        .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&result).unwrap(), json!([]));
        let cancelled =
            all_actions(&params, 1, &snapshot, &AtomicBool::new(true), &mut |_| {}).unwrap_err();
        assert_eq!(cancelled.code, ErrorCode::RequestCanceled as i32);

        let mut mixed = params;
        mixed
            .context
            .only
            .as_mut()
            .unwrap()
            .push(CodeActionKind::QuickFix);
        mixed.range.end.line = 99;
        let error =
            all_actions(&mixed, 1, &snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestFailed as i32);
        assert!(error.message.contains("selection is over 1 lines"));
    }

    #[cfg(not(feature = "bench-no-line-cache"))]
    #[test]
    fn cached_repairs_match_cold_results_without_populating_or_refreshing_marks() {
        let text = format!(
            "8=FIX.4.4|9=1|35=0|58=broken|10=001|\n{}\n8=FIX.4.4|9=1|35=0|10=001|",
            testing::HEARTBEAT
        );
        let (mut state, uri) = testing::state_with(&text);
        let mut snapshot = state.snapshot_for(&uri).unwrap();
        snapshot.rules = Arc::new(Registry::of_rules(
            vec![
                (&Synthetic, Severity::Warning),
                (&Integrity, Severity::Error),
            ],
            None,
        ));
        let cancelled = AtomicBool::new(false);
        let mut request = params(&uri);
        request.range.end.line = 2;
        request.context.only = Some(vec![CodeActionKind::SourceFixAll, CodeActionKind::QuickFix]);
        let cold = all_actions(&request, 3, &snapshot, &cancelled, &mut |_| {}).unwrap();
        assert_eq!(testing::cached_lines(&snapshot), vec![false; 3]);
        let cold_range = range_actions(&request, 3, &snapshot, &cancelled).unwrap();
        let warmed = snapshot.analysis(snapshot.line(LineNo::new(0)).unwrap());
        assert_eq!(state.docs.get(&uri).unwrap().evict_over(0), 0);

        let warm = all_actions(&request, 3, &snapshot, &cancelled, &mut |_| {}).unwrap();
        assert_eq!(warm, cold);
        assert_eq!(
            range_actions(&request, 3, &snapshot, &cancelled).unwrap(),
            cold_range
        );
        assert!(!cold_range.is_empty());
        assert_eq!(testing::cached_lines(&snapshot), vec![true, false, false]);
        assert!(Arc::ptr_eq(
            &warmed,
            &snapshot
                .line(LineNo::new(0))
                .unwrap()
                .analysis_if_cached()
                .unwrap()
        ));
        assert_eq!(snapshot.population.count(), 1);
        assert_eq!(
            state.docs.get(&uri).unwrap().evict_over(0),
            1,
            "repairs must not refresh the cache use mark"
        );
        assert_eq!(testing::cached_lines(&snapshot), vec![false; 3]);
    }

    struct Faulty;

    impl Rule for Faulty {
        fn id(&self) -> &'static str {
            Synthetic.id()
        }
        fn precondition(&self) -> Precondition {
            Synthetic.precondition()
        }
        fn default_severity(&self) -> Severity {
            Synthetic.default_severity()
        }
        fn repair_policy(&self) -> RepairPolicy {
            let RepairPolicy::Safe(mut provider) = Synthetic.repair_policy() else {
                unreachable!()
            };
            provider.repair = |_| {
                Some(Repair {
                    title: "Invalid fixture repair".into(),
                    edits: vec![Edit {
                        start: ByteOffset::new(0),
                        end: ByteOffset::new(0),
                        text: "\n".into(),
                    }],
                })
            };
            RepairPolicy::Safe(provider)
        }
        fn check(&self, line: &LineCtx, severity: Severity) -> Vec<Diag> {
            Synthetic.check(line, severity)
        }
    }

    fn finish_request(state: &mut ServerState, id: i32) {
        while state.background.contains(&id.into()) {
            let report = state
                .background
                .reports
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            state.drain_background(report);
        }
    }

    #[test]
    fn automatic_repair_failure_logs_and_discards_all_actions() {
        use lsp_server::{Message, Request};

        for trigger in [Some(2), Some(1), None] {
            let text = "8=FIX.4.4|9=1|35=0|10=001|\n8=FIX.4.4|9=1|35=0|58=broken|10=001|";
            let (mut state, uri) = testing::state_with(text);
            let (sender, receiver) = crossbeam_channel::unbounded::<Message>();
            state.sender = sender.into();
            state.client.takes_actions = true;
            Arc::make_mut(state.config.documents.get_mut(&uri).unwrap()).rules =
                Arc::new(Registry::of_rules(
                    vec![(&Faulty, Severity::Warning), (&Integrity, Severity::Error)],
                    None,
                ));
            let mut request = json!({
                "textDocument": {"uri": uri},
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                "context": {"diagnostics": [], "only": ["quickfix"]},
            });
            if let Some(trigger) = trigger {
                request["context"]["triggerKind"] = json!(trigger);
            }
            state.on_request(Request::new(
                1.into(),
                "textDocument/codeAction".into(),
                request.clone(),
            ));
            finish_request(&mut state, 1);
            let Message::Response(control) = receiver.try_recv().unwrap() else {
                panic!("successful repair returns an action without logging");
            };
            assert_eq!(
                control.response_result.unwrap().as_array().unwrap().len(),
                1
            );
            request["range"]["end"]["line"] = json!(1);
            request["range"]["end"]["character"] = json!(1);
            state.on_request(Request::new(
                2.into(),
                "textDocument/codeAction".into(),
                request,
            ));
            finish_request(&mut state, 2);
            if trigger == Some(2) {
                let Message::Notification(log) = receiver.try_recv().unwrap() else {
                    panic!("automatic failure is logged before the response");
                };
                assert_eq!(log.method, "window/logMessage");
                assert_eq!(log.params["type"], json!(1));
                assert!(log.params["message"]
                    .as_str()
                    .unwrap()
                    .contains("A repair contains an invalid line edit"));
            }
            let Message::Response(response) = receiver.try_recv().unwrap() else {
                panic!("request receives a response");
            };
            assert_eq!(response.id, 2.into());
            if trigger == Some(2) {
                assert_eq!(response.response_result.unwrap(), json!([]));
            } else {
                let error = response.response_result.unwrap_err();
                assert_eq!(error.code, ErrorCode::RequestFailed as i32);
                assert_eq!(error.message, "A repair contains an invalid line edit");
            }
            assert!(receiver.try_recv().is_err());

            let snapshot = state.snapshot_for(&uri).unwrap();
            for mixed in [false, true] {
                let mut source = params(&uri);
                if mixed {
                    source
                        .context
                        .only
                        .as_mut()
                        .unwrap()
                        .push(CodeActionKind::QuickFix);
                }
                let error =
                    all_actions(&source, 10, &snapshot, &AtomicBool::new(false), &mut |_| {})
                        .unwrap_err();
                assert_eq!(error.code, ErrorCode::RequestFailed as i32);
                assert_eq!(
                    error.message,
                    "Line 2: A repair contains an invalid line edit"
                );
            }
        }
    }

    #[test]
    fn registering_a_provider_adds_it_to_both_action_paths_without_cache_population() {
        let text = "8=FIX.4.4|9=1|35=0|58=broken|10=001|";
        let (mut state, uri) = testing::state_with(text);
        let mut snapshot = state.snapshot_for(&uri).unwrap();
        snapshot.rules = Arc::new(Registry::of_rules(
            vec![
                (&Synthetic, Severity::Warning),
                (&Integrity, Severity::Error),
            ],
            None,
        ));
        let cancelled = AtomicBool::new(false);
        let params = params(&uri);
        let encoded = all_actions(&params, 1, &snapshot, &cancelled, &mut |event| {
            assert!(matches!(event, BackgroundEvent::Progress { .. }));
        })
        .unwrap();
        let aggregate: Value = serde_json::from_slice(&encoded).unwrap();
        let edits = aggregate[0]["edit"]["documentChanges"][0]["edits"]
            .as_array()
            .unwrap();
        assert_eq!(
            edits.len(),
            1,
            "one enclosing edit including the registered body provider"
        );
        let mut range_params = params;
        range_params.context.only = None;
        let range = range_actions(&range_params, 1, &snapshot, &cancelled).unwrap();
        assert_eq!(
            range[0]["edit"]["documentChanges"][0]["edits"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            apply_action(text, &range[0]),
            apply_action(text, &aggregate[0])
        );
        assert!(range[0]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == "synthetic.body"));
        let fixed = apply_action(text, &aggregate[0]);
        assert!(fixed.contains("58=fixed \\\"🙂|"));
        assert!(repair_line(
            fixed.as_bytes(),
            None,
            &snapshot.ctx,
            &snapshot.rules,
            &snapshot.names,
            &cancelled
        )
        .unwrap()
        .is_none());
        assert!(testing::cached_lines(&snapshot)
            .iter()
            .all(|cached| !cached));
        assert_eq!(snapshot.population.count(), 0);
    }

    #[test]
    fn disabled_integrity_preserves_envelope_fields_without_blocking_body_repairs() {
        let message = "8=FIX.4.4|9=15|35=0|58=broken|";
        let checksum: u32 = message
            .bytes()
            .map(|byte| u32::from(if byte == b'|' { 1 } else { byte }))
            .sum();
        for text in [
            format!("{message}10={:03}|", checksum % 256),
            "8=FIX.4.4|9=1|35=0|58=broken|10=001|".into(),
            "8=FIX.4.4|35=0|58=broken|".into(),
            "8=FIX.4.4|9=00015|35=0|58=broken|10=000|".into(),
        ] {
            let (mut state, uri) = testing::state_with(&text);
            let mut snapshot = state.snapshot_for(&uri).unwrap();
            snapshot.rules = Arc::new(Registry::of_rules(
                vec![(&Synthetic, Severity::Warning)],
                None,
            ));
            let cancelled = AtomicBool::new(false);
            let source_params = params(&uri);
            let mut range_params = source_params.clone();
            range_params.context.only = Some(vec![CodeActionKind::QuickFix]);
            let range = range_actions(&range_params, 1, &snapshot, &cancelled).unwrap();
            let aggregate: Vec<Value> = serde_json::from_slice(
                &all_actions(&source_params, 1, &snapshot, &cancelled, &mut |_| {}).unwrap(),
            )
            .unwrap();
            assert_eq!(range.len(), 1, "{text}");
            assert_eq!(aggregate.len(), 1, "{text}");
            let expected = text.replace("58=broken", "58=fixed \\\"🙂");
            for action in [&range[0], &aggregate[0]] {
                assert_eq!(apply_action(&text, action), expected, "{text}");
                assert_eq!(
                    action["edit"]["documentChanges"][0]["edits"]
                        .as_array()
                        .unwrap()
                        .len(),
                    1,
                    "only the body value changes"
                );
            }

            snapshot.rules = Arc::new(Registry::of_rules(
                vec![(&Integrity, Severity::Error)],
                None,
            ));
            let range = range_actions(&range_params, 1, &snapshot, &cancelled).unwrap();
            let aggregate: Vec<Value> = serde_json::from_slice(
                &all_actions(&source_params, 1, &snapshot, &cancelled, &mut |_| {}).unwrap(),
            )
            .unwrap();
            for action in range.iter().chain(&aggregate) {
                assert!(apply_action(&text, action).contains("58=broken|"));
            }
        }
    }

    #[test]
    fn a_cancelled_scan_exposes_neither_partial_edits_nor_a_partial_success() {
        let text = "8=FIX.4.4|9=1|35=0|10=001|\n".repeat(500);
        let (mut state, uri) = testing::state_with(&text);
        let snapshot = state.snapshot_for(&uri).unwrap();
        let cancelled = AtomicBool::new(false);
        let result = all_actions(&params(&uri), 1, &snapshot, &cancelled, &mut |event| {
            assert!(matches!(event, BackgroundEvent::Progress { .. }));
            cancelled.store(true, Ordering::Relaxed);
        });
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32);
        assert_eq!(error.message, "repair cancelled");
        assert!(testing::cached_lines(&snapshot)
            .iter()
            .all(|cached| !cached));
    }

    #[test]
    fn a_guarded_action_points_to_a_length_on_a_continuation_row() {
        let body = "35=5|354=3|355=A\nB|354=1|355=€|";
        let text = format!("8=FIX.4.4|9={}|{body}10=000|", body.len());
        let (mut state, uri) = testing::state_with(&text);
        state.client.takes_actions = true;
        state.client.applies_repairs = true;
        let mut request = params(&uri);
        request.context.only = Some(vec![CodeActionKind::QuickFix]);
        state
            .snapshot_for(&uri)
            .unwrap()
            .record_containing(LineNo::new(1), &AtomicBool::new(false))
            .unwrap();
        let mut actions = |row| {
            request.range.start = lsp_types::Position::new(row, 0);
            request.range.end = request.range.start;
            let Dispatched::Task(snapshot, run) = state.code_action_task_prepared(request.clone())
            else {
                panic!("inline range");
            };
            run(
                &snapshot,
                &mut super::super::dispatch::Notices::collecting(),
            )
            .unwrap()
        };
        assert_eq!(actions(0), json!([]));
        let current = actions(1);
        let action = &current[0];
        let arguments = &action["command"]["arguments"];
        assert_eq!(arguments[0]["occurrence"]["record"], 0);
        let Dispatched::Background(task) = state.execute_command_prepared(
            serde_json::from_value(json!({
                "command": REPAIR_DATA_LENGTH, "arguments": arguments,
            }))
            .unwrap(),
        ) else {
            panic!("command remeasures the current record");
        };
        let encoded = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let response: Value = serde_json::from_slice(&encoded).unwrap();
        let edits = response["edit"]["documentChanges"][0]["edits"]
            .as_array()
            .unwrap();
        let digit = edits.iter().find(|edit| edit["newText"] == "3").unwrap();
        assert_eq!(
            digit["range"],
            json!({ "start": {"line":1, "character": 6}, "end": {"line":1, "character": 7} })
        );
    }

    fn eager_fix_all_with_intervening_bytes(gap: &[u8]) -> BackgroundTask {
        let body = "35=5|354=1|355=€|";
        let mut bytes = format!("8=FIX.4.4|9={}|{body}10=000|\n", body.len()).into_bytes();
        bytes.extend_from_slice(gap);
        bytes.extend_from_slice(b"\n8=FIX.4.4|9=1|35=0|10=000|");
        let (mut state, uri) = testing::state_with("");
        let document =
            crate::document::Document::open(&bytes, 1, crate::ctx::Ctx::for_test("FIX.4.4"));
        state.docs.insert(uri.clone(), document);
        state.client.takes_actions = true;
        state.client.applies_repairs = true;
        let mut request = params(&uri);
        request.context.only = Some(vec![CodeActionKind::QuickFix, CodeActionKind::SourceFixAll]);
        let Dispatched::Background(task) = state.code_action_task_prepared(request) else {
            panic!("an explicit mixed repair request uses the worker");
        };
        task
    }

    #[test]
    fn guarded_fix_all_keeps_its_response_buffer_small_across_distant_edits() {
        let gap = "# Unchanged text between repairs.\n".repeat(4096);
        let task = eager_fix_all_with_intervening_bytes(gap.as_bytes());
        let result = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let actions: Vec<Value> = serde_json::from_slice(&result).unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["kind"], "quickfix");
        assert_eq!(actions[1]["kind"], "source.fixAll");
        assert_eq!(actions[1]["command"]["command"], REPAIR_DATA_LENGTH);
        assert!(actions[1].get("edit").is_none());
        assert!(
            result.capacity() < gap.len(),
            "buffer grew to {} bytes",
            result.capacity()
        );
    }

    #[test]
    fn guarded_fix_all_rejects_non_utf8_between_later_edits() {
        let task = eager_fix_all_with_intervening_bytes(b"# raw byte: \xff");
        let error = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestFailed as i32);
        assert!(error.message.contains("non-UTF-8 text in a fix-all edit"));
    }

    #[test]
    fn guarded_fix_all_reports_a_later_unsafe_repair() {
        let mut task =
            eager_fix_all_with_intervening_bytes(b"8=FIX.4.4|9=1|35=0|58=broken|10=000|");
        task.snapshot.rules = Arc::new(Registry::of_rules(
            vec![
                (&data_length::DataLength, Severity::Error),
                (&Faulty, Severity::Warning),
                (&Integrity, Severity::Error),
            ],
            None,
        ));
        let error = (task.run)(&task.snapshot, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestFailed as i32);
        assert_eq!(
            error.message,
            "Line 2: A repair contains an invalid line edit"
        );
    }

    #[test]
    fn guarded_fix_all_honors_cancellation_after_the_data_repair() {
        let task = eager_fix_all_with_intervening_bytes(b"# between edits");
        let cancelled = AtomicBool::new(false);
        let error = (task.run)(&task.snapshot, &cancelled, &mut |event| {
            if matches!(event, BackgroundEvent::Progress { .. }) {
                cancelled.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestCanceled as i32);
    }

    #[test]
    fn cold_range_actions_use_a_cancellable_worker_and_warm_ranges_stay_inline() {
        let (mut state, uri) = testing::state_with(&testing::heartbeats(5000));
        state.client.takes_actions = true;
        let params = params(&uri);
        let dispatched = state.code_action_task_prepared(params.clone());
        let Dispatched::Background(task) = dispatched else {
            panic!("full scan goes to worker")
        };
        assert!(task.partial.is_none());
        let mut ordinary = params;
        ordinary.context.only = None;
        ordinary.range.start = lsp_types::Position::new(4999, 0);
        ordinary.range.end = ordinary.range.start;
        for cancelled in [true, false] {
            let Dispatched::Background(task) = state.code_action_task_prepared(ordinary.clone())
            else {
                panic!("a cold range needs the background worker");
            };
            assert!(task.partial.is_none());
            assert!(task.repair_range_lines.is_some());
            let result = (task.run)(&task.snapshot, &AtomicBool::new(cancelled), &mut |_| {});
            if cancelled {
                assert_eq!(result.unwrap_err().code, ErrorCode::RequestCanceled as i32);
            } else {
                assert!(result.is_ok());
            }
        }
        assert!(matches!(
            state.code_action_task_prepared(ordinary),
            Dispatched::Task(..)
        ));
        assert!(testing::cached(&mut state, &uri)
            .iter()
            .all(|cached| !cached));
    }

    #[test]
    fn scans_large_unchanged_documents_and_large_single_lines_without_new_limits() {
        let body = format!("35=0|58={}|", "x".repeat(1_000_000));
        let message = format!("8=FIX.4.4|9={}|{body}", body.len());
        let checksum: u32 = message
            .bytes()
            .map(|byte| u32::from(if byte == b'|' { 1 } else { byte }))
            .sum();
        let expected = format!("{message}10={:03}|", checksum % 256);
        for (text, expected) in [
            (testing::heartbeats(5000), None),
            (format!("8=FIX.4.4|9=1|{body}10=001|"), Some(expected)),
        ] {
            let (mut state, uri) = testing::state_with(&text);
            let snapshot = state.snapshot_for(&uri).unwrap();
            let encoded = all_actions(
                &params(&uri),
                1,
                &snapshot,
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
            let result: Value = serde_json::from_slice(&encoded).unwrap();
            if let Some(expected) = expected {
                assert_eq!(
                    result[0]["edit"]["documentChanges"][0]["edits"]
                        .as_array()
                        .unwrap()
                        .len(),
                    1
                );
                let fixed = apply_action(&text, &result[0]);
                assert_eq!(fixed, expected);
                state.on_did_change(json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [{"text": fixed}],
                }));
                testing::settle(&mut state);
                let updated = state.snapshot_for(&uri).unwrap();
                let again = all_actions(
                    &params(&uri),
                    1,
                    &updated,
                    &AtomicBool::new(false),
                    &mut |_| {},
                )
                .unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&again).unwrap(), json!([]));
            } else {
                assert_eq!(result, json!([]));
            }
            assert_eq!(snapshot.population.count(), 0);
        }
    }
}
