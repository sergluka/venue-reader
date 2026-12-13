use super::{actions, apply_document_action_encoded, on_line, resolving_caps, source_params, URI};
use crate::harness::{frame, TestClient, Workspace, CONTENT_MODIFIED};
use lsp_types::PositionEncodingKind;
use serde_json::{json, Value};

fn initialize(settings: Value, apply_edit: bool) -> TestClient {
    let mut client = TestClient::start();
    let mut capabilities = resolving_caps();
    capabilities["general"]["positionEncodings"] = json!(["utf-16"]);
    capabilities["workspace"]["applyEdit"] = json!(apply_edit);
    client.initialize_with(json!({
        "capabilities": capabilities,
        "initializationOptions": { "fix": settings }
    }));
    client
}

fn length_quickfix(client: &mut TestClient, row: u32) -> Value {
    let mut params = on_line(row);
    params["context"]["only"] = json!(["quickfix"]);
    actions(client, params)
        .into_iter()
        .find(|action| action["command"]["command"] == "fix.repairDataLength")
        .expect("guarded data length correction")
}

fn aggregate(client: &mut TestClient) -> Value {
    let mut offered = actions(client, source_params());
    assert_eq!(offered.len(), 1);
    let action = offered.pop().unwrap();
    if action.get("command").is_some() {
        action
    } else {
        client.request("codeAction/resolve", action).unwrap()
    }
}

fn invoke(client: &mut TestClient, action: &Value, text: &str, version: u32) -> String {
    assert!(action.get("edit").is_none());
    let command = &action["command"];
    assert_eq!(command["command"], "fix.repairDataLength");
    client.send_request("workspace/executeCommand", command.clone());
    let (request, method, params) = client.recv_server_request();
    assert_eq!(method, "workspace/applyEdit");
    assert_eq!(
        params["edit"]["documentChanges"][0]["textDocument"],
        json!({"uri": URI, "version": version})
    );
    let fixed = apply_document_action_encoded(text, &params, PositionEncodingKind::UTF16);
    client.reply(request, json!({"applied":true}));
    client.did_change_full(URI, &fixed, i64::from(version + 1));
    fixed
}

fn data_findings(client: &mut TestClient, version: u32) -> Vec<Value> {
    let published = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(published["version"], version);
    published["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["data"]["rule"] == "dataLength")
        .cloned()
        .collect()
}

#[test]
fn explicit_repairs_preserve_the_other_occurrences_and_multibyte_values() {
    let mut client = initialize(json!({}), true);
    let body = "35=5|58=é🙂|354=2|355=é|354=1|355=€|";
    let broken = frame("FIX.4.4", body);
    let corrected = frame("FIX.4.4", &body.replace("354=1", "354=3"));
    let text = format!("{broken}\r\n{broken}");
    client.did_open(URI, &text, 1);
    assert_eq!(data_findings(&mut client, 1).len(), 2);

    let action = length_quickfix(&mut client, 1);
    let partial = invoke(&mut client, &action, &text, 1);
    assert_eq!(partial, format!("{broken}\r\n{corrected}"));
    let remaining = data_findings(&mut client, 2);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["range"]["start"]["line"], 0);

    let action = aggregate(&mut client);
    let fixed = invoke(&mut client, &action, &partial, 2);
    assert_eq!(fixed, format!("{corrected}\r\n{corrected}"));
    assert!(data_findings(&mut client, 3).is_empty());
    client.shutdown();
}

#[test]
fn executing_guarded_fix_all_applies_envelope_and_data_repairs_across_rows() {
    let envelope = frame("FIX.4.4", "35=0|");
    let broken_envelope = envelope.replace("9=5|", "9=1|");
    assert_ne!(broken_envelope, envelope);
    let data = frame("FIX.4.4", "35=5|354=1|355=€|");
    let fixed_data = frame("FIX.4.4", "35=5|354=3|355=€|");
    let gap = "# Unchanged 🙂";
    let original = format!("{broken_envelope}\r\n{data}\r\n{gap}\r\n{broken_envelope}");
    let expected = format!("{envelope}\r\n{fixed_data}\r\n{gap}\r\n{envelope}");
    let mut client = initialize(json!({}), true);
    client.did_open(URI, &original, 1);
    let offered = actions(&mut client, source_params());
    assert_eq!(offered.len(), 1);
    assert_eq!(invoke(&mut client, &offered[0], &original, 1), expected);
    client.shutdown();
}

#[test]
fn checksum_on_a_continuation_row_can_be_repaired_independently_of_data_length() {
    let mut client = initialize(json!({}), true);
    let body = "35=5|354=1|355=AA\nBB|";
    let with_checksum = frame("FIX.4.4", body);
    let fixed = frame("FIX.4.4", &body.replace("354=1", "354=5"));
    // The checksum is already correct for the future DATA edit.
    let broken = fixed.replace("354=5", "354=1");
    client.did_open(URI, &broken, 1);
    let publication = client.wait_for("textDocument/publishDiagnostics");
    let findings = publication["diagnostics"].as_array().unwrap();
    for (code, row) in [("dataLength", 0), ("checkSum", 1)] {
        assert!(findings
            .iter()
            .any(|finding| finding["code"] == code && finding["range"]["start"]["line"] == row));
    }
    let mut request = on_line(0);
    request["context"]["only"] = json!(["quickfix"]);
    let first = actions(&mut client, request);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["command"]["command"], "fix.repairDataLength");

    let mut request = on_line(1);
    request["context"]["only"] = json!(["quickfix"]);
    let second = actions(&mut client, request);
    assert_eq!(second.len(), 1);
    let checksum = &second[0];
    assert_eq!(checksum["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(checksum["diagnostics"][0]["code"], "checkSum");
    let partial = apply_document_action_encoded(&broken, checksum, PositionEncodingKind::UTF16);
    assert_eq!(partial, with_checksum);
    client.did_change_full(URI, &partial, 2);
    let publication = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(publication["version"], 2);
    let findings = publication["diagnostics"].as_array().unwrap();
    assert!(findings
        .iter()
        .any(|finding| finding["code"] == "dataLength"));
    assert!(findings.iter().all(|finding| finding["code"] != "checkSum"));

    let current = length_quickfix(&mut client, 0);
    assert_eq!(invoke(&mut client, &current, &partial, 2), fixed);
    let publication = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(publication["version"], 3);
    assert_eq!(publication["diagnostics"], json!([]));
    client.shutdown();
}

#[test]
fn changing_the_dictionary_invalidates_both_discovered_repairs_at_the_same_version() {
    let workspace = Workspace::new("repair-data-dictionary");
    let path = workspace.write(
        "unpaired.xml",
        include_str!("../../xml/custom/synthetic/oe-fix44.xml"),
    );
    let mut client = initialize(
        json!({
            "allowDictionaryPath":true, "dictionaries":[{"name":"unpaired", "path":path}]
        }),
        true,
    );
    client.did_open(URI, &frame("FIX.4.4", "35=D|354=1|355=€|"), 1);
    assert_eq!(data_findings(&mut client, 1).len(), 1);
    let range = length_quickfix(&mut client, 0);
    let all = aggregate(&mut client);
    client
        .request(
            "workspace/executeCommand",
            json!({
                "command":"fix.useDictionary", "arguments":["unpaired"]
            }),
        )
        .unwrap();
    client.wait_effective(URI, "dictionary", json!("unpaired"));
    assert!(data_findings(&mut client, 1).is_empty());
    for stale in [range, all] {
        assert_eq!(
            client.request("workspace/executeCommand", stale["command"].clone()),
            Err(CONTENT_MODIFIED)
        );
    }
    assert!(!client
        .drain_server_methods(std::time::Duration::from_millis(50))
        .iter()
        .any(|method| method == "workspace/applyEdit"));
    client.shutdown();
}

#[test]
fn manual_correction_is_available_without_command_support() {
    let mut client = initialize(json!({"diagnostics":{"rules":{"integrity":false}}}), false);
    let broken = frame("FIX.4.4", "35=5|354=1|355=€|");
    client.did_open(URI, &broken, 1);
    assert_eq!(data_findings(&mut client, 1).len(), 1);
    let mut params = on_line(0);
    params["context"]["only"] = json!(["quickfix"]);
    assert!(actions(&mut client, params).is_empty());
    client.did_change_full(URI, &broken.replace("354=1", "354=3"), 2);
    assert!(data_findings(&mut client, 2).is_empty());
    client.shutdown();
}

#[test]
fn a_payload_that_can_end_in_soh_has_no_length_correction() {
    let mut client = initialize(json!({}), true);
    let ambiguous = frame("FIX.4.4", "35=5|354=4|355=€|").replace('|', "\x01");
    client.did_open(URI, &ambiguous, 1);
    let found = data_findings(&mut client, 1);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["code"], "dataFraming");
    let mut params = on_line(0);
    params["context"]["only"] = json!(["quickfix"]);
    assert!(actions(&mut client, params).is_empty());
    client.shutdown();
}

#[test]
fn changing_only_the_payload_invalidates_the_old_measurement() {
    let mut client = initialize(json!({"diagnostics":{"rules":{"integrity":false}}}), true);
    let initial = frame("FIX.4.4", "35=5|354=1|355=é|");
    client.did_open(URI, &initial, 1);
    let first = data_findings(&mut client, 1);
    assert!(first[0]["message"]
        .as_str()
        .unwrap()
        .contains("observed 2 bytes"));
    let stale = length_quickfix(&mut client, 0);

    client.did_change_full(URI, &initial.replace('é', "€"), 2);
    let uncertain = data_findings(&mut client, 2);
    assert_eq!(uncertain[0]["code"], "dataFraming");
    assert_eq!(
        client.request("workspace/executeCommand", stale["command"].clone()),
        Err(CONTENT_MODIFIED)
    );
    let mut params = on_line(0);
    params["context"]["only"] = json!(["quickfix"]);
    assert!(actions(&mut client, params).is_empty());

    client.did_change_full(URI, &frame("FIX.4.4", "35=5|354=1|355=€|"), 3);
    let measured = data_findings(&mut client, 3);
    assert!(measured[0]["message"]
        .as_str()
        .unwrap()
        .contains("observed 3 bytes"));
    client.shutdown();
}

#[test]
fn disabling_data_length_keeps_envelope_validation_available() {
    let mut client = initialize(json!({"diagnostics":{"rules":{"dataLength":false}}}), true);
    let text = frame("FIX.4.4", "35=5|354=1|355=€|");
    client.did_open(URI, &text, 1);
    assert!(data_findings(&mut client, 1).is_empty());
    let mut params = on_line(0);
    params["context"]["only"] = json!(["quickfix"]);
    assert!(actions(&mut client, params).is_empty());

    client.did_change_full(URI, "8=FIX.4.4|9=1|35=0|10=000|", 2);
    let published = client.wait_for("textDocument/publishDiagnostics");
    let diagnostics = published["diagnostics"].as_array().unwrap();
    assert!(diagnostics.iter().any(|d| d["code"] == "bodyLength"));
    assert!(diagnostics
        .iter()
        .all(|d| d["data"]["rule"] != "dataLength"));
    client.shutdown();
}

#[test]
fn a_tentative_data_end_must_explain_the_suffix_up_to_the_verified_trailer() {
    let rows = [
        "8=FIX.4.4|9=17|35=A|95=1|96=A|B|10=000|".to_owned(),
        "8=FIX.4.4|9=22|35=A|95=1|96=A|10=000|10=221|".to_owned(),
        frame("FIX.4.4", "35=A|95=1|96=A|10=000|354=1|355=€|"),
        frame("FIX.4.4", "35=A|95=1|96=A|777777=FAKE|bad|"),
        frame("FIX.4.4", "35=A|95=1|96=A|777777=FAKE|95=1|96=C|bad|"),
    ];
    let mut client = initialize(json!({}), true);
    client.did_open(URI, &rows.join("\n"), 1);
    let publication = client.wait_for("textDocument/publishDiagnostics");
    let diagnostics = publication["diagnostics"].as_array().unwrap();
    for (number, row) in rows.iter().enumerate() {
        let start = row.find("96=").unwrap();
        let findings: Vec<_> = diagnostics
            .iter()
            .filter(|finding| finding["range"]["start"]["line"] == number)
            .collect();
        let framing: Vec<_> = findings
            .iter()
            .filter(|finding| finding["code"] == "dataFraming")
            .collect();
        assert_eq!(framing.len(), 1, "{findings:?}");
        assert_eq!(framing[0]["range"]["start"]["character"], start);
        assert!(
            findings.iter().all(
                |finding| !["checkSum", "bodyLength", "dataLength", "unknownTag"]
                    .contains(&finding["code"].as_str().unwrap())
            ),
            "{findings:?}"
        );
        let mut params = on_line(number as u32);
        params["context"]["only"] = json!(["quickfix"]);
        assert!(actions(&mut client, params).is_empty());
    }
    assert!(actions(&mut client, source_params()).is_empty());
    let uncertain = rows.join("\n");
    let measured = frame("FIX.4.4", "35=5|354=1|355=€|");
    let text = format!("{measured}\n{uncertain}");
    client.did_change_full(URI, &text, 2);
    let findings = data_findings(&mut client, 2);
    assert_eq!(
        findings
            .iter()
            .filter(|finding| finding["code"] == "dataLength")
            .count(),
        1
    );
    let action = aggregate(&mut client);
    let fixed = invoke(&mut client, &action, &text, 2);
    assert_eq!(
        fixed,
        format!("{}\n{uncertain}", frame("FIX.4.4", "35=5|354=3|355=€|"))
    );
    assert_eq!(data_findings(&mut client, 3).len(), rows.len());

    let intact = frame("FIX.4.4", "35=A|95=8|96=A|10=000|").replace('|', "\x01");
    client.did_change_full(URI, &intact, 4);
    let publication = client.wait_for("textDocument/publishDiagnostics");
    assert_eq!(publication["version"], 4);
    assert_eq!(publication["diagnostics"], json!([]));
    client.shutdown();
}
