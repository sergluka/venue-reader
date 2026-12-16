//! Diagnostics end to end, through the generic in-process client.
//!
//! At this level rather than against the worker, because the paths that matter
//! most — `diagnostics.enabled: false`, a URI with an empty path, a document
//! that closes while a walk is in flight — never produce a job at all, so a
//! worker-only test cannot reach them.
//!
//! What a rule reports, and over which span, belongs to its own unit tests;
//! here the question is whether the notification arrives, carries the right
//! version, and stops arriving when it should.

mod harness;

use std::time::Duration;

use harness::{TestClient, Workspace, PROGRESS_CREATE};
use serde_json::{json, Value};

/// One BodyLength problem and one CheckSum problem; the same line as
/// `tests/fixtures/validation/bad-both.fix`, inlined so this file reads whole.
const BAD_BOTH: &str = "8=FIX.4.4|9=7|35=D|34=2|49=CLIENT1|56=BROKER1|\
52=20251026-09:00:02.000|11=ORDER123|21=1|55=BTCUSD|54=1|38=10|40=2|44=65000|59=0|\
60=20251026-09:00:02.000|10=001|";
const SOUND: &str =
    "8=FIX.4.4|9=57|35=0|34=1|49=CLIENT1|56=BROKER1|52=20251026-09:02:00.000|10=171|";
const URI: &str = "file:///a.fix";

/// Long enough that the client's own quiet period cannot be mistaken for the
/// server's; the debounce is 80 ms.
const QUIET: Duration = Duration::from_millis(400);

fn open(client: &mut TestClient, text: &str) {
    client.initialize(&["utf-8"]);
    client.did_open(URI, text, 1);
}

fn codes(params: &Value) -> Vec<String> {
    params["diagnostics"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|d| d["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The last publish for `uri` among everything received, since a walk may
/// publish more than once.
fn last_publish(notes: &[(String, Value)], uri: &str) -> Option<Value> {
    notes
        .iter()
        .filter(|(method, params)| {
            method == "textDocument/publishDiagnostics" && params["uri"] == uri
        })
        .map(|(_, params)| params.clone())
        .next_back()
}

#[test]
fn checksum_diagnostics_count_both_leading_zeros_in_body_length() {
    let padded = SOUND.replace("9=57", "9=0057");
    let correct = padded.replace("10=171", "10=011");
    let mut client = TestClient::start();
    open(&mut client, &format!("{correct}\n{padded}"));
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&published), ["checkSum"]);
    let diagnostic = &published["diagnostics"][0];
    assert_eq!(diagnostic["range"]["start"]["line"], 1);
    assert_eq!(diagnostic["message"], "CheckSum is 171, expected 011");
    client.shutdown();
}

#[test]
fn every_missing_envelope_field_is_published_once_under_integrity() {
    let framed = harness::frame("FIX.4.4", "35=0|");
    let lines: Vec<String> = (0..8)
        .map(|present| {
            framed
                .split_inclusive('|')
                .filter(|field| match field.split_once('=') {
                    Some(("8", _)) => present & 1 != 0,
                    Some(("9", _)) => present & 2 != 0,
                    Some(("10", _)) => present & 4 != 0,
                    _ => true,
                })
                .collect()
        })
        .collect();
    let mut client = TestClient::start();
    open(&mut client, &lines.join("\n"));
    let published = client.wait_for("textDocument/publishDiagnostics");
    let diagnostics = published["diagnostics"].as_array().unwrap();
    for (present, line) in lines.iter().enumerate() {
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic["range"]["start"]["line"] == present)
            .collect();
        let mut actual: Vec<_> = found
            .iter()
            .map(|diagnostic| diagnostic["code"].as_str().unwrap())
            .collect();
        actual.sort();
        let mut expected: Vec<_> = [(1, "beginString"), (2, "bodyLength"), (4, "checkSum")]
            .into_iter()
            .filter(|(bit, _)| present & bit == 0)
            .map(|(_, code)| code)
            .collect();
        if present == 0b101 {
            // Removing BodyLength also invalidates the original trailer.
            expected.push("checkSum");
        }
        assert_eq!(actual, expected, "{line}");
        for diagnostic in found {
            assert_eq!(diagnostic["data"]["rule"], "integrity");
            assert_eq!(diagnostic["severity"], 1);
        }
    }
    client.shutdown();
}

#[test]
fn fragments_report_presence_without_guessing_envelope_values() {
    let lines = [
        "55=X|",
        "8=FIX.4.4|",
        "9=wrong|35=0|10=wrong|",
        "",
        "# comment",
    ];
    let mut client = TestClient::start();
    open(&mut client, &lines.join("\n"));
    let published = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("fragment_presence", published);
    client.shutdown();
}

#[test]
fn integrity_severity_and_disable_govern_all_three_envelope_codes() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, "55=X|", 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("default_integrity", published);

    pull(
        &mut client,
        json!({"diagnostics": {"rules": {"integrity": {"severity": "hint"}}}}),
    );
    let published = last_publish(&client.drain_notifications(QUIET), URI).expect("regraded");
    insta::assert_json_snapshot!("regraded_integrity", published);

    pull(
        &mut client,
        json!({"diagnostics": {"rules": {"integrity": false}}}),
    );
    let published = last_publish(&client.drain_notifications(QUIET), URI).expect("cleared");
    assert_eq!(published["version"], 1);
    assert!(codes(&published).is_empty());
    client.shutdown();
}

#[test]
fn opening_a_document_publishes_its_problems() {
    let mut client = TestClient::start();
    open(&mut client, BAD_BOTH);
    let params = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("open_problems", params);
    client.shutdown();
}

/// An empty set rather than silence: with push diagnostics a client cannot
/// otherwise tell "validated, clean" from "not looked at yet". Sent once —
/// a second walk over an unchanged document repeats nothing.
#[test]
fn a_sound_document_is_published_as_clean_exactly_once() {
    let mut client = TestClient::start();
    open(&mut client, SOUND);
    let first = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("clean_publish", first);

    client.did_change_full(URI, SOUND, 2);
    let notes = client.drain_notifications(QUIET);
    assert_eq!(
        last_publish(&notes, URI),
        None,
        "the set did not change, so nothing was sent"
    );
    client.shutdown();
}

#[test]
fn an_edit_republishes_at_the_new_version() {
    let mut client = TestClient::start();
    open(&mut client, BAD_BOTH);
    let first = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(first["version"], 1);

    client.did_change_full(URI, SOUND, 2);
    let notes = client.drain_notifications(QUIET);
    let last = last_publish(&notes, URI).expect("the fix is published too");
    insta::assert_json_snapshot!("edit_clears_problems", last);
    client.shutdown();
}

#[test]
fn a_rejected_edit_changes_nothing() {
    let mut client = TestClient::start();
    open(&mut client, BAD_BOTH);
    let _ = client.wait_for("textDocument/publishDiagnostics");

    // Version 1 again: stale, so `apply_changes` rejects it and the document
    // did not move.
    client.did_change_full(URI, SOUND, 1);
    let notes = client.drain_notifications(QUIET);
    assert_eq!(
        last_publish(&notes, URI),
        None,
        "a rejected change is not a change"
    );
    client.shutdown();
}

#[test]
fn closing_a_document_clears_its_marks_once() {
    let mut client = TestClient::start();
    open(&mut client, BAD_BOTH);
    let _ = client.wait_for("textDocument/publishDiagnostics");

    client.did_close(URI);
    let notes = client.drain_notifications(QUIET);
    let publishes: Vec<&(String, Value)> = notes
        .iter()
        .filter(|(m, p)| m == "textDocument/publishDiagnostics" && p["uri"] == URI)
        .collect();
    assert_eq!(publishes.len(), 1, "{publishes:?}");
    insta::assert_json_snapshot!("close_clears_marks", publishes[0].1);
    client.shutdown();
}

#[test]
fn a_document_with_no_path_is_never_published_for() {
    let mut client = TestClient::start();
    client.initialize(&["utf-8"]);
    client.did_open_unready("file://", BAD_BOTH, 1);
    let notes = client.drain_notifications(QUIET);
    assert!(
        last_publish(&notes, "file://").is_none(),
        "an unnamed buffer is not a document"
    );
    client.shutdown();
}

#[test]
fn turning_diagnostics_off_clears_what_was_published() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, BAD_BOTH, 1);
    let first = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&first).len(), 2);

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (id, method, _) = client.recv_server_request();
    assert_eq!(method, "workspace/configuration");
    client.reply(id, json!([{ "diagnostics": { "enabled": false } }]));

    let notes = client.drain_notifications(QUIET);
    let last = last_publish(&notes, URI).expect("the marks are cleared, not abandoned");
    assert_eq!(codes(&last), Vec::<String>::new());
    client.shutdown();
}

#[test]
fn a_severity_change_republishes_at_the_same_version() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, BAD_BOTH, 1);
    let first = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(first["diagnostics"][0]["severity"], 1, "error by default");

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (id, _, _) = client.recv_server_request();
    client.reply(
        id,
        json!([{ "diagnostics": { "rules": { "integrity": { "severity": "hint" } } } }]),
    );

    let notes = client.drain_notifications(QUIET);
    let last = last_publish(&notes, URI).expect("republished");
    insta::assert_json_snapshot!("hint_severity", last);
    client.shutdown();
}

#[test]
fn the_cap_says_how_many_it_left_out() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    // Three broken lines, room to publish one.
    let text = [BAD_BOTH, BAD_BOTH, BAD_BOTH].join("\n");
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (id, _, _) = client.recv_server_request();
    client.reply(id, json!([{ "limits": { "diagnosticsPerDocument": 1 } }]));
    client.did_open(URI, &text, 1);

    let notes = client.drain_notifications(QUIET);
    let last = last_publish(&notes, URI).expect("published");
    insta::assert_json_snapshot!("truncated_publish", last);

    // The diagnostic marks the file; the log message names the setting that
    // would show the rest. A user looking at a document that stops being
    // annotated halfway down has no other way to learn why.
    let logged = notes
        .iter()
        .filter(|(method, _)| method == "window/logMessage")
        .map(|(_, params)| params.clone())
        .find(|params| {
            params["message"]
                .as_str()
                .is_some_and(|text| text.contains("diagnosticsPerDocument"))
        })
        .expect("the cap is reported to the client's log");
    insta::assert_json_snapshot!("truncation_log", logged);
    client.shutdown();
}

/// Answer the server's pending configuration pull with `settings`.
fn answer(client: &mut TestClient, settings: Value) {
    let (id, _, _) = client.recv_server_request();
    client.reply(id, json!([settings]));
}

/// Announce a configuration change and answer the pull it causes.
fn pull(client: &mut TestClient, settings: Value) {
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    answer(client, settings);
}

/// The message of the `code` diagnostic in a publish that mentions `needle`.
fn message_on(publish: &Value, code: &str, needle: &str) -> String {
    publish["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["code"] == code)
        .map(|diagnostic| diagnostic["message"].as_str().unwrap().to_owned())
        .find(|message| message.contains(needle))
        .unwrap_or_else(|| panic!("{code} on {needle}: {publish}"))
}

/// Findings regraded to hint fill the cap first; the errors further down still
/// take it, and what they displaced is counted, not lost.
#[test]
fn the_cap_keeps_the_most_severe_problems() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    let unknown = harness::frame("FIX.4.4", "35=0|9000=x|");
    let text = [unknown.as_str(), &unknown, BAD_BOTH].join("\n");
    pull(
        &mut client,
        json!({
            "limits": { "diagnosticsPerDocument": 2 },
            "diagnostics": { "rules": { "unknownTag": { "severity": "hint" } } },
        }),
    );
    client.did_open(URI, &text, 1);

    let notes = client.drain_notifications(QUIET);
    let last = last_publish(&notes, URI).expect("published");
    insta::assert_json_snapshot!("severe_findings_take_precedence", last);
    client.shutdown();
}

/// A desk's FIX.4.4 dictionary that defines Symbol(55) and nothing else.
const DESK_44: &str = "<fix type='FIX' major='4' minor='4' servicepack='0'><messages><message name='NewOrderSingle' msgtype='D' msgcat='app'/></messages><fields>\
<field number='55' name='Symbol' type='STRING'/></fields></fix>";

/// Side(54) is standard FIX.4.4 and missing from `DESK_44`.
const DESK_LINE: &str = "8=FIX.4.4|35=0|55=X|54=1|";

/// Settings pulled in turn; what `unknownTag` says about Side(54) after each.
fn messages_under(settings: &[Value]) -> Vec<String> {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    let mut said = Vec::new();
    for (at, fix) in settings.iter().enumerate() {
        if at > 0 {
            pull(&mut client, fix.clone());
        } else {
            answer(&mut client, fix.clone());
        }
        if at == 0 {
            client.did_open(URI, DESK_LINE, 1);
        }
        let last = last_publish(&client.drain_notifications(QUIET), URI).expect("published");
        said.push(message_on(&last, "unknownTag", "Side(54)"));
    }
    client.shutdown();
    said
}

#[test]
fn an_undefined_tag_is_published_in_the_desks_name() {
    let workspace = Workspace::new("unknown-tag-desk");
    let said = messages_under(&[workspace.desk_dictionary(DESK_44)]);
    assert_eq!(
        said,
        ["\"desk\" does not define Side(54); standard FIX.4.4"]
    );
}

/// A rename republishes because the registry's identity covers names. A
/// default moved between two names for one file changes no dictionary and no
/// identity: only the comparison of names makes the walk run again.
#[test]
fn a_new_name_for_the_same_dictionary_republishes() {
    let workspace = Workspace::new("unknown-tag-rename");
    let path = workspace.write("desk.xml", DESK_44);
    let named = |entries: Value| json!({ "allowDictionaryPath": true, "dictionaries": entries });
    let said = messages_under(&[
        named(json!([{ "path": path, "name": "desk", "default": true }])),
        named(json!([{ "path": path, "name": "book", "default": true }])),
    ]);
    assert_eq!(
        said[1],
        "\"book\" does not define Side(54); standard FIX.4.4"
    );

    let said = messages_under(&[
        named(json!([
            { "path": path, "name": "alpha", "default": true },
            { "path": path, "name": "beta" },
        ])),
        named(json!([
            { "path": path, "name": "alpha" },
            { "path": path, "name": "beta", "default": true },
        ])),
    ]);
    assert_eq!(
        said,
        [
            "\"alpha\" does not define Side(54); standard FIX.4.4",
            "\"beta\" does not define Side(54); standard FIX.4.4",
        ]
    );
}

/// A venue's own message type carrying a venue tag: one finding for each
/// rule, beside the integrity errors of a line without a trailer.
const VENUE_LINE: &str = "8=FIX.4.4|35=U1|9000=x|";

/// `(code, severity, rule)` of the publish's `unknownTag` and `unknownMsgType`
/// findings, sorted.
fn unknown_findings(publish: &Value) -> Vec<(String, u64, String)> {
    let mut found: Vec<(String, u64, String)> = publish["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| {
            diagnostic["code"] == "unknownTag" || diagnostic["code"] == "unknownMsgType"
        })
        .map(|diagnostic| {
            (
                diagnostic["code"].as_str().unwrap().to_owned(),
                diagnostic["severity"].as_u64().unwrap(),
                diagnostic["data"]["rule"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

/// Every notification in arrival order, compact enough for an assertion
/// message: the sequence is what a failure on another machine has to show.
fn trace(notes: &[(String, Value)]) -> String {
    notes
        .iter()
        .map(|(method, params)| match method.as_str() {
            "textDocument/publishDiagnostics" => format!(
                "publish v{} {:?}",
                params["version"],
                unknown_findings(params)
            ),
            "window/logMessage" | "window/showMessage" => {
                format!("{method} {}", params["message"])
            }
            _ => method.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn finding(code: &str, severity: u64) -> (String, u64, String) {
    (code.to_owned(), severity, code.to_owned())
}

#[test]
fn unsupported_dictionary_names_on_the_wire_publish_no_unknown_message_types() {
    let mut client = TestClient::start();
    open(
        &mut client,
        "8=FIX.5.0|35=0|\n8=FIX.5.0|35=U1|\n8=FIX.5.0SP1|35=A|\n8=FIX.5.0SP1|35=U1|",
    );
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(unknown_findings(&published), []);
    insta::assert_json_snapshot!("unsupported_version_codes", codes(&published));
    client.shutdown();
}

#[test]
fn an_application_only_custom_dictionary_publishes_unknown_message_types() {
    let workspace = Workspace::new("unknown-message-type-application");
    let dictionary = "<fix version='FIX.4.4'><messages>\
        <message name='NewOrderSingle' msgtype='D' msgcat='app'/></messages><fields>\
        <field number='8' name='BeginString' type='STRING'/>\
        <field number='35' name='MsgType' type='STRING'/></fields></fix>";
    let mut client = workspace.client(workspace.desk_dictionary(dictionary));
    client.did_open(URI, "8=FIX.4.4|35=U1|", 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("custom_unknown_message", published);

    client.did_change_full(URI, "8=FIX.4.4|35=D|", 2);
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(published["version"], 2);
    assert_eq!(unknown_findings(&published), []);
    client.shutdown();
}

#[test]
fn the_two_rules_are_toggled_and_regraded_apart() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, VENUE_LINE, 1);
    let first = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(
        unknown_findings(&first),
        [finding("unknownMsgType", 1), finding("unknownTag", 3)],
        "message types are errors; unknown tags remain information"
    );
    assert_eq!(
        message_on(&first, "unknownMsgType", "U1"),
        "FIX.4.4 does not define MsgType(35) = U1"
    );
    assert_eq!(
        message_on(&first, "unknownTag", "9000"),
        "FIX.4.4 does not define tag 9000"
    );

    for (rules, expected) in [
        (
            json!({ "unknownTag": false }),
            vec![finding("unknownMsgType", 1)],
        ),
        (
            json!({ "unknownTag": { "severity": "hint" } }),
            vec![finding("unknownMsgType", 1), finding("unknownTag", 4)],
        ),
        (
            json!({ "unknownMsgType": false }),
            vec![finding("unknownTag", 3)],
        ),
        (
            json!({ "unknownMsgType": { "severity": "hint" } }),
            vec![finding("unknownMsgType", 4), finding("unknownTag", 3)],
        ),
        (
            json!({ "unknownMsgType": { "severity": "info" } }),
            vec![finding("unknownMsgType", 3), finding("unknownTag", 3)],
        ),
    ] {
        pull(&mut client, json!({ "diagnostics": { "rules": rules } }));
        let last = last_publish(&client.drain_notifications(QUIET), URI).expect("republished");
        assert_eq!(last["version"], 1, "the document did not move");
        assert_eq!(unknown_findings(&last), expected, "{rules}");
    }
    client.shutdown();
}

/// Each modeline is read with the edit that writes it, and governs only the
/// rule it names.
#[test]
fn a_modeline_toggles_and_regrades_each_rule_apart() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, VENUE_LINE, 1);
    for (version, setting, expected) in [
        (2, "unknownTag=false", vec![finding("unknownMsgType", 1)]),
        (
            3,
            "unknownTag.severity=hint",
            vec![finding("unknownMsgType", 1), finding("unknownTag", 4)],
        ),
        (4, "unknownMsgType=false", vec![finding("unknownTag", 3)]),
        (
            5,
            "unknownMsgType.severity=hint",
            vec![finding("unknownMsgType", 4), finding("unknownTag", 3)],
        ),
    ] {
        let text = format!("# fix: diagnostics.rules.{setting}\n{VENUE_LINE}");
        client.did_change_full(URI, &text, version);
        let notes = client.drain_notifications(QUIET);
        let last = last_publish(&notes, URI).expect("published");
        assert_eq!(last["version"], version, "{setting}\n{}", trace(&notes));
        assert_eq!(
            unknown_findings(&last),
            expected,
            "{setting}\n{}",
            trace(&notes)
        );
    }
    client.shutdown();
}

/// An edit that changes the modeline is walked once, under the configuration
/// the modeline asks for: a client never sees a set the old rules produced.
#[test]
fn a_modeline_edit_publishes_once_and_fresh() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, VENUE_LINE, 1);
    let _ = client.wait_for("textDocument/publishDiagnostics");

    let text = format!("# fix: diagnostics.rules.unknownTag=false\n{VENUE_LINE}");
    client.did_change_full(URI, &text, 2);
    let notes = client.drain_notifications(QUIET);
    let at_two: Vec<&Value> = notes
        .iter()
        .filter(|(method, params)| {
            method == "textDocument/publishDiagnostics"
                && params["uri"] == URI
                && params["version"] == 2
        })
        .map(|(_, params)| params)
        .collect();
    assert_eq!(
        at_two.len(),
        1,
        "one publish for the edit\n{}",
        trace(&notes)
    );
    assert_eq!(
        unknown_findings(at_two[0]),
        [finding("unknownMsgType", 1)],
        "the first and only set already follows the modeline\n{}",
        trace(&notes)
    );
    client.shutdown();
}

/// An edit made while the document's configuration is being pulled waits for
/// the answer: the latest text is walked once, under the rules it brings.
#[test]
fn an_edit_during_a_pull_waits_for_its_rules() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, VENUE_LINE, 1);
    let _ = client.wait_for("textDocument/publishDiagnostics");

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (pull, method, _) = client.recv_server_request();
    assert_eq!(method, "workspace/configuration");
    client.did_change_full(URI, &format!("{VENUE_LINE}9000=y|"), 2);
    let notes = client.drain_notifications(Duration::from_millis(200));
    assert_eq!(
        last_publish(&notes, URI),
        None,
        "nothing is walked under rules a pull is about to replace"
    );

    client.reply(
        pull,
        json!([{ "diagnostics": { "rules": { "unknownTag": false } } }]),
    );
    let notes = client.drain_notifications(QUIET);
    let at_two: Vec<&Value> = notes
        .iter()
        .filter(|(method, params)| {
            method == "textDocument/publishDiagnostics"
                && params["uri"] == URI
                && params["version"] == 2
        })
        .map(|(_, params)| params)
        .collect();
    assert_eq!(at_two.len(), 1, "one publish for the edit: {at_two:#?}");
    assert_eq!(unknown_findings(at_two[0]), [finding("unknownMsgType", 1)]);
    client.shutdown();
}

/// Hover and the diagnostic say the same thing about one tag.
#[test]
fn the_diagnostic_and_hover_agree_on_a_tag() {
    let workspace = Workspace::new("unknown-tag-hover");
    let mut client = workspace.client(workspace.desk_dictionary(DESK_44));
    let line = "8=FIX.4.4|35=0|55=X|1328=x|";
    client.did_open(URI, line, 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    let said = message_on(&published, "unknownTag", "RejectText(1328)");
    let start = line.find("1328=").unwrap() as u32;
    let hover = client.hover(URI, 0, start).expect("answered");
    let markdown = hover["contents"]["value"].as_str().unwrap();
    assert!(markdown.contains("*Not defined by \"desk\"*"), "{markdown}");
    let note = "not in FIX.4.4, introduced in FIX.5.0SP1";
    assert!(
        markdown.contains("*Not in FIX.4.4, introduced in FIX.5.0SP1*"),
        "{markdown}"
    );
    assert_eq!(
        said,
        format!("\"desk\" does not define RejectText(1328); {note}")
    );
    client.shutdown();
}

/// `line` with BodyLength(9) and CheckSum(10) set right by the server's own
/// repair, as `tests/fixtures.rs` frames its lines.
fn repaired(line: &str) -> String {
    let ctx = harness::test_ctx();
    let analysis = venue_reader::ctx::analyze(line.as_bytes(), &ctx);
    let message = analysis.message().expect("a message");
    let repair = venue_reader::rules::integrity::repair(&venue_reader::rules::LineCtx::new(
        line.as_bytes(),
        message,
    ))
    .expect("a repair");
    String::from_utf8(harness::apply_edits(line.as_bytes(), &repair.edits)).unwrap()
}

/// `info` findings fill the cap first and keep arriving after it is full;
/// the errors further down still take it.
#[test]
fn info_findings_never_keep_an_error_out() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    let venue = repaired("8=FIX.4.4|9=0|35=D|9000=a|9000=b|10=000|");
    let unknown_type = repaired("8=FIX.4.4|9=0|35=U1|9000=a|9000=b|10=000|");
    let text = [venue.as_str(), &venue, BAD_BOTH, &unknown_type].join("\n");
    pull(
        &mut client,
        json!({ "limits": { "diagnosticsPerDocument": 3 } }),
    );
    client.did_open(URI, &text, 1);

    let last = last_publish(&client.drain_notifications(QUIET), URI).expect("published");
    insta::assert_json_snapshot!("errors_displace_info", last);
    client.shutdown();
}

/// The `$/progress` values for `kind`, in arrival order.
fn progress_kinds(notes: &[(String, Value)]) -> Vec<String> {
    notes
        .iter()
        .filter(|(method, _)| method == "$/progress")
        .map(|(_, params)| params["value"]["kind"].as_str().unwrap_or("?").to_owned())
        .collect()
}

/// More lines than any test needs, and still walked in a few milliseconds —
/// which is the point of the test below.
const MANY: usize = 2_000;

/// A token is proposed for every walk, and then not used unless the walk lasts
/// long enough to be worth a bar. Two lines need no visible progress bar; a
/// bar that appears and vanishes inside one frame is worse than none.
///
/// That the bar does open, at the percentage reached, is
/// `the_bar_opens_on_the_first_report_and_not_before` — at unit level, because
/// reaching the report cadence here would need a document too large to build
/// in a test.
#[test]
fn a_walk_too_short_to_be_worth_a_bar_announces_nothing() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull_and_progress());
    client.answer_base_pull();
    let short = [BAD_BOTH; 2].join("\n");
    client.did_open(URI, &short, 1);

    let created = client.answer(PROGRESS_CREATE, json!(null));
    assert!(
        created["token"].as_str().is_some(),
        "a token was proposed: {created}"
    );
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(published["uri"], URI);
    assert!(!codes(&published).is_empty(), "the walk completed");

    let notes = client.drain_notifications(QUIET);
    assert_eq!(
        progress_kinds(&notes),
        Vec::<String>::new(),
        "nothing is said under it: {notes:?}"
    );
    client.shutdown();
}

/// A client that does not advertise progress must never see a token: creating
/// one it did not agree to is a protocol violation, not a degradation.
#[test]
fn a_client_without_progress_support_sees_none_and_still_gets_diagnostics() {
    let mut client = TestClient::start();
    open(&mut client, BAD_BOTH);
    let _ = client.wait_for("textDocument/publishDiagnostics");
    let notes = client.drain_notifications(QUIET);
    assert!(progress_kinds(&notes).is_empty(), "{notes:?}");
    client.shutdown();
}

#[test]
fn a_refused_progress_token_is_never_used() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull_and_progress());
    client.answer_base_pull();
    client.did_open(URI, BAD_BOTH, 1);
    client.refuse(PROGRESS_CREATE);

    let notes = client.drain_notifications(QUIET);
    assert!(
        progress_kinds(&notes).is_empty(),
        "nothing may be reported under a token the client refused: {notes:?}"
    );
    assert!(
        last_publish(&notes, URI).is_some(),
        "the walk runs regardless"
    );
    client.shutdown();
}

/// Balance, not presence: on a one-line document the walk is over before the
/// client answers the `create`, so there is nothing to begin. That the `end` is
/// owed on every exit path is asserted deterministically in the unit tests
/// (`dropping_a_begun_progress_ends_it`); this checks the two never diverge in
/// the real exchange.
#[test]
fn progress_stays_balanced_when_a_document_closes() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull_and_progress());
    client.answer_base_pull();
    client.did_open(URI, BAD_BOTH, 1);
    client.answer(PROGRESS_CREATE, json!(null));
    client.did_close(URI);

    let notes = client.drain_notifications(QUIET);
    let kinds = progress_kinds(&notes);
    assert_eq!(
        kinds.iter().filter(|k| *k == "end").count(),
        kinds.iter().filter(|k| *k == "begin").count(),
        "every begin is ended: {kinds:?}"
    );
    client.shutdown();
}

/// A client may advertise `window.workDoneProgress` and still refuse a token.
/// Asking again on every document puts an error in the user's log for a feature
/// it will never grant, so the refusal corrects what the client advertised.
#[test]
fn a_client_that_refuses_the_create_is_not_asked_again() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull_and_progress());
    client.answer_base_pull();

    client.did_open(URI, BAD_BOTH, 1);
    client.refuse(PROGRESS_CREATE);
    let _ = client.wait_for("textDocument/publishDiagnostics");

    // No `create` is answered for this one: asking again is what the fix stops,
    // so `wait_for` would block on a request that never comes.
    let second = "file:///b.fix";
    client.did_open(second, BAD_BOTH, 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(
        published["uri"], second,
        "the second document is still validated"
    );

    let notes = client.drain_notifications(QUIET);
    assert!(
        progress_kinds(&notes).is_empty(),
        "and no progress is reported under a token that was refused: {notes:?}"
    );
    client.shutdown();
}

/// A regression net, not the proof: an edit arriving inside the debounce window
/// is usually coalesced before any walk starts, so this rarely creates the race
/// it guards against. What the fix actually states is asserted deterministically
/// in `a_walk_about_text_that_has_moved_is_not_accepted`.
#[test]
fn no_publish_ever_carries_a_version_the_document_has_left() {
    let mut client = TestClient::start();
    client.initialize(&["utf-8"]);
    let long = vec![BAD_BOTH; MANY].join("\n");
    client.did_open(URI, &long, 1);
    client.did_change_full(URI, SOUND, 2);

    let notes = client.drain_notifications(QUIET);
    for (method, params) in &notes {
        if method == "textDocument/publishDiagnostics" && params["uri"] == URI {
            assert_eq!(
                params["version"], 2,
                "a publish about text that has moved: {params}"
            );
        }
    }
    client.shutdown();
}

#[test]
fn fixt_application_tables_publish_unknown_types_without_a_session_layer() {
    let mut client = TestClient::start();
    open(
        &mut client,
        "8=FIXT.1.1|35=U1|1128=7|\n8=FIXT.1.1|35=U1|1128=8|\n8=FIXT.1.1|35=U1|1128=9|",
    );
    let published = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("fixt_application_codes", published);
    client.shutdown();
}

#[test]
fn a_logon_does_not_supply_an_application_default_to_another_line() {
    let mut client = TestClient::start();
    open(
        &mut client,
        "8=FIXT.1.1|35=A|1137=9|\n8=FIXT.1.1|35=D|55=X|9000=x|",
    );
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(unknown_findings(&published), []);
    let problems = published["diagnostics"].as_array().unwrap();
    let version_problems: Vec<_> = problems
        .iter()
        .filter(|diagnostic| diagnostic["code"] == "unknownVersion")
        .collect();
    insta::assert_json_snapshot!("logon_application_default", version_problems);
    client.shutdown();
}

#[test]
fn administrative_selectors_are_reported_without_an_application_default() {
    let mut client = TestClient::start();
    open(&mut client, "8=FIXT.1.1|35=0|1128=9|");
    let published = client.wait_for("textDocument/publishDiagnostics");
    let problems = published["diagnostics"].as_array().unwrap();
    let problem = problems
        .iter()
        .find(|diagnostic| diagnostic["code"] == "unknownVersion")
        .unwrap();
    insta::assert_json_snapshot!("admin_selector", problem);
    assert_eq!(unknown_findings(&published), []);
    client.shutdown();
}

#[test]
fn missing_message_type_and_integrity_fields_keep_their_existing_rule_controls() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, "8=FIX.4.4|55=X|", 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    insta::assert_json_snapshot!("missing_message_type", published);
    pull(
        &mut client,
        json!({"diagnostics": {"rules": {"unknownMsgType": {"severity": "info"}}}}),
    );
    let notes = client.drain_notifications(QUIET);
    let published = last_publish(&notes, URI).expect("republished");
    insta::assert_json_snapshot!("regraded_missing_message_type", published);
    pull(
        &mut client,
        json!({"diagnostics": {"rules": {"unknownMsgType": false}}}),
    );
    let notes = client.drain_notifications(QUIET);
    let published = last_publish(&notes, URI).expect("republished");
    let mut found = codes(&published);
    found.sort();
    assert_eq!(found, ["bodyLength", "checkSum"]);
    client.shutdown();
}

#[test]
fn disabling_resolution_diagnostics_never_selects_an_application() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    client.did_open(URI, "8=FIXT.1.1|35=U1|9000=x|", 1);
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert!(codes(&published)
        .iter()
        .any(|code| code == "unknownVersion"));
    assert_eq!(unknown_findings(&published), []);
    pull(
        &mut client,
        json!({"diagnostics": {"rules": {"unknownVersion": false}}}),
    );
    let notes = client.drain_notifications(QUIET);
    let published = last_publish(&notes, URI).expect("republished");
    assert!(!codes(&published)
        .iter()
        .any(|code| code == "unknownVersion"));
    assert_eq!(unknown_findings(&published), []);
    client.shutdown();
}

#[test]
fn invalid_and_repeated_selectors_publish_resolution_errors_without_body_guesses() {
    let lines = [
        "8=FIXT.1.1|35=D|1128=99|9000=x|",
        "8=FIXT.1.1|35=D|1128=9|1128=9|9000=x|",
        "8=FIX.4.4|8=FIX.4.4|35=D|9000=x|",
        "8=FIX.4.4|35=D|35=D|9000=x|",
        "8=FIXT.1.1|35=D|1128=9|1156=0|1156=0|9000=x|",
        "8=FIXT.1.1|35=D|1128=9|1129=sample|1129=sample|9000=x|",
        "8=FIXT.1.1|35=D|1128=9|1156=4294967295|9000=x|",
    ];
    let mut client = TestClient::start();
    open(&mut client, &lines.join("\n"));
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(unknown_findings(&published), []);
    let problems = published["diagnostics"].as_array().unwrap();
    let version_problems: Vec<_> = problems
        .iter()
        .filter(|diagnostic| diagnostic["code"] == "unknownVersion")
        .collect();
    insta::assert_json_snapshot!("invalid_selectors", version_problems);
    client.shutdown();
}

#[test]
fn analysis_limit_keeps_neighbors_and_recovers_across_edits_and_pulls() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    let settings = json!({"diagnostics":{"rules":{
        "unknownVersion":false,"dictionaryVersion":false,"integrity":false,
        "unknownMsgType":false,"unknownTag":false
    }}, "limits":{"lineBytes":SOUND.len(),"fieldsPerLine":8}});
    pull(&mut client, settings.clone());
    client.did_open(URI, &format!("{SOUND}\r\n{SOUND}x\r\n{SOUND}"), 1);
    let report = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&report), ["analysisLimit"]);
    let warning = &report["diagnostics"][0];
    assert_eq!(warning["severity"], 2);
    assert_eq!(
        warning["range"],
        json!({"start":{"line":1,"character":0},"end":{"line":1,"character":0}})
    );
    assert!(warning["message"].as_str().unwrap().contains("lineBytes"));
    for line in [0, 2] {
        assert!(!client.hover(URI, line, 1).unwrap().is_null());
    }
    assert!(client.hover(URI, 1, 1).unwrap().is_null());
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":URI,"version":2},
            "contentChanges":[{"range":{"start":{"line":1,"character":SOUND.len()},
                "end":{"line":1,"character":SOUND.len()+1}},"text":""}]
        }),
    );
    let cleared = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(cleared["version"], 2);
    assert!(codes(&cleared).is_empty());
    assert!(!client.hover(URI, 1, 1).unwrap().is_null());
    client.did_change_full(
        URI,
        "log [S] 8=FIX.4.4\x0135=0\x0155=é\x0149=\x0149=\x0149=\x0149=\x0149=\x0149=\x01",
        3,
    );
    let report = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&report), ["analysisLimit"]);
    assert!(report["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("fieldsPerLine"));
    let mut disabled = settings.clone();
    disabled["diagnostics"]["enabled"] = json!(false);
    pull(&mut client, disabled);
    assert!(codes(&client.wait_for("textDocument/publishDiagnostics")).is_empty());
    pull(&mut client, settings.clone());
    assert_eq!(
        codes(&client.wait_for("textDocument/publishDiagnostics")),
        ["analysisLimit"]
    );
    let mut raised = settings;
    raised["limits"]["fieldsPerLine"] = json!(9);
    pull(&mut client, raised);
    assert!(codes(&client.wait_for("textDocument/publishDiagnostics")).is_empty());
    assert!(!client.hover(URI, 0, 8).unwrap().is_null());
    client.did_close(URI);
    client.did_open(URI, SOUND, 1);
    assert!(!client.hover(URI, 0, 1).unwrap().is_null());
    client.shutdown();
}

#[test]
fn oversized_modeline_is_ignored_and_reappears_at_the_inclusive_limit() {
    let directive = "# fix: hover.enabled=false typo=1";
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    pull(
        &mut client,
        json!({"limits":{"lineBytes":directive.len()-1}}),
    );
    client.did_open(URI, &format!("{directive}\n8=FIX.4.4|35=0|"), 1);
    let report = client.wait_for("textDocument/publishDiagnostics");
    assert!(codes(&report).contains(&"analysisLimit".into()));
    assert!(!codes(&report).contains(&"modeline".into()));
    assert!(!client.hover(URI, 1, 1).unwrap().is_null());
    pull(&mut client, json!({"limits":{"lineBytes":directive.len()}}));
    let report = last_publish(&client.drain_notifications(QUIET), URI).unwrap();
    assert!(!codes(&report).contains(&"analysisLimit".into()));
    assert!(codes(&report).contains(&"modeline".into()));
    assert!(client.hover(URI, 1, 1).unwrap().is_null());
    client.did_change_full(URI, &format!("{directive} \n8=FIX.4.4|35=0|"), 2);
    let report = last_publish(&client.drain_notifications(QUIET), URI).unwrap();
    assert!(codes(&report).contains(&"analysisLimit".into()));
    assert!(!codes(&report).contains(&"modeline".into()));
    assert!(!client.hover(URI, 1, 1).unwrap().is_null());
    client.shutdown();
}

#[test]
fn skipped_lines_share_the_document_diagnostic_quota() {
    for rules in [
        json!({}),
        json!({"unknownVersion":false,"dictionaryVersion":false,"integrity":false,
            "unknownMsgType":false,"unknownTag":false}),
    ] {
        let mut client = TestClient::start();
        client.initialize_with(json!({
            "capabilities": {},
            "initializationOptions":{"fix":{"diagnostics":{"rules":rules},
                "limits":{"lineBytes":12,"fieldsPerLine":1,"diagnosticsPerDocument":1}}}
        }));
        client.did_open(URI, "#\n[S] 8=|1=\n1234567890123\n1=|1=", 1);
        let report = last_publish(&client.drain_notifications(QUIET), URI).unwrap();
        assert_eq!(codes(&report), ["analysisLimit", "truncated"]);
        assert_eq!(report["diagnostics"][0]["range"]["start"]["line"], 1);
        assert_eq!(
            report["diagnostics"][1]["message"],
            "2 more problems not shown"
        );
        client.shutdown();
    }
}

#[test]
fn a_pending_limit_increase_uses_the_latest_edge_text_when_enabling_modelines() {
    let mut client = TestClient::start();
    client.initialize_caps(TestClient::caps_with_pull());
    client.answer_base_pull();
    pull(
        &mut client,
        json!({"limits":{"lineBytes":20},"overrides":{"modeline":false}}),
    );
    client.did_open(URI, "# fix: hover.enabled=true\n8=FIX.4.4|35=0|", 1);
    assert_eq!(
        client.wait_for("textDocument/publishDiagnostics")["version"],
        1
    );
    assert!(!client.hover(URI, 1, 1).unwrap().is_null());

    client.notify("workspace/didChangeConfiguration", json!({"settings":null}));
    let (request, method, _) = client.recv_server_request();
    assert_eq!(method, "workspace/configuration");
    client.did_change_full(URI, "# fix: hover.enabled=false\n8=FIX.4.4|35=0|", 2);
    client.reply(
        request,
        json!([{"limits":{"lineBytes":50},"overrides":{"modeline":true}}]),
    );
    let report = last_publish(&client.drain_notifications(QUIET), URI).unwrap();
    assert_eq!(report["version"], 2);
    assert!(!codes(&report).contains(&"analysisLimit".into()));
    assert!(client.hover(URI, 1, 1).unwrap().is_null());
    client.shutdown();
}

#[test]
fn multiline_data_edits_revalidate_the_record_and_preserve_the_next_message() {
    // The second row begins with tag-shaped payload bytes.
    let first = harness::frame("FIX.4.4", "35=A|95=8|96=A\r\n777=X|354=1|355=€|");
    let next = harness::frame("FIX.4.4", "35=5|354=1|355=é|");
    let text = format!("{first}\r\n{next}");
    let mut client = TestClient::start();
    client.initialize(&["utf-16"]);
    client.did_open(URI, &text, 1);
    let initial = client.wait_for("textDocument/publishDiagnostics");
    let diagnostics = initial["diagnostics"].as_array().unwrap();
    let lengths: Vec<_> = diagnostics
        .iter()
        .filter(|diag| diag["code"] == "dataLength")
        .collect();
    assert_eq!(lengths.len(), 2, "{initial}");
    assert_eq!(
        lengths[0]["range"]["start"],
        json!({"line":1, "character":10})
    );
    assert_eq!(lengths[1]["range"]["start"]["line"], 2);
    assert!(!diagnostics.iter().any(|diag| diag["code"] == "unknownTag"));

    let digit = text.find("95=8").unwrap() + 3;
    client.notify("textDocument/didChange", json!({
        "textDocument": {"uri": URI, "version": 2},
        "contentChanges": [{
            "range": { "start": {"line":0, "character":digit}, "end":{"line":0, "character":digit+1} },
            "text":"1"
        }]
    }));
    let changed = client.wait_for("textDocument/publishDiagnostics");
    let diagnostics = changed["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag["code"] == "dataFraming" && diag["range"]["start"]["line"] == 0),
        "{changed}"
    );
    assert!(!diagnostics
        .iter()
        .any(|diag| diag["range"]["start"]["line"] == 1));
    assert!(diagnostics
        .iter()
        .any(|diag| diag["code"] == "dataLength" && diag["range"]["start"]["line"] == 2));

    let mut fresh = TestClient::start();
    fresh.initialize(&["utf-16"]);
    fresh.did_open(URI, &text.replacen("95=8", "95=1", 1), 2);
    assert_eq!(changed, fresh.wait_for("textDocument/publishDiagnostics"));
    fresh.shutdown();
    client.shutdown();
}

#[test]
fn appending_data_after_the_last_lf_matches_a_fresh_open() {
    let payload = "A\n777=XX";
    let next = harness::frame("FIX.4.4", "35=5|354=1|355=é|");
    for (limit, initial_code) in [(512, "dataFraming"), (45, "analysisLimit")] {
        let body = format!(
            "35=A|49={}|95={}|96={payload}|",
            "S".repeat(60),
            payload.len()
        );
        let record = harness::frame("FIX.4.4", &body);
        let (head, continuation) = record.split_once('\n').unwrap();
        let options = json!({
            "capabilities": {},
            "initializationOptions": {"fix": {"limits": {"lineBytes": limit}}}
        });
        let mut client = TestClient::start();
        client.initialize_with(options.clone());
        client.did_open(URI, &format!("{head}\n"), 1);
        let initial = client.wait_for("textDocument/publishDiagnostics");
        assert_eq!(codes(&initial), [initial_code], "{initial}");

        let tail = format!("{continuation}\n{next}");
        let at = json!({"line": 1, "character": 0});
        client.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": URI, "version": 2},
                "contentChanges": [{"range": {"start": at, "end": at}, "text": tail}]
            }),
        );
        let changed = client.wait_for("textDocument/publishDiagnostics");

        let mut fresh = TestClient::start();
        fresh.initialize_with(options);
        fresh.did_open(URI, &format!("{record}\n{next}"), 2);
        let reopened = fresh.wait_for("textDocument/publishDiagnostics");
        assert_eq!(changed, reopened, "lineBytes={limit}");
        let expected = if limit >= head.len() {
            vec!["dataLength"]
        } else {
            vec!["analysisLimit", "dataLength"]
        };
        assert_eq!(codes(&changed), expected, "{changed}");
        assert_eq!(
            changed["diagnostics"].as_array().unwrap().last().unwrap()["range"]["start"]["line"],
            2
        );
        fresh.shutdown();
        client.shutdown();
    }
}

#[test]
fn an_uncertain_multiline_tail_resumes_at_the_next_independent_frame() {
    let next = harness::frame("FIX.4.4", "35=5|354=1|355=é|");
    for head in [
        "8=FIX.4.4|9=999|35=A|95=99|96=A".to_owned(),
        // Both BodyLength declarations locate the same real trailer.
        {
            let outer_body = format!(
                "35=A|95=99|96=A\n9099=inside\n{}",
                next.rsplit_once("10=").unwrap().0
            );
            format!("8=FIX.4.4|9={}|35=A|95=99|96=A", outer_body.len())
        },
    ] {
        let mut client = TestClient::start();
        open(&mut client, &format!("{head}\n9099=inside\n{next}"));
        let published = client.wait_for("textDocument/publishDiagnostics");
        let diagnostics = published["diagnostics"].as_array().unwrap();
        assert!(
            diagnostics
                .iter()
                .any(|diag| diag["code"] == "dataFraming" && diag["range"]["start"]["line"] == 0),
            "{published}"
        );
        assert!(!diagnostics
            .iter()
            .any(|diag| diag["range"]["start"]["line"] == 1));
        assert!(diagnostics
            .iter()
            .any(|diag| diag["code"] == "dataLength" && diag["range"]["start"]["line"] == 2));
        client.shutdown();
    }
}

#[test]
fn fixing_a_trailer_on_a_continuation_remeasures_the_earlier_length() {
    let record = harness::frame("FIX.4.4", "35=A|95=1|96=A\r\n777=X|");
    let last = record.split_once('\n').unwrap().1;
    let column = last.find("10=").unwrap() + 3;
    let digit = &last[column..column + 1];
    let mut broken = record.clone();
    let offset = record.len() - last.len() + column;
    broken.replace_range(offset..offset + 1, "x");

    let mut client = TestClient::start();
    open(&mut client, &format!("{broken}\n{SOUND}"));
    let initial = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&initial), ["dataFraming"], "{initial}");

    client.notify("textDocument/didChange", json!({
        "textDocument": {"uri": URI, "version": 2},
        "contentChanges": [{
            "range": { "start": {"line":1, "character":column}, "end":{"line":1, "character":column+1} },
            "text":digit
        }]
    }));
    let updated = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&updated), ["dataLength"], "{updated}");
    let finding = &updated["diagnostics"][0];
    assert_eq!(finding["range"]["start"]["line"], 0);
    assert!(finding["message"]
        .as_str()
        .unwrap()
        .contains("observed 8 bytes"));
    client.shutdown();
}

#[test]
fn a_plausible_field_after_an_embedded_delimiter_cannot_split_a_bounded_record() {
    let bad = harness::frame("FIX.4.4", "35=A|95=1|96=X|49=A\nB|99999=FAKE|");
    let mut client = TestClient::start();
    open(&mut client, &format!("{bad}\n{SOUND}"));
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&published), ["dataFraming"], "{published}");
    assert_eq!(published["diagnostics"][0]["range"]["start"]["line"], 0);
    client.shutdown();
}

#[test]
fn an_unterminated_scalar_after_data_cannot_introduce_a_fragment_on_the_next_row() {
    let bad = "8=FIX.4.4|9=999|35=A|95=1|96=X|49=A";
    let next = harness::frame("FIX.4.4", "35=5|354=1|355=é|");
    for (gap, next_row) in [("", 1), ("\r\n", 2), ("99999=FAKE|\r\n", 2)] {
        let mut client = TestClient::start();
        open(&mut client, &format!("{bad}\r\n{gap}{next}"));
        let found = client.wait_for("textDocument/publishDiagnostics");
        assert_eq!(codes(&found), ["dataFraming", "dataLength"], "{found}");
        assert_eq!(found["diagnostics"][0]["range"]["start"]["line"], 0);
        assert_eq!(found["diagnostics"][1]["range"]["start"]["line"], next_row);
        client.shutdown();
    }
}

#[test]
fn a_bounded_multiline_record_over_the_probe_limit_is_skipped_once() {
    let limit = 45;
    let payload = "A\r\n99999=inside";
    let body = format!(
        "35=A|49={}|95={}|96={payload}|",
        "s".repeat(60),
        payload.len()
    );
    let oversized = harness::frame("FIX.4.4", &body);
    let next = harness::frame("FIX.4.4", "35=5|354=1|355=é|");
    assert!(oversized.find("95=").unwrap() > limit && next.len() <= limit);
    let mut client = TestClient::start();
    client.initialize_with(json!({
        "capabilities": {},
        "initializationOptions": {"fix": {"limits": {"lineBytes": limit}}}
    }));
    client.did_open(URI, &format!("{oversized}\r\n{next}"), 1);
    let found = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(codes(&found), ["analysisLimit", "dataLength"], "{found}");
    assert_eq!(found["diagnostics"][0]["range"]["start"]["line"], 0);
    assert_eq!(found["diagnostics"][1]["range"]["start"]["line"], 2);
    client.shutdown();
}

#[test]
fn a_complete_single_row_with_data_preserves_the_following_fragment() {
    // A bad BodyLength still permits ordinary row diagnostics when CheckSum terminates the row.
    for ending in ["10=000", "10=000|"] {
        let single = format!("8=FIX.4.4|9=999|35=A|95=1|96=X|49=A|{ending}");
        let mut client = TestClient::start();
        open(&mut client, &format!("{single}\n35=0|"));
        let published = client.wait_for("textDocument/publishDiagnostics");
        let diagnostics = published["diagnostics"].as_array().unwrap();
        assert!(diagnostics
            .iter()
            .any(|diag| diag["code"] == "bodyLength" && diag["range"]["start"]["line"] == 0));
        assert!(diagnostics
            .iter()
            .any(|diag| diag["code"] == "beginString" && diag["range"]["start"]["line"] == 1));
        assert!(!codes(&published).contains(&"dataFraming".into()));
        client.shutdown();
    }
}
