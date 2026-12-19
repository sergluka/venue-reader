use super::{corpus_info, lsp, operation, Prepared};
use serde_json::Value;
use venue_reader::server::instructions;

pub(super) fn frame(body: &str) -> String {
    versioned("FIX.4.4", body)
}

fn versioned(version: &str, body: &str) -> String {
    let prefix = format!("8={version}|9={}|{body}", body.len()).replace('|', "\x01");
    let checksum = prefix.bytes().fold(0u8, u8::wrapping_add);
    format!("{prefix}10={checksum:03}\x01")
}

pub(super) fn records(mode: &str, size: usize) -> Prepared {
    let broken = "8=FIX.4.4|9=99999999|35=A|95=99|96=A\n";
    let shapes = [
        frame("35=0|").replace('\x01', "|"),
        frame("35=A|95=8|96=A\r\n777=X|354=1|355=€|"),
        frame("35=A|95=1|96=A|777777=FAKE|bad|"),
        format!("{broken}fragment"),
        frame("35=D|55=BTCUSD|54=1|"),
    ];
    let mut bounds = Vec::with_capacity(size);
    let mut row = 0;
    let mut input = String::new();
    for message in shapes.iter().cycle().take(size) {
        if row > 0 {
            input.push('\n');
        }
        input.push_str(message);
        let last = row + message.matches('\n').count() as u32;
        // The opaque continuation belongs to the record but is hidden from the codec.
        let visible = if message.starts_with(broken) {
            broken.len()
        } else {
            message.len()
        };
        bounds.push((row, last, visible));
        row = last + 1;
    }
    corpus_info(input.as_bytes());
    operation(
        instructions::prepare_records(mode, &input),
        move |(result, snapshot)| {
            assert_eq!(result.len(), bounds.len());
            for (actual, expected) in result.iter().zip(bounds) {
                assert_eq!(*actual, expected);
            }
            assert_eq!(snapshot.population.count(), 0);
        },
    )
}

pub(super) fn diagnostics(kind: &str, size: usize, verify: bool) -> Prepared {
    let clean = frame("35=0|");
    let unknown = frame("35=0|9000=X|9001=Y|");
    let late = clean.replace("9=5", "9=1");
    let older = versioned("FIX.4.2", "35=0|");
    let newer = versioned("FIX.4.3", "35=0|");
    let mut lines = vec![clean.as_str(); size];
    let (mode, total) = match kind {
        "clean" => ("cold", 0),
        "dedup" => {
            lines[0] = "# fix: dictionary=FIX.4.4";
            for (i, line) in lines[1..].iter_mut().enumerate() {
                *line = if i % 2 == 0 { &older } else { &newer };
            }
            ("cold", 2)
        }
        "edited" => {
            for line in lines.iter_mut().step_by(100) {
                *line = &unknown;
            }
            ("edited", 2 * size.div_ceil(100))
        }
        "capped" | "render" => {
            lines.fill(&unknown);
            lines[size - 1] = &late;
            (if kind == "render" { "render" } else { "cold" }, 2 * size)
        }
        _ => panic!("unknown diagnostics case {kind}"),
    };
    let input = lines.join("\n");
    corpus_info(input.as_bytes());
    if verify {
        lsp::verify_diagnostics(mode, &input);
    }
    let kind = kind.to_owned();
    operation(
        instructions::prepare_diagnostics(mode, &input),
        move |findings| {
            assert_eq!(findings.total, total);
            let result: Vec<Value> = serde_json::from_slice(&findings.encoded()).unwrap();
            let cap = 10_000;
            assert_eq!(result.len(), total.min(cap) + usize::from(total > cap));
            for (i, diagnostic) in result.iter().enumerate() {
                let (line, code, severity) = match kind.as_str() {
                    "dedup" => (i + 1, "dictionaryVersion", 2),
                    "edited" => (i / 2 * 100, "unknownTag", 3),
                    _ if i == cap => {
                        assert_eq!(
                            diagnostic["message"],
                            format!("{} more problems not shown", total - cap)
                        );
                        (0, "truncated", 3)
                    }
                    _ if i == cap - 2 => (size - 1, "bodyLength", 1),
                    _ if i == cap - 1 => (size - 1, "checkSum", 1),
                    _ => (i / 2, "unknownTag", 3),
                };
                assert_eq!(diagnostic["code"], code);
                assert_eq!(diagnostic["severity"], severity);
                assert_eq!(diagnostic["range"]["start"]["line"], line);
            }
        },
    )
}

pub(super) fn fix_all(kind: &str, size: usize, verify: bool) -> Prepared {
    let body = concat!(
        "35=D|34=2|49=CLIENT1|56=BROKER1|52=20251026-09:00:02.000|",
        "11=ORDER123|21=1|55=BTCUSD|54=1|38=10|40=2|44=65000|59=0|",
        "60=20251026-09:00:02.000|"
    );
    let good = frame(body);
    let bad = format!("8=FIX.4.4|9=7|{body}10=999|").replace('|', "\x01");
    let data = frame("35=5|354=1|355=AA\nBB|");
    let corrected = frame("35=5|354=5|355=AA\nBB|");
    let ambiguous = frame("35=A|95=1|96=A|777777=FAKE|bad|");
    let mut lines = vec![good.as_str(); size];
    let mut expected = lines.clone();
    let route = match kind {
        "clean" => "eager",
        "dense" => {
            lines.fill(&bad);
            "eager"
        }
        "sparse" => {
            for line in lines.iter_mut().step_by(100) {
                *line = &bad;
            }
            "eager"
        }
        "resolve" => {
            lines[0] = &bad;
            lines[size - 1] = &bad;
            "resolve"
        }
        "discovery" | "command" => {
            lines[0] = &bad;
            lines[1] = &data;
            lines[size - 1] = &data;
            expected[1] = &corrected;
            expected[size - 1] = &corrected;
            lines[size / 2] = &ambiguous;
            expected[size / 2] = &ambiguous;
            if kind == "command" {
                "command"
            } else {
                "discovery"
            }
        }
        _ => panic!("unknown Fix All case {kind}"),
    };
    let input = lines.join("\n");
    let expected = expected.join("\n");
    corpus_info(input.as_bytes());
    if verify {
        let manual = matches!(kind, "discovery" | "command")
            .then(|| (size / 2 + 1, ambiguous.find("96=").unwrap()));
        lsp::verify_lsp(route, &input, &expected, manual);
    }
    operation(
        instructions::prepare_fix(route, &input),
        move |(bytes, snapshot)| {
            assert_eq!(snapshot.population.count(), 0);
            let result: Value = serde_json::from_slice(&bytes).unwrap();
            if route == "discovery" {
                assert_eq!(result[0]["command"]["command"], "fix.repairDataLength");
                assert!(result[0].get("edit").is_none());
            } else if input == expected {
                assert_eq!(result.as_array().unwrap().len(), 0);
            } else {
                let action = if route == "eager" {
                    &result[0]
                } else {
                    &result
                };
                lsp::check_edit(&action["edit"], &input, &expected, 1);
            }
        },
    )
}
