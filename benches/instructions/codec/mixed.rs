use super::{corpus_lines, frame, operation, Prepared};
use std::sync::Arc;
use venue_reader::codec::{LineKind, LineTokens, ResolutionIssue, SkipReason};
use venue_reader::config::Config;
use venue_reader::ctx::{analyze, instructions::scan, Ctx};
use venue_reader::dictionary::Registry;

const RECORDS: usize = 16;
const BYTE_LIMIT: u32 = 512;
const FIELD_LIMIT: u32 = 32;
const FIELD_COUNTS: [usize; RECORDS] = [0, 0, 0, 6, 6, 4, 4, 5, 4, 5, 5, 0, 31, 32, 0, 12];

fn pattern() -> [String; RECORDS] {
    let long = |size| {
        let overhead = frame("35=D|58=|").len() + 2; // Three digits in BodyLength(9).
        let record = frame(&format!("35=D|58={}|", "x".repeat(size - overhead)));
        assert_eq!(record.len(), size);
        record
    };
    let dense = |fields: usize| frame(&format!("35=D|{}", "58=x|".repeat(fields - 4)));
    [
        "# session".into(),
        "unparsed".into(),
        " ".into(),
        frame("35=D|95=5|96=a|b\nc|"),
        frame("35=D|95=2|96=abc|"),
        frame("35=D|95=8|96=a|b|"),
        "8=FIX.9.9|9=5|35=D|10=193|".into(),
        "8=FIXT.1.1|9=12|35=D|1128=9|10=118|".into(),
        frame("35=0|").replace('\x01', "|"),
        long(511),
        long(512),
        long(513),
        dense(31),
        dense(32),
        dense(33),
        frame("35=D|453=1|448=A|447=D|452=1|802=1|523=S1|803=1|54=1|"),
    ]
}

fn kind(index: usize) -> LineKind {
    match index {
        0 => LineKind::Comment,
        1 => LineKind::Other,
        2 => LineKind::Empty,
        11 => LineKind::Skipped(SkipReason::LineBytes(BYTE_LIMIT)),
        14 => LineKind::Skipped(SkipReason::FieldsPerLine(FIELD_LIMIT)),
        _ => LineKind::Message,
    }
}

pub(super) fn prepare(case: &str, size: usize) -> Prepared {
    let mut config = Config::default();
    config.limits.line_bytes = BYTE_LIMIT;
    config.limits.fields_per_line = FIELD_LIMIT;
    let ctx = Ctx::new(&config, Arc::new(Registry::bundled_only()), None);
    let records: Vec<_> = pattern().into_iter().cycle().take(size).collect();
    corpus_lines(&records);
    let expected_fields = FIELD_COUNTS.iter().sum::<usize>() * (size / RECORDS);
    // Keep only the final cycle for exact checks, dropping intermediate results in the loop.
    if case == "scan" {
        let mut sample = Vec::with_capacity(RECORDS);
        operation(
            move || {
                let mut fields = 0;
                for (i, record) in records.iter().enumerate() {
                    let result = scan(record.as_bytes(), &ctx);
                    fields += result.as_ref().map_or(0, |tokens| tokens.fields.len());
                    if i >= size - RECORDS {
                        sample.push(result);
                    }
                }
                (fields, sample, records, ctx)
            },
            move |(fields, sample, records, _)| {
                assert_eq!(fields, expected_fields);
                assert_eq!(sample.len(), RECORDS);
                for (i, result) in sample.into_iter().enumerate() {
                    let record = &records[size - RECORDS + i];
                    check_scan(i, record, result);
                }
            },
        )
    } else {
        let mut sample = Vec::with_capacity(RECORDS);
        operation(
            move || {
                let mut fields = 0;
                let mut groups = 0;
                for (i, record) in records.iter().enumerate() {
                    let result = analyze(record.as_bytes(), &ctx);
                    if let Some(message) = result.message() {
                        fields += message.fields.len();
                        groups += message.groups.len();
                    }
                    if i >= size - RECORDS {
                        sample.push(result);
                    }
                }
                (fields, groups, sample, records, ctx)
            },
            move |(fields, groups, sample, _, _)| {
                assert_eq!(fields, expected_fields);
                assert_eq!(groups, 2 * size / RECORDS);
                assert_eq!(sample.len(), RECORDS);
                for (i, result) in sample.into_iter().enumerate() {
                    assert_eq!(result.kind(), kind(i));
                    if let Some(message) = result.message() {
                        assert_eq!(message.fields.len(), FIELD_COUNTS[i]);
                        let version = match i {
                            6 => "FIX.9.9",
                            7 => "FIX.5.0SP2",
                            _ => "FIX.4.4",
                        };
                        assert_eq!(message.version.as_ref(), version);
                        assert_eq!(
                            message.resolution.issue,
                            (i == 6).then_some(ResolutionIssue::UnsupportedBeginString)
                        );
                        assert_eq!(
                            message.data_length_issues.len(),
                            usize::from(matches!(i, 4 | 5))
                        );
                        if i == RECORDS - 1 {
                            assert_eq!(message.ancestors(message.first(523).unwrap()).len(), 2);
                            assert_eq!(message.enum_label(message.first(54).unwrap()), Some("Buy"));
                        }
                    }
                }
            },
        )
    }
}

fn check_scan(index: usize, record: &str, result: Result<LineTokens, SkipReason>) {
    let tokens = match result {
        Err(reason) => {
            assert_eq!(LineKind::Skipped(reason), kind(index));
            return;
        }
        Ok(tokens) => tokens,
    };
    assert_eq!(tokens.kind, kind(index));
    assert_eq!(tokens.fields.len(), FIELD_COUNTS[index]);
    if let Some(last) = tokens.fields.last() {
        let end = if index == 5 {
            record.find("96=").unwrap()
        } else {
            record.len()
        };
        assert_eq!(last.value_end.index() + 1, end);
    }
    if index == 3 {
        let data = &tokens.fields[4];
        assert_eq!(data.tag, 96);
        assert_eq!(
            &record[data.value_start.index()..data.value_end.index()],
            "a\x01b\nc"
        );
    }
}
