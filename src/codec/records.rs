//! Bounds and evidence for dictionary-defined DATA values.
use super::tokenize::{check_line_bytes, scan_with, sniff_separator, ValueEnd, MAX_TAG_DIGITS};
use super::{
    decode_non_message, tokenize_bounded, ByteOffset, FieldSpan, LineAnalysis, LineKind,
    LineTokens, MessageFieldIdx, SkipReason,
};
use crate::dictionary::Dict;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataLengthCause {
    Mismatch { declared: usize, observed: usize },
    Overrun,
    InvalidLength,
    MissingLength,
    UnknownLengthTag,
    Boundary,
    Ownership,
}

impl DataLengthCause {
    pub(crate) fn is_measured(self) -> bool {
        match self {
            Self::Mismatch { .. } => true,
            Self::Overrun
            | Self::InvalidLength
            | Self::MissingLength
            | Self::UnknownLengthTag
            | Self::Boundary
            | Self::Ownership => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataLengthIssue {
    pub tag: u32,
    pub range: Range<ByteOffset>,
    pub cause: DataLengthCause,
}

/// The claimed CheckSum tag offset can lie beyond the first physical row.
pub fn declared_trailer(first_line: &[u8]) -> Option<(usize, u8)> {
    let (start, separator) = message_start(first_line)?;
    Some((
        start.checked_add(checksum_position(&first_line[start..], separator)?)?,
        separator,
    ))
}

pub(crate) fn message_start(bytes: &[u8]) -> Option<(usize, u8)> {
    if let Some((tag, value)) = tag_at(bytes, 0) {
        return (tag == 8 && bytes[value..].starts_with(b"FIX"))
            .then(|| first_separator(&bytes[value..]))
            .flatten()
            .map(|separator| (0, separator));
    }
    let line = bytes.split(|byte| matches!(byte, b'\r' | b'\n')).next()?;
    if line.trim_ascii_start().starts_with(b"#") {
        return None;
    }
    prefixed_begin(line)
}

pub(crate) fn verified_trailer(bytes: &[u8]) -> Option<usize> {
    let (offset, separator) = declared_trailer(bytes)?;
    (checksum_end(bytes, offset, separator)? == bytes.len()).then_some(offset)
}

pub(crate) fn data_end(
    bytes: &[u8],
    start: usize,
    separator: u8,
    trailer: Option<usize>,
    length: FieldSpan,
) -> Result<(usize, Option<DataLengthCause>), DataLengthCause> {
    use DataLengthCause::*;
    let declared = decimal(&bytes[length.value_start.index()..length.value_end.index()])
        .ok_or(InvalidLength)?;
    let boundary = start.checked_add(declared).ok_or(Overrun)?;
    if bytes.get(boundary) == Some(&separator) && trailer.is_none_or(|end| boundary < end) {
        if competing_record(bytes, start..boundary, separator) {
            return Err(Boundary);
        }
        return Ok((boundary, None));
    }
    let Some(end) = trailer else {
        return Err(Boundary);
    };
    // A length that includes the delimiter also fits a payload with its terminator missing.
    if boundary == end {
        return Err(Boundary);
    }
    let region = bytes.get(start..end).ok_or(Overrun)?;
    if let Some(data) = region.strip_suffix(&[separator]) {
        if !data.contains(&separator) {
            let observed = data.len();
            return Ok((start + observed, Some(Mismatch { declared, observed })));
        }
    }
    Err(if boundary > end { Overrun } else { Boundary })
}

fn checksum_position(bytes: &[u8], separator: u8) -> Option<usize> {
    let (8, first_value) = tag_at(bytes, 0)? else {
        return None;
    };
    let first_end = bytes[first_value..]
        .iter()
        .position(|&byte| byte == separator || byte == b'\n')?
        + first_value;
    if bytes[first_end] != separator {
        return None;
    }
    let (9, length_start) = tag_at(bytes, first_end + 1)? else {
        return None;
    };
    let length_end = length_start
        + bytes[length_start..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())?;
    if bytes.get(length_end) != Some(&separator) {
        return None;
    }
    (length_end + 1).checked_add(decimal(&bytes[length_start..length_end])?)
}

/// End of a delimited CheckSum(10) field at its declared byte position.
pub fn checksum_end(bytes: &[u8], checksum_start: usize, separator: u8) -> Option<usize> {
    if bytes.get(checksum_start.checked_sub(1)?) != Some(&separator) {
        return None;
    }
    let (10, checksum_value) = tag_at(bytes, checksum_start)? else {
        return None;
    };
    let checksum = bytes.get(checksum_value..)?.get(..3)?;
    if !checksum.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let after_digits = checksum_value + 3;
    Some(after_digits + usize::from(bytes.get(after_digits) == Some(&separator)))
}

// A second independently framed message straddling a claimed DATA boundary
// can also explain these bytes. Neither interpretation may silently win.
fn competing_record(bytes: &[u8], data: Range<usize>, separator: u8) -> bool {
    let payload = &bytes[data.clone()];
    let mut consumed = 0;
    for line in payload.split_inclusive(|byte| *byte == b'\n') {
        consumed += line.len();
        if line.ends_with(b"\n") {
            let start = data.start + consumed;
            let rest = &bytes[start..];
            let Some((8, value)) = tag_at(rest, 0) else {
                continue;
            };
            if !rest[value..].starts_with(b"FIX") {
                continue;
            }
            if ends_in_checksum(line.trim_ascii_end(), separator) {
                return true;
            }
            let candidate =
                declared_trailer(rest).and_then(|(offset, sep)| checksum_end(rest, offset, sep));
            if candidate.is_some_and(|end| {
                start + end >= data.end
                    && (rest.len() == end
                        || rest[end..].starts_with(b"\n")
                        || rest[end..].starts_with(b"\r\n"))
            }) {
                return true;
            }
        }
    }
    false
}

fn ends_in_checksum(line: &[u8], separator: u8) -> bool {
    let line = line.strip_suffix(&[separator]).unwrap_or(line);
    let Some(tag) = line.rsplit(|byte| *byte == separator).next() else {
        return false;
    };
    let Some((10, value)) = tag_at(tag, 0) else {
        return false;
    };
    tag[value..].len() == 3 && tag[value..].iter().all(u8::is_ascii_digit)
}

fn prefixed_begin(line: &[u8]) -> Option<(usize, u8)> {
    line.windows(5).enumerate().find_map(|(start, window)| {
        if window != b"8=FIX" || start == 0 || line[start - 1].is_ascii_alphanumeric() {
            return None;
        }
        let value = &line[start + 2..];
        let version = value
            .strip_prefix(b"FIXT.")
            .or_else(|| value.strip_prefix(b"FIX."))?;
        let digits = version
            .iter()
            .position(|byte| !byte.is_ascii_digit() && *byte != b'.')?;
        let end = value.len() - version.len() + digits;
        let delimiter = value[end];
        if !matches!(delimiter, 1 | b'|' | b'^') {
            return None;
        }
        tag_at(value, end + 1)?;
        Some((start, delimiter))
    })
}

fn first_separator(bytes: &[u8]) -> Option<u8> {
    bytes
        .iter()
        .copied()
        .find(|byte| matches!(byte, 1 | b'|' | b'^' | b'\n' | b'\r'))
        .filter(|byte| matches!(byte, 1 | b'|' | b'^'))
}

fn tag_at(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let tail = bytes.get(start..)?;
    let len = tail
        .iter()
        .take(MAX_TAG_DIGITS + 1)
        .position(|byte| !byte.is_ascii_digit())?;
    if len == 0 || tail[len] != b'=' {
        return None;
    }
    let tag = u32::try_from(decimal(&tail[..len])?).ok()?;
    Some((tag, start + len + 1))
}

fn decimal(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0usize, |number, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        number
            .checked_mul(10)?
            .checked_add(usize::from(byte - b'0'))
    })
}
/// The provisional interpretation of a tag that can carry DATA in a known dictionary.
struct Candidate {
    field_idx: MessageFieldIdx,
    source: Option<Dict>,
    scoped_scalar: bool,
    length_tag: Option<u32>,
    issue: Option<DataLengthIssue>,
}

pub(crate) struct Scan {
    pub(crate) tokens: LineTokens,
    candidates: Vec<Candidate>,
    incomplete: Option<FieldSpan>,
}

pub(crate) enum DataField {
    Scalar,
    CheckAfterDecode,
    ScopedScalar(Dict),
    Data(Dict),
}

pub(crate) fn scan(
    bytes: &[u8],
    byte_limit: u32,
    field_limit: u32,
    mut classify: impl FnMut(u32, &[FieldSpan]) -> DataField,
) -> Result<Scan, SkipReason> {
    check_line_bytes(bytes.len(), byte_limit)?;
    let scalar_separator = sniff_separator(bytes);
    let separator = message_start(bytes)
        .map(|(_, separator)| separator)
        .or(scalar_separator);
    let mut trailer = None;
    let mut candidates = Vec::new();
    let mut incomplete = None;
    let tokens = scan_with::<true>(
        bytes,
        field_limit,
        separator,
        |tag, start, value_start, prior| {
            let (source, scoped_scalar) = match classify(tag, prior) {
                DataField::Scalar => return ValueEnd::Scalar,
                DataField::CheckAfterDecode => (None, false),
                DataField::ScopedScalar(source) => (Some(source), true),
                DataField::Data(source) => (Some(source), false),
            };
            let length_tag = source.as_ref().and_then(|dict| dict.data_length_tag(tag));
            let mut candidate = Candidate {
                field_idx: MessageFieldIdx::from_index(prior.len()),
                source,
                scoped_scalar,
                length_tag,
                issue: None,
            };
            if candidate.source.is_none() || candidate.scoped_scalar {
                candidates.push(candidate);
                return ValueEnd::Scalar;
            }
            let data = FieldSpan {
                tag,
                tag_start: ByteOffset::new(start as u32),
                tag_end: ByteOffset::new(value_start as u32 - 1),
                value_start: ByteOffset::new(value_start as u32),
                value_end: ByteOffset::new(value_start as u32),
            };
            let length = prior
                .last()
                .copied()
                .filter(|field| Some(field.tag) == length_tag);
            let boundary = match (length, separator) {
                (Some(field), Some(separator)) => data_end(
                    bytes,
                    value_start,
                    separator,
                    *trailer.get_or_insert_with(|| verified_trailer(bytes)),
                    field,
                ),
                (None, _) if length_tag.is_none() => Err(DataLengthCause::UnknownLengthTag),
                (None, _) => Err(DataLengthCause::MissingLength),
                (_, None) => Err(DataLengthCause::Boundary),
            };
            let (end, issue) = match boundary {
                Ok((end, cause)) => (ValueEnd::Data(end), cause),
                Err(cause) => {
                    incomplete = Some(data);
                    (ValueEnd::Uncertain, Some(cause))
                }
            };
            candidate.issue = issue.map(|cause| DataLengthIssue {
                tag,
                range: length.map_or(data.tag_start..data.tag_end, |field| {
                    field.value_start..field.value_end
                }),
                cause,
            });
            candidates.push(candidate);
            end
        },
    );
    // A delimiter inside DATA can outrank the header delimiter in scalar log sniffing.
    if separator != scalar_separator
        && candidates
            .iter()
            .all(|candidate| candidate.source.is_none())
    {
        return Ok(Scan {
            tokens: tokenize_bounded(bytes, byte_limit, field_limit),
            candidates: Vec::new(),
            incomplete: None,
        });
    }
    let tokens = tokens?;
    let mut scan = Scan {
        tokens,
        candidates,
        incomplete,
    };
    if let Some(trailer) = trailer.flatten() {
        scan.check_trailer(trailer);
    }
    scan.check_multiline(bytes);
    Ok(scan)
}

impl Scan {
    fn check_trailer(&mut self, trailer: usize) {
        // Every field after the first unexplained, provisional split could be payload.
        let mut tentative = None;
        for (pos, candidate) in self.candidates.iter().enumerate() {
            if candidate
                .issue
                .as_ref()
                .is_some_and(|issue| issue.cause.is_measured())
            {
                tentative = None;
            } else if tentative.is_none()
                && candidate.source.is_some()
                && !candidate.scoped_scalar
                && candidate.issue.is_none()
            {
                // Integrity uses the first parsed CheckSum. A premature one can still be DATA.
                if let Some(checksum) = self.tokens.fields[candidate.field_idx.index() + 1..]
                    .iter()
                    .find(|field| field.tag == crate::tag::CHECK_SUM)
                {
                    if checksum.tag_start.index() != trailer {
                        self.uncertain_boundary(pos);
                    }
                    return;
                }
                tentative = Some(pos);
            }
        }
        if let Some(pos) = tentative {
            self.uncertain_boundary(pos);
        }
    }

    fn uncertain_boundary(&mut self, pos: usize) {
        let candidate = &mut self.candidates[pos];
        let mut field = self.tokens.fields[candidate.field_idx.index()];
        field.value_end = field.value_start;
        self.incomplete = Some(field);
        candidate.issue = Some(DataLengthIssue {
            tag: field.tag,
            range: field.tag_start..field.tag_end,
            cause: DataLengthCause::Boundary,
        });
        self.tokens.fields.truncate(candidate.field_idx.index());
        self.candidates.truncate(pos + 1);
    }

    // A provisional DATA terminator cannot make a newline part of a later scalar.
    fn check_multiline(&mut self, bytes: &[u8]) {
        if self.candidates.is_empty() || !bytes.contains(&b'\n') {
            return;
        }
        let mut next = self
            .incomplete
            .map_or(bytes.len(), |field| field.tag_start.index());
        for pos in (0..self.candidates.len()).rev() {
            let candidate = &self.candidates[pos];
            if candidate.source.is_none() || candidate.scoped_scalar {
                continue;
            }
            let Some(field) = self.tokens.fields.get(candidate.field_idx.index()).copied() else {
                continue;
            };
            if bytes[field.value_end.index()..next].contains(&b'\n') {
                self.uncertain_boundary(pos);
            }
            next = field.tag_start.index();
        }
    }

    pub(crate) fn decode(mut self, decode: impl Fn(&LineTokens) -> LineAnalysis) -> LineAnalysis {
        if self.tokens.kind != LineKind::Message {
            return decode_non_message(self.tokens);
        }
        // The decoder can determine group ownership from the DATA tag alone.
        if let Some(field) = self.incomplete {
            self.tokens.fields.push(field);
        }
        let LineAnalysis::Message(mut message) = decode(&self.tokens) else {
            unreachable!("only message tokens reach the decoder");
        };
        let mut issues = Vec::new();
        for candidate in self.candidates {
            let field = message.field(candidate.field_idx);
            let actual_source = message.field_dict(field).filter(|_| message.is_data(field));
            if candidate.scoped_scalar
                && actual_source.is_none()
                && candidate
                    .source
                    .as_ref()
                    .zip(message.field_dict(field))
                    .is_some_and(|(scanned, decoded)| scanned.ptr_eq(decoded))
            {
                continue;
            }
            let same_data_source = match (&candidate.source, actual_source) {
                (Some(scanned), Some(decoded)) => {
                    scanned.ptr_eq(decoded)
                        || (candidate.length_tag.is_some()
                            && decoded.data_length_tag(field.tag) == candidate.length_tag)
                }
                (None, None) => continue,
                _ => false,
            };
            let predecessor = candidate
                .field_idx
                .index()
                .checked_sub(1)
                .map(|index| message.field(MessageFieldIdx::from_index(index)));
            let has_length =
                predecessor.is_some_and(|length| Some(length.tag) == candidate.length_tag);
            let same_entry = predecessor.is_some_and(|length| {
                length.owner() == field.owner() && length.group_idx() == field.group_idx()
            });
            let ownership_failure = !same_data_source || (has_length && !same_entry);
            if ownership_failure
                || self
                    .incomplete
                    .is_some_and(|data| field.tag_start == data.tag_start)
            {
                issues.push(if ownership_failure {
                    DataLengthIssue {
                        tag: field.tag,
                        range: field.tag_start..field.value_start(),
                        cause: DataLengthCause::Ownership,
                    }
                } else {
                    candidate
                        .issue
                        .expect("an incomplete DATA field has a framing issue")
                });
                self.tokens.fields.truncate(candidate.field_idx.index());
                let LineAnalysis::Message(prefix) = decode(&self.tokens) else {
                    unreachable!()
                };
                message = prefix;
                break;
            }
            if let Some(issue) = candidate.issue {
                issues.push(issue);
            }
        }
        message.data_length_issues = issues.into_boxed_slice();
        LineAnalysis::Message(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode_tokenized, tokenize};
    use crate::dictionary::{bundled, Version};

    #[test]
    fn padded_checksum_tags_obey_the_digit_limit() {
        let header = "8=FIX.4.4|9=5|35=0|";
        for (width, expected) in [(255, Some(header.len())), (256, None)] {
            let trailer_tag = format!("{:0width$}", 10);
            for separator in ["", "|"] {
                let frame = format!("{header}{trailer_tag}=000{separator}");
                assert_eq!(verified_trailer(frame.as_bytes()), expected);
            }
        }
    }

    #[test]
    fn overflowing_tag_numbers_have_no_framing_identity() {
        assert_eq!(tag_at(b"4294967295=x", 0), Some((u32::MAX, 11)));
        assert_eq!(tag_at(b"4294967296=x", 0), None);
        assert_eq!(tag_at(b"123456789012345678901234567890=x", 0), None);
    }

    #[test]
    fn decoding_keeps_independent_prefix_evidence_when_a_later_extent_is_uncertain() {
        let bytes = b"8=FIX.4.4|35=A|95=1|96=ABC|95=9|96=X|49=GUESSED|";
        let dict = Dict::Static(bundled(Version::Fix44));
        let mut tokens = tokenize(bytes);
        let mut header = tokens.fields[5];
        header.value_end = header.value_start;
        tokens.fields.truncate(5);
        let first = DataLengthIssue {
            tag: 96,
            range: tokens.fields[2].value_start..tokens.fields[2].value_end,
            cause: DataLengthCause::Mismatch {
                declared: 1,
                observed: 3,
            },
        };
        let later = DataLengthIssue {
            tag: 96,
            range: tokens.fields[4].value_start..tokens.fields[4].value_end,
            cause: DataLengthCause::Boundary,
        };
        // At this boundary the scanner has already supplied the first extent.
        let scan = Scan {
            tokens,
            candidates: vec![
                Candidate {
                    field_idx: MessageFieldIdx::from_index(3),
                    source: Some(dict.clone()),
                    scoped_scalar: false,
                    length_tag: Some(95),
                    issue: Some(first.clone()),
                },
                Candidate {
                    field_idx: MessageFieldIdx::from_index(5),
                    source: Some(dict.clone()),
                    scoped_scalar: false,
                    length_tag: Some(95),
                    issue: Some(later.clone()),
                },
            ],
            incomplete: Some(header),
        };
        let decoded =
            scan.decode(|tokens| decode_tokenized(bytes, tokens.clone(), &dict, &"FIX.4.4".into()));
        let message = decoded.message().unwrap();
        assert_eq!(&*message.data_length_issues, [first, later]);
        assert!(message.has_uncertain_data());
        assert!(message.first(49).is_none());
    }
}
