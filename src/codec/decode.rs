//! Source-owned field lookup and tolerant repeating-group annotation.

use super::records::{self, DataField};
use super::tokenize::{check_line_bytes, LineKind, LineTokens};
use super::{
    EntryOrdinal, Field, GroupInstance, GroupInstanceIdx, LineAnalysis, MessageAnalysis,
    MessageFieldIdx, MessageRef, Resolution, ResolutionIssue, Selector, SkipReason, COUNTER,
    IN_HEADER, IN_TRAILER, SCOPE_MASK,
};
use crate::dictionary::{Dict, DictionarySources, FieldIdx, GroupIdx, MsgIdx, SourceRole};
use crate::tag;
use std::sync::Arc;

pub(crate) const MAX_GROUP_DEPTH: u8 = 32;
const MAX_GROUP_INSTANCES: usize = GroupInstanceIdx::CAPACITY;

pub fn decode(bytes: &[u8], dict: &Dict, version: &Arc<str>) -> LineAnalysis {
    let scanned = records::scan(bytes, u32::MAX, u32::MAX, |tag, _| {
        if tag != tag::BODY_LENGTH && dict.is_data(tag) {
            DataField::Data(dict.clone())
        } else {
            DataField::Scalar
        }
    });
    let sources = DictionarySources {
        transport: Some(dict.clone()),
        application: Some(dict.clone()),
    };
    match scanned {
        Ok(scanned) => scanned.decode(|tokens| {
            decode_message(
                bytes,
                tokens,
                sources.clone(),
                version.clone(),
                Resolution::default(),
            )
        }),
        Err(reason) => LineAnalysis::Skipped(reason),
    }
}

pub fn decode_non_message(tokenized: LineTokens) -> LineAnalysis {
    match tokenized.kind {
        LineKind::Empty => LineAnalysis::Empty,
        LineKind::Skipped(reason) => LineAnalysis::Skipped(reason),
        LineKind::Comment => LineAnalysis::Comment,
        LineKind::Other | LineKind::Message => LineAnalysis::Other,
    }
}

pub fn decode_tokenized(
    bytes: &[u8],
    tokenized: LineTokens,
    dict: &Dict,
    version: &Arc<str>,
) -> LineAnalysis {
    let sources = DictionarySources {
        transport: Some(dict.clone()),
        application: Some(dict.clone()),
    };
    decode_sources(
        bytes,
        tokenized,
        sources,
        version.clone(),
        Resolution::default(),
    )
}

/// The transport message of MsgType(35) `value` when that message is a session message.
pub fn session_message(transport: &Dict, value: &str) -> Option<MsgIdx> {
    transport
        .message_idx(value)
        .filter(|index| transport.message(*index).is_session())
}

/// The definition of MsgType(35) `value`: the transport one for a session
/// message, else the application one.
pub fn message_ref(sources: &DictionarySources, value: &str) -> Option<MessageRef> {
    if let Some(index) = sources
        .transport
        .as_ref()
        .and_then(|transport| session_message(transport, value))
    {
        return Some(MessageRef {
            owner: SourceRole::Transport,
            index,
        });
    }
    let index = sources.application.as_ref()?.message_idx(value)?;
    Some(MessageRef {
        owner: SourceRole::Application,
        index,
    })
}

pub fn decode_sources(
    bytes: &[u8],
    tokenized: LineTokens,
    sources: DictionarySources,
    version: Arc<str>,
    resolution: Resolution,
) -> LineAnalysis {
    if let Err(reason) = check_line_bytes(bytes.len(), u32::MAX) {
        return LineAnalysis::Skipped(reason);
    }
    if tokenized.kind != LineKind::Message {
        return decode_non_message(tokenized);
    }
    if let Err(reason) = check_field_count(tokenized.fields.len()) {
        return LineAnalysis::Skipped(reason);
    }
    decode_message(bytes, &tokenized, sources, version, resolution)
}

fn check_field_count(count: usize) -> Result<(), SkipReason> {
    u32::try_from(count)
        .map(|_| ())
        .map_err(|_| SkipReason::FieldsPerLine(u32::MAX))
}

fn decode_message(
    bytes: &[u8],
    tokenized: &LineTokens,
    sources: DictionarySources,
    version: Arc<str>,
    resolution: Resolution,
) -> LineAnalysis {
    let msg_type = tokenized
        .fields
        .iter()
        .find(|field| field.tag == tag::MSG_TYPE)
        .and_then(|field| {
            std::str::from_utf8(&bytes[field.value_start.index()..field.value_end.index()]).ok()
        })
        .and_then(|value| message_ref(&sources, value));
    decode_resolved(bytes, tokenized, sources, version, resolution, msg_type)
}

/// Decode a length-checked message after resolving MsgType(35).
pub(crate) fn decode_resolved(
    bytes: &[u8],
    tokenized: &LineTokens,
    sources: DictionarySources,
    version: Arc<str>,
    resolution: Resolution,
    msg_type: Option<MessageRef>,
) -> LineAnalysis {
    let mut fields: Vec<Field> = tokenized.fields.iter().map(Field::new).collect();
    let mut groups = Vec::new();
    let mut annotator = Annotator {
        bytes,
        sources: &sources,
        fields: &mut fields,
        groups: &mut groups,
        known_owner: None,
    };
    if let Some(message) = msg_type {
        annotator.run(message);
    } else {
        for at in 0..annotator.fields.len() {
            annotator.scalar(at);
        }
    }
    let mut analysis = MessageAnalysis {
        data_length_issues: Box::default(),
        prefix_len: tokenized.prefix_len,
        sources,
        version,
        resolution,
        fields,
        groups,
        msg_type,
    };
    if let Some((field, selector)) = analysis.fields.iter().find_map(|field| {
        let selector = Selector::of(field.tag)?;
        (field.group_idx().is_some() || field.unresolved() && analysis.resolution.issue.is_none())
            .then_some((field, selector))
    }) {
        let issue = if field.group_idx().is_some() {
            ResolutionIssue::SelectorInGroup(selector)
        } else {
            ResolutionIssue::AmbiguousSelector(selector)
        };
        analysis.resolution.issue = Some(issue);
        analysis.sources = DictionarySources {
            transport: None,
            application: None,
        };
        analysis.msg_type = None;
        analysis.groups.clear();
        for field in &mut analysis.fields {
            field.clear_resolution();
        }
    }
    LineAnalysis::Message(analysis)
}

fn resolve(bytes: &[u8], field: &mut Field, source: &Dict, owner: SourceRole, flags: u8) {
    let def = source.field_idx(field.tag);
    resolve_as(bytes, field, source, owner, flags, def);
}

/// [`resolve`] for a caller that already looked up the field.
fn resolve_as(
    bytes: &[u8],
    field: &mut Field,
    source: &Dict,
    owner: SourceRole,
    flags: u8,
    def: Option<FieldIdx>,
) {
    field.set_owner(owner, flags);
    if let Some(def) = def {
        field.set_def(def);
        if let Some(index) = field
            .text(bytes)
            .and_then(|value| source.enum_idx(def, value))
        {
            field.set_enum(index);
        }
    }
}

/// Source ownership for fields outside a declared scope.
fn undeclared_source(
    sources: &DictionarySources,
    known_owner: Option<SourceRole>,
    tag: u32,
) -> Option<(SourceRole, &Dict, Option<FieldIdx>)> {
    let resolved = match (sources.transport.as_ref(), sources.application.as_ref()) {
        (Some(transport), Some(application)) if transport.ptr_eq(application) => (
            SourceRole::Application,
            application,
            application.field_idx(tag),
        ),
        (Some(transport), Some(application)) => match application.field_idx(tag) {
            Some(def) => (SourceRole::Application, application, Some(def)),
            None => match transport.field_idx(tag) {
                Some(def) => (SourceRole::Transport, transport, Some(def)),
                None => (SourceRole::Application, application, None),
            },
        },
        (Some(transport), None) if known_owner == Some(SourceRole::Transport) => {
            (SourceRole::Transport, transport, transport.field_idx(tag))
        }
        _ => return None,
    };
    Some(resolved)
}

pub(super) fn name_source(message: &MessageAnalysis, tag: u32) -> Option<&Dict> {
    if let Some(transport) = message.sources.transport.as_ref() {
        let schema = transport.schema();
        if schema.header().find(tag).is_some() || schema.trailer().find(tag).is_some() {
            return Some(transport);
        }
    }
    if let Some(identity) = message.msg_type {
        let source = message.sources.source(identity.owner)?;
        if source
            .schema()
            .message(identity.index.0)
            .find(tag)
            .is_some()
        {
            return Some(source);
        }
    }
    undeclared_source(
        &message.sources,
        message.msg_type.map(|identity| identity.owner),
        tag,
    )
    .map(|(_, source, _)| source)
}

struct Annotator<'a> {
    bytes: &'a [u8],
    sources: &'a DictionarySources,
    fields: &'a mut [Field],
    groups: &'a mut Vec<GroupInstance>,
    known_owner: Option<SourceRole>,
}

impl Annotator<'_> {
    /// A field without a place in the message definition.
    fn scalar(&mut self, at: usize) {
        if !self.envelope(at) {
            self.undeclared(at);
        }
    }

    /// Header and trailer membership needs no message definition.
    fn envelope(&mut self, at: usize) -> bool {
        let Some(transport) = self.sources.transport.as_ref() else {
            return false;
        };
        let schema = transport.schema();
        let tag = self.fields[at].tag;
        let flags = if schema.header().find(tag).is_some() {
            IN_HEADER
        } else if schema.trailer().find(tag).is_some() {
            IN_TRAILER
        } else {
            return false;
        };
        resolve(
            self.bytes,
            &mut self.fields[at],
            transport,
            SourceRole::Transport,
            flags,
        );
        true
    }

    /// A field outside the header and the trailer that the message does not
    /// declare. The application owns it unless only the transport defines it.
    fn undeclared(&mut self, at: usize) {
        let tag = self.fields[at].tag;
        let Some((owner, source, def)) = undeclared_source(self.sources, self.known_owner, tag)
        else {
            return;
        };
        resolve_as(self.bytes, &mut self.fields[at], source, owner, 0, def);
    }

    fn run(&mut self, message: MessageRef) {
        self.known_owner = Some(message.owner);
        let source = self.sources.source(message.owner).expect("message source");
        let body = source.schema().message(message.index.0);
        let transport_schema = self.sources.transport.as_ref().map(Dict::schema);
        let header = transport_schema.map(|schema| schema.header());
        let trailer = transport_schema.map(|schema| schema.trailer());
        let shared_source = self
            .sources
            .transport
            .as_ref()
            .zip(self.sources.application.as_ref())
            .is_some_and(|(transport, application)| transport.ptr_eq(application));
        let mut at = 0;
        while at < self.fields.len() {
            let tag = self.fields[at].tag;
            let found = [
                body.find(tag)
                    .map(|member| (message.owner, member.group(), 0)),
                header
                    .as_ref()
                    .and_then(|header| header.find(tag))
                    .map(|member| (SourceRole::Transport, member.group(), IN_HEADER)),
                trailer
                    .as_ref()
                    .and_then(|trailer| trailer.find(tag))
                    .map(|member| (SourceRole::Transport, member.group(), IN_TRAILER)),
            ];
            let candidates = || found.iter().flatten();
            // Without a shared source, two owners mean two different dictionaries claim the tag.
            let conflict = !shared_source
                && candidates()
                    .next()
                    .is_some_and(|(first, _, _)| candidates().any(|(owner, _, _)| owner != first));
            if conflict {
                if candidates().any(|(_, group, _)| group.is_some()) {
                    break;
                }
                at += 1;
                continue;
            }
            let candidate = candidates()
                .find(|(_, group, _)| group.is_some())
                .or(candidates().next())
                .copied();
            if let Some((owner, group, flags)) = candidate {
                let flags = flags | if group.is_some() { COUNTER } else { 0 };
                resolve(
                    self.bytes,
                    &mut self.fields[at],
                    self.sources.source(owner).expect("source"),
                    owner,
                    flags,
                );
                at = match group {
                    Some(group) => {
                        self.group(owner, GroupIdx(group), at, None, 1, flags & SCOPE_MASK)
                    }
                    None => at + 1,
                };
            } else {
                // The loop above already searched the header and the trailer.
                self.undeclared(at);
                at += 1;
            }
        }
    }

    fn group(
        &mut self,
        owner: SourceRole,
        group: GroupIdx,
        count_at: usize,
        parent_idx: Option<GroupInstanceIdx>,
        depth: u8,
        flags: u8,
    ) -> usize {
        if depth > MAX_GROUP_DEPTH {
            return count_at + 1;
        }
        let count = self.fields[count_at]
            .text(self.bytes)
            .and_then(|text| text.parse::<u32>().ok())
            .unwrap_or(0);
        let mut at = count_at + 1;
        let count_field_idx = MessageFieldIdx::from_index(count_at);
        for entry in 1..=count {
            if at >= self.fields.len() || self.groups.len() >= MAX_GROUP_INSTANCES {
                break;
            }
            let instance = GroupInstanceIdx::new(self.groups.len()).expect("group limit checked");
            let first_field = MessageFieldIdx::from_index(at);
            self.groups.push(GroupInstance {
                group,
                owner,
                entry: EntryOrdinal::new(entry).expect("entries start at one"),
                count_field_idx,
                first_field,
                last_field: first_field,
                parent_idx,
                depth,
            });
            let (next, consumed) = self.entry(owner, group, at, instance, depth, flags);
            if !consumed || next == at {
                self.groups.pop();
                break;
            }
            self.groups[instance.index()].last_field = MessageFieldIdx::from_index(next - 1);
            at = next;
        }
        at
    }

    fn entry(
        &mut self,
        owner: SourceRole,
        group: GroupIdx,
        start: usize,
        instance: GroupInstanceIdx,
        depth: u8,
        flags: u8,
    ) -> (usize, bool) {
        let source = self.sources.source(owner).expect("group source");
        let scope = source.schema().group(group.0);
        let delimiter = source.group(group).delimiter_tag();
        let mut at = start;
        let mut consumed = false;
        while at < self.fields.len() {
            let tag = self.fields[at].tag;
            if consumed && tag == delimiter {
                break;
            }
            let Some(member) = scope.find(tag) else {
                break;
            };
            resolve(
                self.bytes,
                &mut self.fields[at],
                source,
                owner,
                flags | if member.group().is_some() { COUNTER } else { 0 },
            );
            self.fields[at].set_group(instance);
            at = match member.group() {
                Some(nested) => self.group(
                    owner,
                    GroupIdx(nested),
                    at,
                    Some(instance),
                    depth + 1,
                    flags,
                ),
                None => at + 1,
            };
            consumed = true;
        }
        (at, consumed)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::byte;

    #[test]
    fn external_token_count_must_fit_the_field_domain() {
        assert_eq!(check_field_count(u32::MAX as usize), Ok(()));
        if let Some(over) = (u32::MAX as usize).checked_add(1) {
            assert_eq!(
                check_field_count(over),
                Err(SkipReason::FieldsPerLine(u32::MAX))
            );
        }
    }

    #[test]
    fn the_annotator_fills_the_group_index_space_exactly() {
        assert_eq!(MAX_GROUP_INSTANCES, 65_535);
        let highest = GroupInstanceIdx::new(65_534).unwrap();
        assert_eq!(highest.index(), 65_534);
        assert_eq!(GroupInstanceIdx::new(65_535), None);
        let line = format!("8=FIX.4.4|35=W|55=X|268=65536{}", "|269=0".repeat(65_536));
        let message = decode_as_44(&line);
        assert_eq!(message.groups.len(), MAX_GROUP_INSTANCES);
        let (tail, accepted) = message.fields.split_last().unwrap();
        let last = accepted.last().unwrap();
        assert_eq!(last.group_idx(), Some(highest));
        assert_eq!(message.group_instance(highest).entry.get(), 65_535);
        assert_eq!(tail.group_idx(), None);
        let spans = message.group_spans();
        assert_eq!(spans.instance(highest), Some(last.span()));
        let group = spans.group(MessageFieldIdx::from_index(3)).unwrap();
        assert_eq!(group.end, last.value_end());
    }

    use crate::dictionary::{bundled, parse_quickfix, Version};
    use proptest::prelude::*;
    use std::path::Path;

    const XML: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/xml");

    fn fix44() -> (Dict, Arc<str>) {
        (Dict::Static(bundled(Version::Fix44)), Arc::from("FIX.4.4"))
    }

    /// Decode against FIX.4.4 and unwrap the message; every test here works on
    /// one, and the classification cases use `decode` directly.
    fn decode_as_44(line: &str) -> MessageAnalysis {
        let (dict, version) = fix44();
        expect_message(decode(line.as_bytes(), &dict, &version))
    }

    fn expect_message(analysis: LineAnalysis) -> MessageAnalysis {
        match analysis {
            LineAnalysis::Message(message) => message,
            other => panic!("expected a message, got {:?}", other.kind()),
        }
    }

    fn paths(analysis: &MessageAnalysis, line: &str) -> Vec<Option<String>> {
        analysis
            .fields
            .iter()
            .map(|field| analysis.group_path(field, line.as_bytes()))
            .collect()
    }

    #[test]
    fn plain_fields_resolve_names_and_enum_labels() {
        let analysis = decode_as_44("8=FIX.4.4|35=W|54=1");
        assert_eq!(
            analysis.field_name(&analysis.fields[0]),
            Some("BeginString")
        );
        assert_eq!(analysis.enum_label(&analysis.fields[2]), Some("Buy"));
        assert_eq!(
            analysis.enum_label(&analysis.fields[0]),
            None,
            "BeginString has no enum"
        );
    }

    #[test]
    fn an_unknown_tag_has_no_field_index() {
        let analysis = decode_as_44("8=FIX.4.4|5000001=x");
        assert!(analysis.fields[1].def().is_none());
        assert!(analysis.fields[1].enum_value().is_none());
    }

    #[test]
    fn a_non_utf8_value_resolves_no_enum_but_keeps_its_span() {
        let (dict, version) = fix44();
        let analysis = expect_message(decode(b"8=FIX.4.4|54=\xff", &dict, &version));
        assert!(analysis.fields[1].def().is_some(), "the tag is still known");
        assert!(analysis.fields[1].enum_value().is_none());
        assert_eq!(analysis.fields[1].value_end(), byte(14));
    }

    #[test]
    fn repeating_group_entries_and_paths() {
        let line =
            "8=FIX.4.4|35=W|55=BTCUSD|268=2|269=0|270=100.25|271=500|269=1|270=100.30|271=300";
        let analysis = decode_as_44(line);
        assert_eq!(analysis.groups.len(), 2, "two entries of NoMDEntries");
        assert!(
            analysis.first(268).unwrap().group_idx().is_none(),
            "the count field is outside its own group"
        );
        let paths = paths(&analysis, line);
        assert_eq!(paths[4].as_deref(), Some("NoMDEntries/1/MDEntryType"));
        assert_eq!(paths[6].as_deref(), Some("NoMDEntries/1/MDEntrySize"));
        assert_eq!(paths[7].as_deref(), Some("NoMDEntries/2/MDEntryType"));
        assert_eq!(paths[2], None, "Symbol is outside the group");
    }

    #[test]
    fn nested_groups_nest() {
        // FIX.4.4 message AN: NoPartyIDs(453) → NoPartySubIDs(802). The
        // structure is pinned by tests/dictionary_parity.rs.
        let line = "8=FIX.4.4|35=AN|453=1|448=ME|447=D|452=1|802=2|523=s1|803=1|523=s2|803=2";
        let analysis = decode_as_44(line);
        let paths = paths(&analysis, line);
        assert_eq!(paths[3].as_deref(), Some("NoPartyIDs/1/PartyID"));
        assert_eq!(
            paths[6].as_deref(),
            Some("NoPartyIDs/1/NoPartySubIDs"),
            "the nested count tag sits in the outer entry"
        );
        assert_eq!(
            paths[7].as_deref(),
            Some("NoPartyIDs/1/NoPartySubIDs/1/PartySubID")
        );
        assert_eq!(
            paths[9].as_deref(),
            Some("NoPartyIDs/1/NoPartySubIDs/2/PartySubID")
        );
        let deepest = analysis.fields[9].group_idx().unwrap();
        assert_eq!(analysis.group_instance(deepest).depth, 2);
        assert_eq!(analysis.ancestors(&analysis.fields[9]).len(), 2);
    }

    #[test]
    fn a_non_member_tag_ends_the_group() {
        let line = "8=FIX.4.4|35=W|268=2|269=0|10=001|269=1";
        let analysis = decode_as_44(line);
        let paths = paths(&analysis, line);
        assert_eq!(paths[3].as_deref(), Some("NoMDEntries/1/MDEntryType"));
        assert_eq!(paths[4], None, "CheckSum is not a member");
        assert_eq!(paths[5], None, "and the group does not resume after it");
    }

    #[test]
    fn zero_and_unparsable_counts_consume_only_the_count_field() {
        for count in ["0", "abc", ""] {
            let analysis = decode_as_44(&format!("8=FIX.4.4|35=W|268={count}|269=0"));
            assert!(analysis.groups.is_empty(), "count {count:?}");
            assert!(
                analysis
                    .fields
                    .iter()
                    .all(|field| field.group_idx().is_none()),
                "count {count:?}"
            );
        }
    }

    #[test]
    fn a_count_larger_than_the_data_stops_at_the_end() {
        let analysis = decode_as_44("8=FIX.4.4|35=W|268=9|269=0|270=1");
        assert_eq!(analysis.groups.len(), 1);
    }

    #[test]
    fn groups_need_a_msgtype_but_decoding_does_not_need_tag_8() {
        // A bare NoMDEntries block, as `tests/fixtures/validation/fragment.fix`
        // opens with.
        let analysis = decode_as_44("268=2|269=0|270=100.25|271=500");
        assert!(analysis.groups.is_empty());
        assert!(analysis
            .fields
            .iter()
            .all(|field| field.group_idx().is_none()));
        assert!(analysis.fields[0].def().is_some(), "fields still decode");
        // malformed-missing-tag8: no BeginString(8), full decode.
        let analysis = decode_as_44("35=0|49=CLIENT1");
        assert!(analysis.msg_type.is_some());
        assert!(analysis.fields[1].def().is_some());
    }

    #[test]
    fn first_returns_the_first_occurrence_of_a_repeated_tag() {
        let analysis = decode_as_44("8=FIX.4.4|35=D|55=AAA|55=BBB");
        assert_eq!(analysis.first(55).unwrap().value_start(), byte(18));
    }

    #[test]
    fn field_at_addresses_the_occurrence_under_the_offset() {
        let analysis = decode_as_44("8=FIX.4.4|35=D");
        for at in 0..9 {
            assert_eq!(analysis.field_at(byte(at)).unwrap().tag, 8, "byte {at}");
        }
        assert!(
            analysis.field_at(byte(9)).is_none(),
            "the separator belongs to no field"
        );
        assert_eq!(
            analysis.field_at(byte(12)).unwrap().tag,
            35,
            "the `=` belongs to its field"
        );
        let duplicated = decode_as_44("8=FIX.4.4|35=D|55=AAA|55=BBB");
        assert_eq!(
            duplicated.field_at(byte(25)).unwrap().value_start(),
            byte(25),
            "the second 55, not the first"
        );
    }

    #[test]
    fn non_message_lines_carry_no_dictionary() {
        // The shape itself says it: there is no payload to hold fields, a
        // dictionary or integrity facts.
        for (line, expected) in [
            ("", LineKind::Empty),
            ("   ", LineKind::Empty),
            ("# fix: hover.enabled=false", LineKind::Comment),
            ("prose", LineKind::Other),
        ] {
            let analysis = decode_non_message(crate::codec::tokenize(line.as_bytes()));
            assert!(analysis.message().is_none(), "{line:?}");
            assert_eq!(analysis.kind(), expected, "{line:?}");
        }
    }

    fn synthetic() -> (Dict, Arc<str>) {
        let parsed = parse_quickfix(&Path::new(XML).join("custom/synthetic/oe-fix44.xml")).unwrap();
        (Dict::Owned(Arc::new(parsed)), Arc::from("FIX.4.4"))
    }

    #[test]
    fn an_owned_dictionary_decodes_names_and_enum_labels() {
        let (dict, version) = synthetic();
        let analysis = expect_message(decode(b"8=FIX.4.4|35=D", &dict, &version));
        assert_eq!(
            analysis.enum_label(&analysis.fields[1]),
            Some("NewOrderSingle")
        );
        assert!(analysis.msg_type.is_some());
    }

    #[test]
    fn an_owned_dictionary_nests_groups() {
        // oe-fix44.xml message D declares NoPartyIDs → NoPartySubIDs inline.
        let (dict, version) = synthetic();
        let line = b"8=FIX.4.4|35=D|11=c1|453=1|448=ME|452=1|802=1|523=s1";
        let analysis = expect_message(decode(line, &dict, &version));
        assert_eq!(
            analysis.group_path(&analysis.fields[4], line).as_deref(),
            Some("NoPartyIDs/1/PartyID")
        );
        assert_eq!(
            analysis.group_path(&analysis.fields[7], line).as_deref(),
            Some("NoPartyIDs/1/NoPartySubIDs/1/PartySubID")
        );
    }

    #[test]
    fn an_owned_dictionary_annotates_a_group_that_arrives_through_a_component() {
        // md-fix50.xml message `y` reaches NoRelatedSym(146) only via the
        // SecListGrp component, whose group splices Instrument inline.
        let parsed = parse_quickfix(&Path::new(XML).join("custom/synthetic/md-fix50.xml")).unwrap();
        let dict = Dict::Owned(Arc::new(parsed));
        let version: Arc<str> = Arc::from("FIX.5.0");
        let analysis = expect_message(decode(
            b"8=FIX.5.0|35=y|320=r1|322=s1|146=2|55=AAA|167=CS|562=1|55=BBB|167=CS|562=2",
            &dict,
            &version,
        ));
        let line = "8=FIX.5.0|35=y|320=r1|322=s1|146=2|55=AAA|167=CS|562=1|55=BBB|167=CS|562=2";
        assert_eq!(analysis.groups.len(), 2, "two NoRelatedSym entries");
        assert!(
            analysis.fields[4].group_idx().is_none(),
            "the count field is outside its own group"
        );
        let paths = paths(&analysis, line);
        assert_eq!(paths[5].as_deref(), Some("NoRelatedSym/1/Symbol"));
        assert_eq!(paths[7].as_deref(), Some("NoRelatedSym/1/MinTradeVol"));
        assert_eq!(paths[8].as_deref(), Some("NoRelatedSym/2/Symbol"));
    }

    fn custom(xml: &str) -> Dict {
        use crate::dictionary::parse::{fixtures::source, parse_quickfix_bytes};
        let parsed = parse_quickfix_bytes(&source("custom.xml", xml.to_owned())).unwrap();
        Dict::Owned(Arc::new(parsed))
    }

    fn decode_with(dict: &Dict, line: &str) -> MessageAnalysis {
        expect_message(decode(line.as_bytes(), dict, &Arc::from("FIX.4.4")))
    }

    /// NoHops(627) sits in FIX.4.4's header, so a Heartbeat enters it although
    /// its body declares no group.
    #[test]
    fn the_annotator_enters_header_groups() {
        let line = "8=FIX.4.4|35=0|627=2|628=A|630=1|628=B|630=2|112=T";
        let analysis = decode_as_44(line);
        assert_eq!(analysis.groups.len(), 2, "two NoHops entries");
        assert_eq!(
            paths(&analysis, line),
            [
                None,
                None,
                None,
                Some("NoHops/1/HopCompID".to_owned()),
                Some("NoHops/1/HopRefID".to_owned()),
                Some("NoHops/2/HopCompID".to_owned()),
                Some("NoHops/2/HopRefID".to_owned()),
                None,
            ]
        );
    }

    /// `8=FIXT.1.1` reads FIX.5.0SP2's tables, whose header comes from FIXT11.
    #[test]
    fn the_annotator_enters_header_groups_under_fixt() {
        let dict = Dict::Static(bundled(Version::Fixt11));
        let line = "8=FIXT.1.1|35=0|627=1|628=A|629=20260101-00:00:00|49=X";
        let analysis = expect_message(decode(line.as_bytes(), &dict, &Arc::from("FIXT.1.1")));
        assert_eq!(
            paths(&analysis, line),
            [
                None,
                None,
                None,
                Some("NoHops/1/HopCompID".to_owned()),
                Some("NoHops/1/HopSendingTime".to_owned()),
                None,
            ]
        );
    }

    const SESSION_GROUPS: &str = "<fix major='4' minor='4'>\
        <header><field name='BeginString' required='Y'/><field name='MsgType' required='Y'/>\
        <group name='NoPartyIDs' required='N'><field name='PartyID' required='N'/></group>\
        </header>\
        <trailer><group name='NoHops' required='N'><field name='HopCompID' required='N'/></group>\
        <field name='CheckSum' required='Y'/></trailer>\
        <messages>\
        <message name='Heartbeat' msgtype='0' msgcat='admin'/>\
        <message name='NewOrderSingle' msgtype='D' msgcat='app'>\
        <group name='NoPartyIDs' required='N'><field name='PartyID' required='N'/>\
        <field name='PartyRole' required='N'/></group>\
        <group name='NoAllocs' required='N'/>\
        </message>\
        </messages>\
        <fields>\
        <field number='8' name='BeginString' type='STRING'/>\
        <field number='10' name='CheckSum' type='STRING'/>\
        <field number='35' name='MsgType' type='STRING'/>\
        <field number='78' name='NoAllocs' type='NUMINGROUP'/>\
        <field number='448' name='PartyID' type='STRING'/>\
        <field number='452' name='PartyRole' type='INT'/>\
        <field number='453' name='NoPartyIDs' type='NUMINGROUP'/>\
        <field number='627' name='NoHops' type='NUMINGROUP'/>\
        <field number='628' name='HopCompID' type='STRING'/>\
        </fields></fix>";

    /// A custom header group and a trailer group are entered too.
    #[test]
    fn a_custom_header_and_trailer_group_are_entered() {
        let dict = custom(SESSION_GROUPS);
        let line = "8=FIX.4.4|35=0|453=1|448=A|452=1|627=1|628=H|10=000";
        let analysis = decode_with(&dict, line);
        assert_eq!(
            paths(&analysis, line),
            [
                None,
                None,
                None,
                Some("NoPartyIDs/1/PartyID".to_owned()),
                None,
                None,
                Some("NoHops/1/HopCompID".to_owned()),
                None,
            ],
            "PartyRole(452) is not in the header's NoPartyIDs(453)"
        );
    }

    /// The header and NewOrderSingle both declare NoPartyIDs(453); the
    /// message's own, which has PartyRole(452), wins.
    #[test]
    fn the_messages_own_group_wins_a_clash_with_the_header() {
        let dict = custom(SESSION_GROUPS);
        let line = "8=FIX.4.4|35=D|453=1|448=A|452=1";
        let analysis = decode_with(&dict, line);
        assert_eq!(
            paths(&analysis, line)[4].as_deref(),
            Some("NoPartyIDs/1/PartyRole")
        );
    }

    /// The message lists NoPartyIDs(453) as a plain field, which carries no
    /// shape, so the header's group is the one entered.
    #[test]
    fn a_plain_field_in_the_message_does_not_hide_the_headers_group() {
        let dict = custom(
            "<fix major='4' minor='4'>\
             <header><field name='BeginString' required='Y'/><field name='MsgType' required='Y'/>\
             <group name='NoPartyIDs' required='N'><field name='PartyID' required='N'/>\
             <field name='PartyRole' required='N'/></group></header>\
             <trailer><field name='CheckSum' required='Y'/></trailer>\
             <messages><message name='NewOrderSingle' msgtype='D' msgcat='app'>\
             <field name='NoPartyIDs' required='N'/></message></messages>\
             <fields>\
             <field number='8' name='BeginString' type='STRING'/>\
             <field number='10' name='CheckSum' type='STRING'/>\
             <field number='35' name='MsgType' type='STRING'/>\
             <field number='448' name='PartyID' type='STRING'/>\
             <field number='452' name='PartyRole' type='INT'/>\
             <field number='453' name='NoPartyIDs' type='NUMINGROUP'/>\
             </fields></fix>",
        );
        let line = "8=FIX.4.4|35=D|453=1|448=A|452=1";
        let analysis = decode_with(&dict, line);
        assert_eq!(
            paths(&analysis, line),
            [
                None,
                None,
                None,
                Some("NoPartyIDs/1/PartyID".to_owned()),
                Some("NoPartyIDs/1/PartyRole".to_owned()),
            ]
        );
    }

    /// An empty group's counter opens no entry, and a line whose MsgType(35)
    /// is unknown or missing enters no group at all, header groups included.
    #[test]
    fn an_empty_group_and_an_unknown_message_give_no_annotation() {
        let dict = custom(SESSION_GROUPS);
        let line = "8=FIX.4.4|35=D|78=2|448=A";
        let analysis = decode_with(&dict, line);
        assert!(analysis.groups.is_empty());
        assert_eq!(paths(&analysis, line), [None, None, None, None]);

        for line in ["8=FIX.4.4|35=ZZ|627=1|628=A", "8=FIX.4.4|627=1|628=A"] {
            let analysis = decode_as_44(line);
            assert!(analysis.groups.is_empty(), "{line}");
            assert!(
                analysis
                    .fields
                    .iter()
                    .all(|field| field.group_idx().is_none()),
                "{line}"
            );
        }
    }

    /// An empty group's counter stays a member of the entry around it, so the
    /// entry goes on past it.
    #[test]
    fn an_empty_nested_group_does_not_end_its_parents_entry() {
        let dict = custom(
            "<fix major='4' minor='4'><header/><trailer/><messages>\
             <message name='NewOrderSingle' msgtype='D' msgcat='app'>\
             <group name='NoPartyIDs' required='N'><field name='PartyID' required='N'/>\
             <group name='NoPartySubIDs' required='N'/>\
             <field name='PartyRole' required='N'/></group>\
             </message></messages><fields>\
             <field number='35' name='MsgType' type='STRING'/>\
             <field number='448' name='PartyID' type='STRING'/>\
             <field number='452' name='PartyRole' type='INT'/>\
             <field number='453' name='NoPartyIDs' type='NUMINGROUP'/>\
             <field number='802' name='NoPartySubIDs' type='NUMINGROUP'/>\
             </fields></fix>",
        );
        let line = "35=D|453=1|448=A|802=1|452=3";
        let analysis = decode_with(&dict, line);
        assert_eq!(analysis.groups.len(), 1, "the empty group opens no entry");
        assert_eq!(
            paths(&analysis, line),
            [
                None,
                None,
                Some("NoPartyIDs/1/PartyID".to_owned()),
                Some("NoPartyIDs/1/NoPartySubIDs".to_owned()),
                Some("NoPartyIDs/1/PartyRole".to_owned()),
            ]
        );
    }

    proptest! {
        #[test]
        fn decode_terminates_with_in_range_indices(
            bytes in prop::collection::vec(any::<u8>(), 0..300)
        ) {
            let (dict, version) = fix44();
            let decoded = decode(&bytes, &dict, &version);
            let Some(analysis) = decoded.message() else {
                return Ok(());
            };
            for field in &analysis.fields {
                if let Some(group) = field.group_idx() {
                    prop_assert!(group.index() < analysis.groups.len());
                }
            }
            for instance in &analysis.groups {
                prop_assert!(instance.count_field_idx.index() < analysis.fields.len());
                if let Some(parent) = instance.parent_idx() {
                    prop_assert!(parent.index() < analysis.groups.len());
                    prop_assert!(analysis.group_instance(parent).depth < instance.depth);
                }
                prop_assert!(instance.depth <= MAX_GROUP_DEPTH);
            }
        }
    }

    /// The spans are derived from what the annotator marked, so the cases
    /// that matter are the ones where marking and nesting disagree.
    ///
    /// `MAX_GROUP_DEPTH` has no case here, and that is not an omission: depth
    /// grows only through a group scope's own group members, which are the
    /// *dictionary's* structure, so no input line can reach a depth its
    /// dictionary does not define. The guard protects against a pathological
    /// dictionary, and a test would have to build one rather than a line.
    /// `MAX_GROUP_INSTANCES` is the opposite —
    /// a line reaches it, and `the_annotator_fills_the_group_index_space_exactly`
    /// asserts the span there.
    mod spans {
        use super::*;
        use crate::codec::{ByteOffset, GroupInstance};
        use std::ops::Range;

        fn instance(line: &str, at: usize) -> Range<ByteOffset> {
            decode_as_44(line)
                .group_spans()
                .instance(GroupInstanceIdx::new(at).unwrap())
                .expect("a span")
        }

        /// Sibling entries do not bleed into one another: an entry's fields are
        /// contiguous, so its span stops where the next one starts.
        #[test]
        fn a_sibling_stops_where_the_next_entry_begins() {
            let line = "8=FIX.4.4|35=D|453=2|448=A|447=D|452=1|448=B|447=D|452=2|54=1";
            assert_eq!(instance(line, 0), byte(21)..byte(38));
            assert_eq!(instance(line, 1), byte(39)..byte(56));
        }

        /// The reverse pass earns its place here: the parent's own last direct
        /// field is 802, which ends well before its child's fields do.
        #[test]
        fn a_parent_reaches_past_its_own_last_direct_field() {
            let line =
                "8=FIX.4.4|35=D|453=1|448=A|447=D|452=1|802=2|523=S1|803=1|523=S2|803=2|54=1";
            let analysis = decode_as_44(line);
            assert_eq!(
                analysis.fields[6].span(),
                byte(39)..byte(44),
                "802, the parent's last field of its own"
            );
            let spans = analysis.group_spans();
            assert_eq!(
                spans.instance(GroupInstanceIdx::new(0).unwrap()),
                Some(byte(21)..byte(70))
            );
            assert_eq!(
                spans.instance(GroupInstanceIdx::new(2).unwrap()),
                Some(byte(58)..byte(70))
            );
        }

        /// A group's span starts at its count tag, which is deliberately not
        /// inside the group it opens — a cursor on `453=2` means the group.
        #[test]
        fn a_group_span_reaches_back_over_its_count_field() {
            let line = "8=FIX.4.4|35=D|453=2|448=A|447=D|452=1|448=B|447=D|452=2|54=1";
            let analysis = decode_as_44(line);
            assert_eq!(analysis.fields[2].span(), byte(15)..byte(20), "453");
            assert_eq!(
                analysis.group_spans().group(MessageFieldIdx::from_index(2)),
                Some(byte(15)..byte(56))
            );
        }

        /// Why a group is keyed by its count field and not by `GroupIdx`: one
        /// message uses `NoPartySubIDs` twice, once per party, and the two are
        /// unrelated ranges.
        #[test]
        fn one_definition_used_twice_is_two_spans() {
            let analysis = decode_as_44(
                "8=FIX.4.4|35=D|453=2|448=A|447=D|452=1|802=1|523=S1|803=1\
                 |448=B|447=D|452=2|802=1|523=S2|803=2|54=1",
            );
            let nested: Vec<&GroupInstance> = analysis
                .groups
                .iter()
                .filter(|instance| instance.depth == 2)
                .collect();
            assert_eq!(nested.len(), 2, "two entries of the same definition");
            assert_eq!(
                nested[0].group, nested[1].group,
                "and they are the same definition"
            );
            let spans = analysis.group_spans();
            let first = spans.group(nested[0].count_field_idx).expect("a span");
            let second = spans.group(nested[1].count_field_idx).expect("a span");
            assert_ne!(nested[0].count_field_idx, nested[1].count_field_idx);
            assert!(
                first.end <= second.start,
                "two ranges, not one merged: {first:?} then {second:?}"
            );
        }

        /// A count that opens nothing has no span at all — not an empty range
        /// at its own start, which a consumer would draw.
        #[test]
        fn a_count_that_opens_nothing_has_no_span() {
            for line in [
                "8=FIX.4.4|35=W|55=X|268=0|10=000",
                "8=FIX.4.4|35=W|55=X|268=x|10=000",
                "8=FIX.4.4|35=W|55=X|268=-1|10=000",
            ] {
                let analysis = decode_as_44(line);
                assert!(analysis.groups.is_empty(), "{line}");
                assert_eq!(
                    analysis.group_spans().group(MessageFieldIdx::from_index(3)),
                    None,
                    "{line}"
                );
            }
        }

        /// The span covers what was consumed, not what the count claimed.
        #[test]
        fn a_count_larger_than_the_fields_present_stops_at_the_end() {
            let line = "8=FIX.4.4|35=W|55=X|268=5|269=0|270=1.5|10=000";
            let analysis = decode_as_44(line);
            assert_eq!(analysis.groups.len(), 1, "one entry, not five");
            assert_eq!(
                analysis
                    .group_spans()
                    .instance(GroupInstanceIdx::new(0).unwrap()),
                Some(byte(26)..byte(39))
            );
        }

        /// A group does not resume after a non-member, and neither does its
        /// span: the trailing 269 is outside, and swallowing it would put a
        /// field in a group the decoder says it is not in.
        #[test]
        fn a_group_does_not_resume_after_a_non_member() {
            let line = "8=FIX.4.4|35=W|55=X|268=2|269=0|55=Y|269=1|10=000";
            let analysis = decode_as_44(line);
            let trailing = analysis.fields.iter().rfind(|f| f.tag == 269).expect("269");
            assert_eq!(trailing.group_idx(), None, "the second 269 is in no entry");
            let span = analysis
                .group_spans()
                .instance(GroupInstanceIdx::new(0).unwrap())
                .expect("a span");
            assert!(
                span.end <= trailing.tag_start,
                "the span stops before it: {span:?}"
            );
        }

        /// What the two passes rest on: a child is always pushed after its
        /// parent, so one reverse pass merges every child upward. Asserted on
        /// the decoder rather than assumed by the consumer.
        #[test]
        fn an_instance_always_follows_its_parent() {
            let analysis = decode_as_44(
                "8=FIX.4.4|35=D|453=2|448=A|447=D|452=1|802=2|523=S1|803=1|523=S2|803=2\
                 |448=B|447=D|452=2|802=1|523=S3|803=3|54=1",
            );
            assert!(analysis.groups.len() > 3, "a chain worth checking");
            for (at, instance) in analysis.groups.iter().enumerate() {
                if let Some(parent) = instance.parent_idx() {
                    assert!(
                        parent.index() < at,
                        "instance {at} has parent {parent:?}, which is not earlier"
                    );
                }
            }
        }
    }
}
