//! Diagnostics for dictionary-defined DATA extents.

use super::repair::{Provider, RepairPolicy};
use super::{Diag, DiagnosticKind, Edit, Fixability, LineCtx, Precondition, Repair, Rule};
use crate::codec::{DataLengthCause, DataLengthIssue};
use crate::config::Severity;

pub const ID: &str = "dataLength";
pub struct DataLength;

impl Rule for DataLength {
    fn id(&self) -> &'static str {
        ID
    }

    fn precondition(&self) -> Precondition {
        Precondition::Fields
    }

    fn default_severity(&self) -> Severity {
        Severity::Error
    }

    fn repair_policy(&self) -> RepairPolicy {
        RepairPolicy::Safe(Provider {
            repair,
            eligible: |line| {
                !line.message.has_uncertain_data() && std::str::from_utf8(line.bytes).is_ok()
            },
            claims: |line, diag| line.repair_at.is_none_or(|at| at == diag.start),
            dependencies: &[],
            finalizer: false,
        })
    }

    fn check(&self, line: &LineCtx, severity: Severity) -> Vec<Diag> {
        line.message
            .data_length_issues
            .iter()
            .map(|issue| diagnostic(issue, severity))
            .collect()
    }

    fn count(&self, line: &LineCtx) -> Option<usize> {
        Some(line.message.data_length_issues.len())
    }
}

fn diagnostic(issue: &DataLengthIssue, severity: Severity) -> Diag {
    let reason = match issue.cause {
        DataLengthCause::Mismatch { declared, observed } if declared > observed => {
            format!("payload overrun: declared {declared} bytes, observed {observed} bytes")
        }
        DataLengthCause::Mismatch { declared, observed } => {
            format!("declared {declared} bytes, observed {observed} bytes")
        }
        DataLengthCause::Overrun => "declared payload exceeds the bounded record".into(),
        DataLengthCause::InvalidLength => "invalid or overflowing byte count".into(),
        DataLengthCause::MissingLength => "missing adjacent length field".into(),
        DataLengthCause::UnknownLengthTag => {
            "dictionary has no usable length field for this DATA tag".into()
        }
        DataLengthCause::Boundary => "payload terminator cannot be established".into(),
        DataLengthCause::Ownership => "length and DATA ownership cannot be established".into(),
    };
    let measured = issue.cause.is_measured();
    Diag {
        kind: DiagnosticKind {
            code: if measured { ID } else { "dataFraming" }.into(),
            fixability: if measured {
                Fixability::Automatic
            } else {
                Fixability::RequiresJudgment("Payload extent requires inspection".into())
            },
        },
        rule: ID,
        start: issue.range.start,
        end: issue.range.end,
        message: format!("DATA tag {}: {reason}", issue.tag),
        severity,
        document_key: None,
    }
}

fn repair(line: &LineCtx) -> Option<Repair> {
    let edits: Vec<_> = line
        .message
        .data_length_issues
        .iter()
        .filter_map(|issue| {
            let DataLengthCause::Mismatch { observed, .. } = issue.cause else {
                return None;
            };
            if line.repair_at.is_some_and(|at| at != issue.range.start) {
                return None;
            }
            Some(Edit {
                start: issue.range.start,
                end: issue.range.end,
                text: observed.to_string(),
            })
        })
        .collect();
    (!edits.is_empty()).then(|| Repair {
        title: "Fix DATA length".into(),
        edits,
    })
}
