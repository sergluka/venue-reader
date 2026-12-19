mod changes;
mod mixed;
mod rules;

use super::documents::frame;
use super::{common, corpus_info, corpus_lines, operation, Prepared};
use std::sync::Arc;
use venue_reader::ctx::analyze;
use venue_reader::document::Document;

pub(super) fn prepare(case: &str, size: usize) -> Prepared {
    if matches!(size, 10_000 | 100_000) {
        if matches!(case, "scan" | "analyze") {
            return mixed::prepare(case, size);
        }
        return changes::prepare(case, size);
    }
    assert_eq!(size, 200);
    if case.starts_with("rules-") || case == "analysis-limit" {
        return rules::prepare(case, size);
    }
    let (shape, application) = match case {
        "cache-hit" | "cache-cold" | "heartbeat" => ("|35=0|", None),
        "new-order-single" => ("|35=D|", None),
        "execution-report" => ("|35=8|", None),
        "market-data" => ("|35=W|", None),
        "fixt-50" => ("", Some((7, "FIX.5.0"))),
        "fixt-50sp1" => ("", Some((8, "FIX.5.0SP1"))),
        "fixt-50sp2" => ("", Some((9, "FIX.5.0SP2"))),
        _ => panic!("unknown codec case {case}"),
    };
    // Same first 200 matches as benches/analyze.rs, independent of the corpus length override.
    let sample = String::from_utf8(common::generate_lines(1024)).unwrap();
    let messages: Vec<_> = sample
        .lines()
        .filter(|line| {
            if application.is_some() {
                !line.contains("|35=0|")
            } else {
                line.contains(shape)
            }
        })
        .take(size)
        .map(|line| match application {
            Some((code, _)) => line.replacen("8=FIX.4.4|", &format!("8=FIXT.1.1|1128={code}|"), 1),
            None => line.to_owned(),
        })
        .collect();
    assert_eq!(messages.len(), size);
    if case.starts_with("cache-") {
        return cache(messages.join("\n"), size, case == "cache-hit");
    }
    corpus_lines(&messages);
    let ctx = common::context();
    let version = application.map_or("FIX.4.4", |(_, version)| version);
    let expected_fields: usize = messages
        .iter()
        .map(|message| message.matches('|').count())
        .sum();
    let expected_groups = messages
        .iter()
        .filter(|message| message.contains("|35=W|"))
        .count()
        * 2;
    operation(
        move || {
            let mut fields = 0;
            let mut groups = 0;
            let mut resolved = 0;
            for line in &messages {
                if let Some(message) = analyze(line.as_bytes(), &ctx).message() {
                    fields += message.fields.len();
                    groups += message.groups.len();
                    resolved += usize::from(
                        message.resolution.issue.is_none() && message.version.as_ref() == version,
                    );
                }
            }
            (fields, groups, resolved, messages, ctx)
        },
        move |(fields, groups, resolved, _, _)| {
            assert_eq!(fields, expected_fields);
            assert_eq!(groups, expected_groups);
            assert_eq!(resolved, size);
        },
    )
}

fn cache(input: String, size: usize, warm: bool) -> Prepared {
    corpus_info(input.as_bytes());
    let document = Document::open(input.as_bytes(), 1, common::context());
    assert_eq!(document.lines.len(), size);
    if warm {
        for line in document.lines.iter() {
            line.cached_analysis(&document.ctx, &document.population);
        }
    }
    assert_eq!(document.population.count(), if warm { size } else { 0 });
    let before: Vec<_> = document
        .lines
        .iter()
        .map(|line| line.analysis_if_cached())
        .collect();
    let mut pointers = Vec::with_capacity(size);
    operation(
        move || {
            for line in document.lines.iter() {
                let analysis = line.cached_analysis(&document.ctx, &document.population);
                pointers.push(Arc::as_ptr(&analysis));
            }
            (document, pointers)
        },
        move |(document, pointers)| {
            assert_eq!(pointers.len(), size);
            assert_eq!(document.population.count(), size);
            for ((line, previous), result) in document.lines.iter().zip(before).zip(pointers) {
                let retained = line.analysis_if_cached().unwrap();
                assert_eq!(retained.message().unwrap().fields.len(), 8);
                assert_eq!(Arc::as_ptr(&retained), result);
                if warm {
                    assert!(Arc::ptr_eq(&retained, &previous.unwrap()));
                } else {
                    assert!(previous.is_none());
                }
            }
        },
    )
}
