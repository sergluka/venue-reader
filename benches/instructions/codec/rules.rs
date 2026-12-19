use super::{corpus_lines, frame, operation, Prepared};
use std::sync::Arc;
use venue_reader::config::{Config, RuleSetting, Severity};
use venue_reader::ctx::{analyze, Ctx};
use venue_reader::dictionary;
use venue_reader::rules::{Checked, Registry, Scope};

pub(super) fn prepare(case: &str, size: usize) -> Prepared {
    use Severity::{Error, Info, Warning};
    let builtins = [
        "unknownVersion",
        "dictionaryVersion",
        "integrity",
        "dataLength",
        "unknownMsgType",
        "unknownTag",
    ];
    assert_eq!(Registry::known_ids(), builtins);
    let mut config = Config::default();
    let mut selected = None;
    let mut expected = Vec::new();
    let input = match case {
        "rules-clean" => frame("35=D|55=BTCUSD|54=1|"),
        "rules-unknown-version" => {
            expected.push(("unknownVersion", "unknownVersion", Warning, "8=FIX.9.9"));
            "8=FIX.9.9|9=5|35=D|10=193|".to_owned()
        }
        "rules-dictionary-version" => {
            selected = Some("FIX.4.2");
            expected.push((
                "dictionaryVersion",
                "dictionaryVersion",
                Warning,
                "8=FIX.4.4",
            ));
            frame("35=D|")
        }
        "rules-integrity" => {
            expected.push(("integrity", "checkSum", Error, "999"));
            wrong_checksum(frame("35=0|"))
        }
        "rules-data-length" => {
            expected.push(("dataLength", "dataLength", Error, "2"));
            frame("35=D|95=2|96=abc|")
        }
        "rules-unknown-msg-type" => {
            expected.push(("unknownMsgType", "unknownMsgType", Error, "ZZZ"));
            frame("35=ZZZ|")
        }
        "rules-unknown-tag" => {
            expected.push(("unknownTag", "unknownTag", Info, "9000"));
            frame("35=D|9000=x|")
        }
        "rules-mixed" | "rules-disabled" => {
            if case == "rules-disabled" {
                for id in builtins {
                    config
                        .diagnostics
                        .rules
                        .insert(id.into(), RuleSetting::Enabled(false));
                }
            } else {
                expected.extend([
                    ("integrity", "checkSum", Error, "999"),
                    ("unknownMsgType", "unknownMsgType", Error, "ZZZ"),
                    ("unknownTag", "unknownTag", Info, "9000"),
                ]);
            }
            wrong_checksum(frame("35=ZZZ|9000=x|"))
        }
        "analysis-limit" => {
            config.limits.fields_per_line = 4;
            expected.push(("analysisLimit", "analysisLimit", Warning, ""));
            frame("35=D|55=BTCUSD|")
        }
        _ => panic!("unknown rule case {case}"),
    };
    corpus_lines(std::iter::repeat_n(&input, size));
    // Keep dictionary setup from perturbing the measuring thread's allocator.
    let (registry, analyses) = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let ctx = Ctx::new(
                    &config,
                    Arc::new(dictionary::Registry::bundled_only()),
                    selected,
                );
                let registry =
                    Registry::with_selected_version(&config.diagnostics, ctx.selected_version());
                let analyses: Vec<_> = (0..size).map(|_| analyze(input.as_bytes(), &ctx)).collect();
                (registry, analyses)
            })
            .join()
            .unwrap()
    });
    operation(
        move || {
            let mut last = Checked::default();
            let mut total = 0;
            for analysis in &analyses {
                last = registry.check(input.as_bytes(), analysis, &Scope::default());
                total += last.diags.len() + last.counted;
            }
            (total, last, input, analyses, registry)
        },
        move |(total, last, input, _, _)| {
            assert_eq!(total, expected.len() * size, "{last:?}");
            assert_eq!(last.counted, 0);
            assert_eq!(last.diags.len(), expected.len());
            for (diagnostic, (rule, code, severity, span)) in last.diags.iter().zip(expected) {
                let start = input.find(span).unwrap();
                assert_eq!(diagnostic.rule, rule);
                assert_eq!(diagnostic.kind.code, code);
                assert_eq!(diagnostic.severity, severity);
                assert_eq!(diagnostic.start.index(), start);
                assert_eq!(diagnostic.end.index(), start + span.len());
            }
        },
    )
}

fn wrong_checksum(mut message: String) -> String {
    let end = message.len() - 1;
    message.replace_range(end - 3..end, "999");
    message
}
