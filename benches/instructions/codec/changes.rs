use super::{common, corpus_info, frame, operation, Prepared};
use lsp_types::{Position, Range};
use std::sync::Arc;
use venue_reader::ctx::analyze;
use venue_reader::document::{Change, Document, Edited, Line, PositionEncoding};

const VIEWPORT: usize = 200;

fn check_lines(lines: &[Arc<Line>], expected: &[u8]) {
    let mut rows = expected.split_inclusive(|byte| *byte == b'\n');
    for line in lines {
        let row = rows.next().unwrap();
        let content = row
            .strip_suffix(b"\r\n")
            .or_else(|| row.strip_suffix(b"\n"))
            .unwrap_or(row);
        assert_eq!(line.bytes.as_ref(), content);
        assert_eq!(line.ending(), &row[content.len()..]);
    }
    assert!(rows.next().is_none());
}

pub(super) fn prepare(case: &str, size: usize) -> Prepared {
    let order = frame("35=D|55=BTCUSD|54=1|58=💱ab|");
    let heartbeat = frame("35=0|").replace('\x01', "|");
    let pair = format!("{order}\r\n{heartbeat}\n");
    let mut input = pair.repeat(size / 2);
    input.pop();
    corpus_info(input.as_bytes());
    let ctx = common::context();
    if case == "open" {
        return operation(
            move || (Document::open(input.as_bytes(), 1, ctx), input),
            move |(document, input)| {
                assert_eq!(document.version, 1);
                assert_eq!(document.lines.len(), size);
                assert_eq!(document.population.count(), 0);
                check_lines(&document.lines, input.as_bytes());
            },
        );
    }

    let mut document = Document::open(input.as_bytes(), 1, ctx);
    assert_eq!(document.lines.len(), size);
    let middle = size / 2;
    let start = middle - VIEWPORT / 2;
    let viewport = start..start + VIEWPORT;
    if case.starts_with("cache-") {
        for line in &document.lines[viewport.clone()] {
            line.cached_analysis(&document.ctx, &document.population);
        }
        assert_eq!(document.population.count(), VIEWPORT);
    }
    if case == "cache-evict" {
        assert_eq!(document.evict_over(VIEWPORT / 2), 0);
        for line in &document.lines[start..middle] {
            line.cached_analysis(&document.ctx, &document.population);
        }
        return operation(
            move || (document.evict_over(VIEWPORT / 2), document),
            move |(evicted, document)| {
                assert_eq!(evicted, VIEWPORT / 2);
                assert_eq!(document.population.count(), VIEWPORT / 2);
                for (i, line) in document.lines.iter().enumerate() {
                    assert_eq!(
                        line.analysis_if_cached().is_some(),
                        (start..middle).contains(&i)
                    );
                }
            },
        );
    }
    if case == "cache-partial" {
        return operation(
            move || {
                let mut hits = 0;
                let mut fields = 0;
                for line in document.lines.iter() {
                    if let Some(analysis) = line.analysis_if_cached() {
                        hits += 1;
                        fields += analysis.message().map_or(0, |message| message.fields.len());
                    } else {
                        fields += analyze(&line.bytes, &document.ctx)
                            .message()
                            .map_or(0, |message| message.fields.len());
                    }
                }
                (hits, fields, document)
            },
            move |(hits, fields, document)| {
                assert_eq!(hits, VIEWPORT);
                assert_eq!(fields, (7 + 4) * size / 2);
                assert_eq!(document.population.count(), VIEWPORT);
                for (i, line) in document.lines.iter().enumerate() {
                    assert_eq!(line.analysis_if_cached().is_some(), viewport.contains(&i));
                }
            },
        );
    }

    let held = (case == "change-range-held").then(|| document.lines.clone());
    assert_eq!(
        Arc::strong_count(&document.lines),
        1 + usize::from(held.is_some())
    );
    let invalidate = case == "cache-invalidate";
    let before = invalidate.then(|| {
        document.lines[viewport.clone()]
            .iter()
            .map(|line| line.analysis_if_cached().unwrap())
            .collect::<Vec<_>>()
    });
    let mut expected = input.clone();
    let mut changes = Vec::new();
    let first = middle as u32;
    let mut last = first;
    let mut line_delta = 0;
    let offset = order.find("ab").unwrap();
    let column = order[..offset].encode_utf16().count() as u32;
    let replace = |row: u32| Change::Ranged {
        range: Range::new(Position::new(row, column), Position::new(row, column + 2)),
        text: b"ba".to_vec(),
    };
    let byte = |row: usize| row / 2 * pair.len() + offset;
    let expected_region = if case == "change-full" {
        expected = input.replace("ab", "ba");
        changes.push(Change::Full(expected.as_bytes().to_vec()));
        Edited::Everything
    } else {
        match case {
            "change-newline" => {
                let position = Position::new(first, column);
                changes.push(Change::Ranged {
                    range: Range::new(position, position),
                    text: b"\n".to_vec(),
                });
                expected.insert(byte(middle), '\n');
                last += 1;
                line_delta = 1;
            }
            "change-range" | "change-range-held" | "cache-invalidate" | "change-batch" => {
                changes.push(replace(first));
                expected.replace_range(byte(middle)..byte(middle) + 2, "ba");
                if case == "change-batch" {
                    last = size as u32 - 2;
                    changes.push(replace(last));
                    expected.replace_range(byte(size - 2)..byte(size - 2) + 2, "ba");
                }
            }
            _ => panic!("unknown change case {case}"),
        }
        Edited::Lines {
            first,
            last,
            line_delta,
        }
    };
    operation(
        move || {
            let result = document.apply_changes(&changes, 2, PositionEncoding::Utf16);
            (result, document, changes)
        },
        move |(result, document, _)| {
            assert_eq!(result, Ok(expected_region));
            assert_eq!(document.version, 2);
            assert_eq!(document.lines.len(), size + line_delta as usize);
            check_lines(&document.lines, expected.as_bytes());
            if let Some(previous) = held {
                check_lines(&previous, input.as_bytes());
            }
            if let Some(original) = before {
                for (i, old) in viewport.zip(original) {
                    let retained = document.lines[i].analysis_if_cached();
                    if i == middle {
                        assert!(retained.is_none());
                    } else {
                        assert!(Arc::ptr_eq(&retained.unwrap(), &old));
                    }
                }
            }
        },
    )
}
