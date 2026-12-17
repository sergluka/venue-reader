//! BodyLength and CheckSum computed from the field spans.
//!
//! Two deliberate properties: the walk is over fields, so anything the
//! tokenizer left outside one (a skipped prefix, trailing junk) is ignored; and
//! every separator counts as exactly one byte whichever byte it is, because the
//! canonical wire form uses SOH. That is what makes a `|`-separated log and its
//! SOH twin produce the same numbers.
//!
//! The rule gates arithmetic separately from envelope presence checks.

use super::{Field, MessageAnalysis, MessageFieldIdx};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Integrity {
    /// Index into `MessageAnalysis.fields` of the first BeginString(8),
    /// BodyLength(9) and CheckSum(10).
    pub begin_string: Option<MessageFieldIdx>,
    pub body_length_field: Option<MessageFieldIdx>,
    pub check_sum_field: Option<MessageFieldIdx>,
    /// What BodyLength should be.
    pub body_length: u64,
    /// What CheckSum should be; render as `{:03}`.
    pub check_sum: u8,
}

const SEPARATOR_BYTES: u64 = 1;

fn wire_length(field: &Field) -> u64 {
    let span = field.span();
    u64::from(span.end - span.start) + SEPARATOR_BYTES
}

pub(crate) fn compute(bytes: &[u8], fields: &[Field]) -> Integrity {
    let at = |tag: u32| fields.iter().position(|field| field.tag == tag);
    let begin_string = at(8);
    let body_length_field = at(9);
    let check_sum_field = at(10);

    let body_first = body_length_field
        .or(begin_string)
        .map_or(0, |index| index + 1);
    let body_end = check_sum_field.unwrap_or(fields.len());

    let body_length: u64 = fields
        .iter()
        .take(body_end)
        .skip(body_first)
        .map(wire_length)
        .sum();

    let sum: u64 = fields
        .iter()
        .take(body_end)
        .map(|field| {
            let span = field.span();
            sum_bytes(&bytes[span.start.index()..span.end.index()]) + SEPARATOR_BYTES
        })
        .sum();

    Integrity {
        begin_string: begin_string.map(MessageFieldIdx::from_index),
        body_length_field: body_length_field.map(MessageFieldIdx::from_index),
        check_sum_field: check_sum_field.map(MessageFieldIdx::from_index),
        body_length,
        check_sum: (sum % 256) as u8,
    }
}

impl Integrity {
    pub(crate) fn check_sum_after_length_edit(
        &self,
        bytes: &[u8],
        message: &MessageAnalysis,
        new_length: &str,
    ) -> u8 {
        let added = sum_bytes(new_length.as_bytes()) as u8;
        match self.body_length_field {
            Some(at) if self.check_sum_field.is_some_and(|end| at >= end) => self.check_sum,
            Some(at) => {
                let removed = sum_bytes(message.field(at).value(bytes)) as u8;
                self.check_sum.wrapping_sub(removed).wrapping_add(added)
            }
            None => self
                .check_sum
                .wrapping_add((sum_bytes(b"9=") + SEPARATOR_BYTES) as u8)
                .wrapping_add(added),
        }
    }
}

fn sum_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().map(|&byte| u64::from(byte)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::decode;
    use crate::dictionary::{bundled, Dict, Version};
    use std::sync::Arc;

    fn integ(line: &str) -> Integrity {
        let dict = Dict::Static(bundled(Version::Fix44));
        let version: Arc<str> = Arc::from("FIX.4.4");
        match decode(line.as_bytes(), &dict, &version) {
            crate::codec::LineAnalysis::Message(message) => message.integrity(line.as_bytes()),
            other => panic!("expected a message, got {:?}", other.kind()),
        }
    }

    const VALID_HEARTBEAT: &str =
        "8=FIX.4.4|9=57|35=0|34=1|49=CLIENT1|56=BROKER1|52=20251026-09:02:00.000|10=171|";
    const VALID_LOGON: &str = "8=FIX.4.4|9=69|35=A|34=1|49=CLIENT1|56=BROKER1|\
52=20251026-09:00:00.000|98=0|108=30|10=214|";
    const BAD_BOTH: &str = "8=FIX.4.4|9=7|35=D|34=2|49=CLIENT1|56=BROKER1|\
52=20251026-09:00:02.000|11=ORDER123|21=1|55=BTCUSD|54=1|38=10|40=2|44=65000|59=0|\
60=20251026-09:00:02.000|10=001|";

    #[test]
    fn a_missing_final_separator_can_take_the_computed_length_past_u32() {
        use crate::codec::{byte, FieldSpan};
        let field = Field::new(&FieldSpan {
            tag: 1,
            tag_start: byte(0),
            tag_end: byte(1),
            value_start: byte(2),
            value_end: byte(u32::MAX),
        });
        assert_eq!(wire_length(&field), u64::from(u32::MAX) + 1);
    }

    #[test]
    fn a_valid_message_agrees_with_its_own_fields() {
        // validation/valid.fix line 0 has no diagnostics, so the computed
        // values must equal the ones written on the line.
        let facts = integ(VALID_HEARTBEAT);
        assert_eq!(facts.body_length, 57);
        assert_eq!(format!("{:03}", facts.check_sum), "171");
        assert_eq!(
            (
                facts.begin_string.map(MessageFieldIdx::index),
                facts.body_length_field.map(MessageFieldIdx::index),
                facts.check_sum_field.map(MessageFieldIdx::index)
            ),
            (Some(0), Some(1), Some(7))
        );
    }

    #[test]
    fn checksum_includes_the_written_body_length() {
        let facts = integ(BAD_BOTH);
        assert_eq!(facts.body_length, 139);
        assert_eq!(facts.check_sum, 111);
    }

    #[test]
    fn a_missing_body_length_contributes_no_bytes() {
        let facts =
            integ("8=FIX.4.4|35=0|34=1|49=CLIENT1|56=BROKER1|52=20251026-09:02:00.000|10=171|");
        assert!(facts.body_length_field.is_none());
        assert_eq!(facts.body_length, 57);
        assert_eq!(facts.check_sum, 200);
    }

    #[test]
    fn a_missing_checksum_is_computed_over_the_whole_line() {
        // validation/missing-checksum.fix — the repair appends "10=214|",
        // matching the CheckSum the valid Logon fixture carries.
        let facts = integ(
            "8=FIX.4.4|9=69|35=A|34=1|49=CLIENT1|56=BROKER1|52=20251026-09:00:00.000|98=0|108=30|",
        );
        assert!(facts.check_sum_field.is_none());
        assert_eq!(format!("{:03}", facts.check_sum), "214");
        assert_eq!(integ(VALID_LOGON).check_sum, facts.check_sum);
    }

    #[test]
    fn a_missing_trailing_separator_does_not_change_the_numbers() {
        // validation/missing-checksum-no-trailing.fix — same expected 214.
        let facts = integ(
            "8=FIX.4.4|9=69|35=A|34=1|49=CLIENT1|56=BROKER1|52=20251026-09:00:00.000|98=0|108=30",
        );
        assert_eq!(format!("{:03}", facts.check_sum), "214");
    }

    #[test]
    fn soh_and_pipe_give_the_same_numbers() {
        let soh = VALID_HEARTBEAT.replace('|', "\u{1}");
        assert_eq!(integ(&soh).body_length, integ(VALID_HEARTBEAT).body_length);
        assert_eq!(integ(&soh).check_sum, integ(VALID_HEARTBEAT).check_sum);
    }

    #[test]
    fn a_skipped_log_prefix_does_not_enter_the_arithmetic() {
        let prefixed = format!("2026-06-30 07:55:12 INFO {VALID_HEARTBEAT}");
        assert_eq!(integ(&prefixed).body_length, 57);
        assert_eq!(integ(&prefixed).check_sum, integ(VALID_HEARTBEAT).check_sum);
    }

    #[test]
    fn a_line_without_tag_8_still_gets_numbers() {
        let facts = integ("35=0|49=CLIENT1|56=BROKER1|52=20260101-00:00:00.000|10=001|");
        assert!(facts.begin_string.is_none());
        assert!(facts.body_length > 0);
    }
}
