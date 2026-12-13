use crate::codec::{DataLengthCause, LineAnalysis, MessageAnalysis};
use crate::ctx::{analyze, Ctx};
use crate::dictionary::parse::{fixtures, parse_quickfix_bytes};
use crate::dictionary::{binding, bundled, Dict, Version};
use std::collections::BTreeMap;

fn frame(version: &str, body: &[u8], separator: u8) -> Vec<u8> {
    let separator_char = char::from(separator);
    let mut bytes = format!(
        "8={version}{separator_char}9={}{separator_char}",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes.extend_from_slice(b"10=000");
    bytes.push(separator);
    bytes
}

fn decode(bytes: &[u8], ctx: &Ctx) -> MessageAnalysis {
    let LineAnalysis::Message(message) = analyze(bytes, ctx) else {
        panic!("expected message")
    };
    message
}

#[test]
fn every_active_xml_association_accepts_correct_and_measures_wrong_length() {
    let metadata =
        roxmltree::Document::parse(include_str!("../../../xml/standard/FIXLatest-metadata.xml"))
            .unwrap();
    let pairs: BTreeMap<u32, u32> = metadata
        .descendants()
        .filter_map(|field| {
            Some((
                field.attribute("id")?.parse().ok()?,
                field.attribute("lengthId")?.parse().ok()?,
            ))
        })
        .collect();
    let mut count_by_version = Vec::new();
    for version in Version::ALL {
        let version_name = version.as_str();
        let name = version_name.replace('.', "");
        let xml = std::fs::read_to_string(format!(
            "{}/xml/standard/{name}.xml",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let fields = roxmltree::Document::parse(&xml).unwrap();
        let ctx = Ctx::for_test(version_name);
        let begin = binding::transport_begin_string(version_name);
        let msg = if version == Version::Fixt11 { "A" } else { "D" };
        let mut count = 0;
        for data in fields.descendants().filter(|field| {
            field.attribute("type").is_some_and(|datatype| {
                datatype.eq_ignore_ascii_case("DATA") || datatype.eq_ignore_ascii_case("XMLDATA")
            })
        }) {
            let tag: u32 = data.attribute("number").unwrap().parse().unwrap();
            let length = pairs[&tag];
            assert_eq!(
                Dict::Static(bundled(version)).data_length_tag(tag),
                Some(length)
            );
            count += 1;
            for declared in [1, 3] {
                let body = format!("35={msg}|{length}={declared}|{tag}=€|");
                let bytes = frame(begin, body.as_bytes(), b'|');
                let message = decode(&bytes, &ctx);
                assert_eq!(
                    message
                        .first(tag)
                        .unwrap_or_else(|| panic!(
                            "{version_name} {tag} {:?}",
                            message.data_length_issues
                        ))
                        .value(&bytes),
                    "€".as_bytes()
                );
                if declared == 3 {
                    assert!(message.data_length_issues.is_empty());
                } else {
                    assert_eq!(message.data_length_issues.len(), 1);
                    assert_eq!(
                        message.data_length_issues[0].cause,
                        DataLengthCause::Mismatch {
                            declared,
                            observed: 3
                        }
                    );
                }
            }
        }
        count_by_version.push(count);
    }
    assert_eq!(count_by_version, [3, 3, 14, 16, 16, 16, 23, 24, 7]);
}

#[test]
fn a_payload_can_contain_the_delimiter_nul_non_utf8_newlines_and_fake_selectors() {
    let ctx = Ctx::for_test("FIX.4.4");
    for separator in [1, b'|', b'^'] {
        let payload = [b"A\x01\0\xff\r\n1128=FAKE".as_slice(), &[separator], b"Z\n"].concat();
        let body = [
            format!("35=A{0}95={1}{0}96=", char::from(separator), payload.len()).as_bytes(),
            &payload,
            &[separator],
            b"49=END",
            &[separator],
        ]
        .concat();
        let bytes = frame("FIX.4.4", &body, separator);
        let message = decode(&bytes, &ctx);
        assert!(message.data_length_issues.is_empty());
        assert_eq!(message.first(96).unwrap().value(&bytes), payload);
        assert_eq!(message.first(49).unwrap().value(&bytes), b"END");
        assert!(message.first(1128).is_none());
    }
}

#[test]
fn observable_faults_without_an_independent_payload_end_stop_the_tail() {
    let ctx = Ctx::for_test("FIX.4.4");
    for (body, cause) in [
        ("35=5|354=4|355=€|", DataLengthCause::Boundary),
        ("35=A|95=8|96=A|B|", DataLengthCause::Overrun),
        ("35=A|95=bad|96=X|", DataLengthCause::InvalidLength),
        (
            "35=A|95=184467440737095516160|96=X|",
            DataLengthCause::InvalidLength,
        ),
        ("35=A|95=1|49=BUY|96=X|", DataLengthCause::MissingLength),
        ("35=5|355=€|", DataLengthCause::MissingLength),
        ("35=A|95=1|96=AB|49=HIDDEN|", DataLengthCause::Boundary),
    ] {
        let bytes = frame("FIX.4.4", body.as_bytes(), b'|');
        let message = decode(&bytes, &ctx);
        assert_eq!(message.data_length_issues.len(), 1, "{body}");
        assert_eq!(message.data_length_issues[0].cause, cause, "{body}");
        assert!(message.has_uncertain_data());
        assert!(message.first(10).is_none());
    }
}

#[test]
fn an_invalid_length_is_reported_only_after_a_known_field_boundary() {
    let ctx = Ctx::for_test("FIX.4.4");
    let ambiguous = frame("FIX.4.4", b"35=B|95=1|96=X|354=bad|355=Y|", b'|');
    let message = decode(&ambiguous, &ctx);
    let [issue] = message.data_length_issues.as_ref() else {
        panic!("expected one framing finding")
    };
    assert_eq!((issue.tag, issue.cause), (96, DataLengthCause::Boundary));
    assert_eq!(
        &ambiguous[issue.range.start.index()..issue.range.end.index()],
        b"96"
    );
    assert!(message.first(354).is_none());
    assert!(message.first(355).is_none());

    let standalone = frame("FIX.4.4", b"35=B|354=bad|355=Y|", b'|');
    let message = decode(&standalone, &ctx);
    let [issue] = message.data_length_issues.as_ref() else {
        panic!("expected the invalid length")
    };
    assert_eq!(
        (issue.tag, issue.cause),
        (355, DataLengthCause::InvalidLength)
    );
    assert_eq!(
        &standalone[issue.range.start.index()..issue.range.end.index()],
        b"bad"
    );
}

#[test]
fn custom_relationships_are_bound_within_the_same_group_entry() {
    let xml = r#"<fix version="FIX.4.4"><header><field name="BeginString"/><field name="MsgType"/></header><messages>
        <message name="Order" msgtype="D" msgcat="app"><group name="NoItems"><field name="Key"/><field name="Size"/><field name="Opaque"/></group></message>
        </messages><fields><field number="8" name="BeginString" type="STRING"/><field number="35" name="MsgType" type="STRING"/>
        <field number="9122" name="NoItems" type="NUMINGROUP"/><field number="9121" name="Key" type="STRING"/>
        <field number="9200" name="Size" type="INT"/><field number="9100" name="Opaque" type="DATA" lengthId="9200"/>
        </fields></fix>"#;
    let ctx = Ctx::for_test_with_dict(
        "FIX.4.4",
        parse_quickfix_bytes(&fixtures::source("venue.xml", xml.to_owned())).unwrap(),
    );
    let bytes = frame(
        "FIX.4.4",
        b"35=D|9122=2|9121=A|9200=1|9100=X|9121=B|9200=1|9100=XYZ|",
        b'|',
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(message.data_length_issues.len(), 1);
    let issue = &message.data_length_issues[0];
    assert_eq!(
        issue.cause,
        DataLengthCause::Mismatch {
            declared: 1,
            observed: 3
        }
    );
    let lengths: Vec<_> = message
        .fields
        .iter()
        .filter(|field| field.tag == 9200)
        .collect();
    assert_ne!(lengths[0].group_idx(), lengths[1].group_idx());
    assert_eq!(issue.range.start, lengths[1].value_start());

    let nested = xml.replace(r#"<group name="NoItems">"#,r#"<group name="NoOrders"><field name="OrderKey"/><group name="NoItems">"#)
        .replace("</group></message>", "</group></group></message>")
        .replace("</fields>", r#"<field number="9399" name="NoOrders" type="NUMINGROUP"/><field number="9398" name="OrderKey" type="STRING"/></fields>"#);
    let ctx = Ctx::for_test_with_dict(
        "FIX.4.4",
        parse_quickfix_bytes(&fixtures::source("venue.xml", nested)).unwrap(),
    );
    let bytes=frame("FIX.4.4",b"35=D|9399=2|9398=outer1|9122=1|9121=A|9200=1|9100=X|9398=outer2|9122=1|9121=A|9200=2|9100=XYZ|",b'|');
    let message = decode(&bytes, &ctx);
    let lengths: Vec<_> = message
        .fields
        .iter()
        .filter(|field| field.tag == 9200)
        .collect();
    let first = lengths[0].group_idx().unwrap();
    let second = lengths[1].group_idx().unwrap();
    assert_ne!(
        message.groups[first as usize].parent_idx(),
        message.groups[second as usize].parent_idx()
    );
    assert_eq!(message.data_length_issues.len(), 1);
    assert_eq!(
        message.data_length_issues[0].range.start,
        lengths[1].value_start()
    );

    let xml = xml.replace(
        r#"<field name="Size"/><field name="Opaque"/></group>"#,
        r#"<field name="Size"/></group><field name="Opaque"/>"#,
    );
    let ctx = Ctx::for_test_with_dict(
        "FIX.4.4",
        parse_quickfix_bytes(&fixtures::source("venue.xml", xml)).unwrap(),
    );
    let bytes = frame(
        "FIX.4.4",
        b"35=D|9122=1|9121=A|9200=2|9100=AB|49=FALSE|",
        b'|',
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Ownership
    );
    assert!(message.first(49).is_none());
}

#[test]
fn an_embedded_terminator_does_not_authorize_scalar_fields_across_a_newline() {
    let bytes = frame("FIX.4.4", b"35=A|95=1|96=X|49=A\nB|55=FAKE|", b'|');
    let message = decode(&bytes, &Ctx::for_test("FIX.4.4"));
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Boundary
    );
    assert!(message.first(49).is_none());
    assert!(message.first(55).is_none());
}

#[test]
fn byte_decoder_and_native_analysis_share_the_same_data_ownership_checks() {
    let bytes = frame("FIX.4.4", b"35=A|95=4|96=A|\x00\xff|49=END|", b'|');
    let dictionary = Dict::Static(bundled(Version::Fix44));
    let native = decode(&bytes, &Ctx::for_test("FIX.4.4"));
    let byte_analysis = crate::codec::decode(&bytes, &dictionary, &"FIX.4.4".into());
    let binary = byte_analysis.message().unwrap();
    assert_eq!(binary.first(96).unwrap().value(&bytes), b"A|\x00\xff");
    assert_eq!(
        native.first(96).unwrap().span(),
        binary.first(96).unwrap().span()
    );
}

#[test]
fn the_actual_data_tag_selects_a_shared_custom_length_and_repurposed_tags_stay_scalar() {
    let custom = fixtures::quickfix(
        "FIX.4.4",
        r#"
        <field number="9102" name="Count" type="INT"/>
        <field number="9001" name="PayloadA" type="DATA" lengthId="9102"/>
        <field number="9002" name="PayloadB" type="XMLData" lengthId="9102"/>
        <field number="95" name="ScalarCount" type="INT"/>
        <field number="96" name="ScalarText" type="STRING"/>"#,
    );
    let ctx = Ctx::for_test_with_dict("FIX.4.4", custom);
    let bytes = frame(
        "FIX.4.4",
        b"35=D|95=1|96=SCALAR|9102=3|9001=A|B|9102=1|9002=ABC|",
        b'|',
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(message.first(96).unwrap().value(&bytes), b"SCALAR");
    assert_eq!(message.first(9001).unwrap().value(&bytes), b"A|B");
    assert_eq!(message.data_length_issues.len(), 1);
    assert_eq!(message.data_length_issues[0].tag, 9002);
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Mismatch {
            declared: 1,
            observed: 3
        }
    );
}

#[test]
fn fixt_header_uses_transport_and_a_body_claim_cannot_borrow_its_extent() {
    let xml = r#"<fix version="FIX.5.0SP2"><messages><message name="Order" msgtype="D" msgcat="app"></message></messages><fields>
        <field number="91" name="BodyText" type="STRING"/></fields></fix>"#;
    let bytes = frame("FIXT.1.1", b"35=D|90=3|91=A|B|55=TAIL|", b'|');
    let ctx = Ctx::for_test_with_dict(
        "FIX.5.0SP2",
        parse_quickfix_bytes(&fixtures::source("app.xml", xml.to_owned())).unwrap(),
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(message.first(91).unwrap().value(&bytes), b"A|B");
    assert!(message.data_length_issues.is_empty());
    let conflict = xml.replace("</message>", r#"<field name="BodyText"/></message>"#);
    let ctx = Ctx::for_test_with_dict(
        "FIX.5.0SP2",
        parse_quickfix_bytes(&fixtures::source("conflict.xml", conflict)).unwrap(),
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(message.data_length_issues.len(), 1);
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Ownership
    );
    assert!(message.first(55).is_none());
}

#[test]
fn application_group_can_reuse_a_transport_header_tag_with_its_own_length() {
    let xml = r#"<fix version="FIX.5.0SP2"><messages><message name="Order" msgtype="D" msgcat="app"><group name="NoItems"><field name="Key"/><field name="Size"/><field name="Opaque"/></group></message></messages><fields>
        <field number="9100" name="NoItems" type="NUMINGROUP"/><field number="9101" name="Key" type="STRING"/>
        <field number="9200" name="Size" type="INT"/><field number="91" name="Opaque" type="DATA" lengthId="9200"/></fields></fix>"#;
    let ctx = Ctx::for_test_with_dict(
        "FIX.5.0SP2",
        parse_quickfix_bytes(&fixtures::source("venue.xml", xml.to_owned())).unwrap(),
    );
    let bytes = frame(
        "FIXT.1.1",
        b"35=D|90=3|91=A|B|9100=1|9101=K|9200=1|91=XYZ|",
        b'|',
    );
    let message = decode(&bytes, &ctx);
    assert_eq!(message.first(91).unwrap().value(&bytes), b"A|B");
    let payloads: Vec<_> = message
        .fields
        .iter()
        .filter(|field| field.tag == 91)
        .collect();
    assert_eq!(payloads.len(), 2);
    assert_ne!(payloads[0].owner(), payloads[1].owner());
    assert!(payloads[1].group_idx().is_some());
    assert_eq!(message.data_length_issues.len(), 1);
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Mismatch {
            declared: 1,
            observed: 3
        }
    );
    assert_eq!(
        message.data_length_issues[0].range.start,
        message.first(9200).unwrap().value_start()
    );
    let scalar_xml = xml.replace(r#"type="DATA" lengthId="9200""#, r#"type="STRING""#);
    let ctx = Ctx::for_test_with_dict(
        "FIX.5.0SP2",
        parse_quickfix_bytes(&fixtures::source("venue.xml", scalar_xml)).unwrap(),
    );
    let bytes = frame(
        "FIXT.1.1",
        b"35=D|90=3|91=A|B|9100=1|9101=K|91=SCALAR|55=TAIL|",
        b'|',
    );
    let message = decode(&bytes, &ctx);
    let values: Vec<_> = message
        .fields
        .iter()
        .filter(|field| field.tag == 91)
        .map(|field| field.value(&bytes))
        .collect();
    assert_eq!(values, [b"A|B".as_slice(), b"SCALAR"]);
    assert!(message.data_length_issues.is_empty());
}

#[test]
fn an_unusable_dictionary_association_does_not_blame_the_wire_length() {
    for association in ["", r#" lengthId="9""#, r#" lengthId="9102""#] {
        let custom = fixtures::quickfix(
            "FIX.4.4",
            &format!(
                r#"<field number="9102" name="Text" type="STRING"/>
                <field number="9001" name="Payload" type="DATA"{association}/>"#
            ),
        );
        let ctx = Ctx::for_test_with_dict("FIX.4.4", custom);
        let bytes = frame("FIX.4.4", b"35=D|9102=1|9001=X|55=TAIL|", b'|');
        let message = decode(&bytes, &ctx);
        assert!(message.has_uncertain_data());
        let [issue] = message.data_length_issues.as_ref() else {
            panic!("expected one framing issue")
        };
        assert_eq!(issue.cause, DataLengthCause::UnknownLengthTag);
        assert_eq!(
            &bytes[issue.range.start.index()..issue.range.end.index()],
            b"9001"
        );
        assert!(message.first(55).is_none());
    }
}

#[test]
fn agreeing_lengths_cannot_resolve_a_competing_record_across_a_newline() {
    let next = frame("FIX.4.4", b"35=0|", b'|');
    let body_start = next.windows(5).position(|bytes| bytes == b"35=0|").unwrap();
    let prefix = b"x|10=123|\n";
    let declared = prefix.len() + body_start + 4;
    let body = [
        format!("35=A|95={declared}|96=").as_bytes(),
        prefix,
        &next[..body_start + 5],
    ]
    .concat();
    let capture = frame("FIX.4.4", &body, b'|');
    let message = decode(&capture, &Ctx::for_test("FIX.4.4"));
    assert_eq!(
        message.data_length_issues[0].cause,
        DataLengthCause::Boundary
    );
    assert!(message.first(96).is_none());
}
