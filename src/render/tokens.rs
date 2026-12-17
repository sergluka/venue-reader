//! What colour a byte range is, and the legend a client resolves it against.
//!
//! The legend's order is on the wire — a token names its type by index, not by
//! name — so each enum lists its variants once in `ALL` and spells them once in
//! `name`, and a `const` block builds the legend from the two while asserting
//! that the list is in discriminant order. Everything here is byte offsets; the
//! encoder converts.

use std::ops::Range;

use crate::codec::{ByteOffset, EntryOrdinal, Field, LineAnalysis, MessageAnalysis};
use crate::dictionary::Datatype;
use crate::tag;
use std::cmp::Ordering;

/// The names of an enum's `ALL`, and the proof that it is in discriminant order
/// — which is what a token's index on the wire means. A variant listed out of
/// place fails the build rather than a test. A `const fn` cannot take `name` as
/// an argument, hence a macro.
macro_rules! legend {
    ($of:ty) => {{
        let mut names = [""; <$of>::ALL.len()];
        let mut at = 0;
        while at < <$of>::ALL.len() {
            assert!(<$of>::ALL[at] as usize == at, "the legend is out of order");
            names[at] = <$of>::ALL[at].name();
            at += 1;
        }
        names
    }};
}

/// A token type, by its index in [`TYPES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Kind {
    Property,
    EnumMember,
    Number,
    /// Custom: a price per unit, worth telling apart from any other number.
    Price,
    /// Custom: a number of units.
    Quantity,
    /// Custom: an amount rather than a level.
    Money,
    String,
    Keyword,
    Namespace,
    Comment,
    /// Custom: no standard type describes a date or a time.
    Timestamp,
    /// Custom: the overlay covering a whole group entry.
    Group,
    Flag,
}

impl Kind {
    /// In discriminant order, which `TYPES` asserts.
    const ALL: [Kind; 13] = [
        Kind::Property,
        Kind::EnumMember,
        Kind::Number,
        Kind::Price,
        Kind::Quantity,
        Kind::Money,
        Kind::String,
        Kind::Keyword,
        Kind::Namespace,
        Kind::Comment,
        Kind::Timestamp,
        Kind::Group,
        Kind::Flag,
    ];

    /// The name a client maps to a colour. Exhaustive, so a new variant does
    /// not compile until it has one.
    pub const fn name(self) -> &'static str {
        match self {
            Kind::Property => "property",
            Kind::EnumMember => "enumMember",
            Kind::Number => "number",
            Kind::Price => "price",
            Kind::Quantity => "quantity",
            Kind::Money => "money",
            Kind::String => "string",
            Kind::Keyword => "keyword",
            Kind::Namespace => "namespace",
            Kind::Comment => "comment",
            Kind::Timestamp => "timestamp",
            Kind::Group => "group",
            Kind::Flag => "flag",
        }
    }

    /// The letter a summary part names its type by. Fixed like the legend:
    /// a client maps it without the legend, so a change recolours every client.
    pub const fn code(self) -> char {
        match self {
            Kind::Property => 'F',
            Kind::EnumMember => 'E',
            Kind::Number => 'N',
            Kind::Price => 'P',
            Kind::Quantity => 'Q',
            Kind::Money => 'M',
            Kind::String => 'S',
            Kind::Keyword => 'K',
            Kind::Namespace => 'U',
            Kind::Comment => 'C',
            Kind::Timestamp => 'T',
            Kind::Group => 'G',
            Kind::Flag => 'B',
        }
    }
}

/// The legend's `tokenTypes`, in wire order.
pub const TYPES: [&str; Kind::ALL.len()] = legend!(Kind);

/// A token modifier, by its bit position in a token's modifier set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Mod {
    Deprecated,
    Header,
    Trailer,
    Session,
    PossDup,
    /// The tag is not in this line's dictionary.
    Unknown,
    /// The field counts the entries of a repeating group.
    Count,
    /// Depth, then alternating by entry, so adjacent entries differ.
    Group1a,
    Group1b,
    Group2a,
    Group2b,
    Group3a,
    Group3b,
    Peer1,
    Peer2,
}

impl Mod {
    /// In discriminant order, which `MODIFIERS` asserts.
    const ALL: [Mod; 15] = [
        Mod::Deprecated,
        Mod::Header,
        Mod::Trailer,
        Mod::Session,
        Mod::PossDup,
        Mod::Unknown,
        Mod::Count,
        Mod::Group1a,
        Mod::Group1b,
        Mod::Group2a,
        Mod::Group2b,
        Mod::Group3a,
        Mod::Group3b,
        Mod::Peer1,
        Mod::Peer2,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Mod::Deprecated => "deprecated",
            Mod::Header => "header",
            Mod::Trailer => "trailer",
            Mod::Session => "session",
            Mod::PossDup => "possDup",
            Mod::Unknown => "unknown",
            Mod::Count => "count",
            Mod::Group1a => "group1a",
            Mod::Group1b => "group1b",
            Mod::Group2a => "group2a",
            Mod::Group2b => "group2b",
            Mod::Group3a => "group3a",
            Mod::Group3b => "group3b",
            Mod::Peer1 => "peer1",
            Mod::Peer2 => "peer2",
        }
    }

    pub fn bit(self) -> u32 {
        1 << self as u32
    }

    /// The pair for one entry: depth chooses it, the entry number alternates
    /// within it, so two adjacent entries of one group never look the same.
    fn of_entry(depth: u8, entry: EntryOrdinal) -> Mod {
        const BY_DEPTH: [[Mod; 2]; DEEPEST_MARKED as usize] = [
            [Mod::Group1a, Mod::Group1b],
            [Mod::Group2a, Mod::Group2b],
            [Mod::Group3a, Mod::Group3b],
        ];
        // `entry` is 1-based, so an odd one is the first of its pair.
        BY_DEPTH[usize::from(depth.clamp(1, DEEPEST_MARKED) - 1)]
            [usize::from(entry.get().is_multiple_of(2))]
    }
}

/// The legend's `tokenModifiers`, in bit order.
pub const MODIFIERS: [&str; Mod::ALL.len()] = legend!(Mod);

/// Groups deeper than this share the deepest pair of modifiers; a client has to
/// map every name it colours, and the nesting a FIX log shows in practice is two.
const DEEPEST_MARKED: u8 = 3;

/// One coloured range. Never spans a line: a FIX message is one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub range: Range<ByteOffset>,
    pub kind: Kind,
    /// Bit set of [`Mod`].
    pub mods: u32,
}

/// What a summary part shares with a source token: its type and modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub kind: Kind,
    /// Bit set of [`Mod`].
    pub mods: u32,
}

/// The facts about a whole line that every field's modifiers inherit, read
/// once rather than asked per field.
#[derive(Debug, Clone, Copy, Default)]
pub struct LineMods {
    shared: u32,
    /// The peer bit of SenderCompID(49), zero when the pair is incomplete.
    sender: u32,
    target: u32,
}

/// Tokens of one line, appended in wire order.
///
/// `overlays` adds one token per group entry covering the whole entry, which is
/// only useful to a client that declared it can render overlapping tokens.
pub fn classify(line: &[u8], analysis: &LineAnalysis, overlays: bool, out: &mut Vec<Token>) {
    classify_range(
        line,
        analysis,
        overlays,
        ByteOffset::new(0)..end_of(line),
        out,
    );
}

pub fn classify_range(
    line: &[u8],
    analysis: &LineAnalysis,
    overlays: bool,
    window: Range<ByteOffset>,
    out: &mut Vec<Token>,
) {
    if window.is_empty() {
        return;
    }
    match analysis {
        LineAnalysis::Message(message) => message_tokens(line, message, overlays, &window, out),
        LineAnalysis::Comment => {
            let range = ByteOffset::new(0)..end_of(line);
            if intersects(&range, &window) {
                out.push(Token {
                    range,
                    kind: Kind::Comment,
                    mods: 0,
                });
            }
        }
        LineAnalysis::Empty | LineAnalysis::Other | LineAnalysis::Skipped(_) => {}
    }
}

fn end_of(line: &[u8]) -> ByteOffset {
    ByteOffset::from_len(line.len()).unwrap_or(ByteOffset::new(u32::MAX))
}

fn intersects(range: &Range<ByteOffset>, window: &Range<ByteOffset>) -> bool {
    range.start < window.end && window.start < range.end
}

fn message_tokens(
    line: &[u8],
    message: &MessageAnalysis,
    overlays: bool,
    window: &Range<ByteOffset>,
    out: &mut Vec<Token>,
) {
    if window.start < message.prefix_len {
        out.push(Token {
            range: ByteOffset::new(0)..message.prefix_len,
            kind: Kind::Comment,
            mods: 0,
        });
    }
    let first = if window.start == ByteOffset::new(0) {
        0
    } else {
        message.fields.partition_point(|field| {
            #[cfg(test)]
            work::lookup();
            field.value_end() <= window.start
        })
    };
    let Some(first_field) = message.fields.get(first) else {
        return;
    };
    let line_mods = line_modifiers(line, message);

    // A viewport can start between two fields of the same entry.
    if overlays && first > 0 {
        for entry in message.ancestors(first_field) {
            #[cfg(test)]
            work::ANCESTORS.set(work::ANCESTORS.get() + 1);
            if entry.first_field.index() < first {
                let range = message.entry_span(entry);
                if intersects(&range, window) {
                    let field = message.field(entry.first_field);
                    out.push(Token {
                        range,
                        kind: Kind::Group,
                        mods: field_modifiers(message, field, &line_mods),
                    });
                }
            }
        }
    }

    for (at, field) in message.fields[first..].iter().enumerate() {
        #[cfg(test)]
        work::visit();
        if field.tag_start >= window.end {
            break;
        }
        let mods = field_modifiers(message, field, &line_mods);
        let range = field.tag_start..field.tag_end();
        if intersects(&range, window) {
            out.push(Token {
                range,
                kind: Kind::Property,
                mods,
            });
        }

        // At the same start column the field precedes its overlapping entry.
        if overlays {
            if let Some(entry) = field.group_idx().map(|index| message.group_instance(index)) {
                if entry.first_field.index() == first + at {
                    out.push(Token {
                        range: message.entry_span(entry),
                        kind: Kind::Group,
                        mods,
                    });
                }
            }
        }
        let range = field.value_start()..field.value_end();
        if !range.is_empty() && intersects(&range, window) {
            out.push(Token {
                range,
                kind: value_kind(line, message, field),
                mods,
            });
        }
    }
}

pub(super) fn line_modifiers(line: &[u8], message: &MessageAnalysis) -> LineMods {
    let mut shared = 0;
    if message
        .message_definition()
        .is_some_and(|message| message.is_session())
    {
        shared |= Mod::Session.bit();
    }
    let mut poss_dup = None;
    let mut sender = None;
    let mut target = None;
    for field in &message.fields {
        #[cfg(test)]
        work::visit();
        if !field.is_header() {
            break;
        }
        match field.tag {
            tag::POSS_DUP_FLAG if poss_dup.is_none() => {
                poss_dup = Some(field.value(line) == tag::YES.as_bytes());
            }
            tag::SENDER_COMP_ID if sender.is_none() => sender = Some(field.value(line)),
            tag::TARGET_COMP_ID if target.is_none() => target = Some(field.value(line)),
            _ => continue,
        }
        if poss_dup.is_some() && sender.is_some() && target.is_some() {
            break;
        }
    }
    if poss_dup == Some(true) {
        shared |= Mod::PossDup.bit();
    }
    let (sender, target) = match sender
        .zip(target)
        .filter(|(sender, target)| !sender.is_empty() && !target.is_empty())
        .map(|(sender, target)| sender.cmp(target))
    {
        Some(Ordering::Less) => (Mod::Peer1.bit(), Mod::Peer2.bit()),
        Some(Ordering::Greater) => (Mod::Peer2.bit(), Mod::Peer1.bit()),
        _ => (0, 0),
    };
    LineMods {
        shared,
        sender,
        target,
    }
}

#[inline]
pub(super) fn field_modifiers(message: &MessageAnalysis, field: &Field, line: &LineMods) -> u32 {
    let mut mods = line.shared;
    match message.field_definition(field) {
        Some(definition) => {
            if !definition.deprecated().is_empty() {
                mods |= Mod::Deprecated.bit();
            }
        }
        None if !field.unresolved() => mods |= Mod::Unknown.bit(),
        None => {}
    }
    if field.is_header() {
        mods |= Mod::Header.bit();
    } else if field.is_trailer() {
        mods |= Mod::Trailer.bit();
    }
    if field.is_counter() {
        mods |= Mod::Count.bit();
    }
    if let Some(entry) = field.group_idx().map(|index| message.group_instance(index)) {
        mods |= Mod::of_entry(entry.depth, entry.entry).bit();
    }
    match field.tag {
        tag::SENDER_COMP_ID => mods |= line.sender,
        tag::TARGET_COMP_ID => mods |= line.target,
        _ => {}
    }
    mods
}

/// A field's value as a summary part would style it.
pub(super) fn value_style(
    line: &[u8],
    message: &MessageAnalysis,
    field: &Field,
    mods: &LineMods,
) -> Style {
    Style {
        kind: value_kind(line, message, field),
        mods: field_modifiers(message, field, mods),
    }
}

/// The special tags come first on purpose: a QuickFIX dictionary synthesises an
/// enum for every message type, so resolving enums first would leave nothing
/// spelled as a keyword.
fn value_kind(line: &[u8], message: &MessageAnalysis, field: &Field) -> Kind {
    if field.tag == tag::POSS_DUP_FLAG && field.value(line) == tag::YES.as_bytes() {
        return Kind::Flag;
    }
    match field.tag {
        tag::MSG_TYPE => return Kind::Keyword,
        tag::BEGIN_STRING => return Kind::Namespace,
        _ => {}
    }
    if field.enum_value().is_some() {
        return Kind::EnumMember;
    }
    match message.field_definition(field) {
        Some(definition) => of_datatype(definition.datatype_class()),
        None => Kind::String,
    }
}

/// The second half of the mapping the dictionary starts: an XML datatype has a
/// class, and a class has a token type.
fn of_datatype(class: Datatype) -> Kind {
    match class {
        Datatype::Numeric | Datatype::NumInGroup => Kind::Number,
        Datatype::Price => Kind::Price,
        Datatype::Quantity => Kind::Quantity,
        Datatype::Money => Kind::Money,
        Datatype::Timestamp => Kind::Timestamp,
        Datatype::Boolean
        | Datatype::Character
        | Datatype::MultipleChar
        | Datatype::Text
        | Datatype::MultipleString
        | Datatype::Data
        | Datatype::Unknown => Kind::String,
    }
}

#[cfg(test)]
pub(crate) mod work {
    use std::cell::Cell;
    thread_local! {
        pub static ANCESTORS: Cell<usize> = const { Cell::new(0) };
        pub static LOOKUPS: Cell<usize> = const { Cell::new(0) };
        pub static VISITS: Cell<usize> = const { Cell::new(0) };
    }
    pub fn lookup() {
        LOOKUPS.set(LOOKUPS.get() + 1);
    }
    pub fn visit() {
        VISITS.set(VISITS.get() + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::{analyze, Ctx};

    #[test]
    fn peers_are_pair_relative_and_stable_when_sender_reverses() {
        for line in [
            "8=FIX.4.4|35=D|49=ALPHA|56=BETA|",
            "8=FIX.4.4|35=D|49=BETA|56=ALPHA|",
        ] {
            let (bytes, values) = tokens(line, false, &Ctx::for_test("FIX.4.4"));
            for token in values.iter().filter(|token| token.kind == Kind::String) {
                let text = &bytes[token.range.start.index()..token.range.end.index()];
                if text == b"ALPHA" {
                    assert_ne!(token.mods & Mod::Peer1.bit(), 0);
                }
                if text == b"BETA" {
                    assert_ne!(token.mods & Mod::Peer2.bit(), 0);
                }
            }
        }
        for line in [
            "8=FIX.4.4|35=D|49=ALPHA|",
            "8=FIX.4.4|35=D|49=ALPHA|56=ALPHA|",
            "8=FIX.4.4|35=D|49=|56=BETA|",
        ] {
            let (_, values) = tokens(line, false, &Ctx::for_test("FIX.4.4"));
            assert!(values
                .iter()
                .all(|token| token.mods & (Mod::Peer1.bit() | Mod::Peer2.bit()) == 0));
        }
    }

    #[test]
    fn line_modifiers_use_only_the_first_values_in_the_leading_header() {
        let ctx = Ctx::for_test("FIX.4.4");
        for (fields, duplicate, peers) in [
            ("43=Y|49=A|56=B|55=X", true, true),
            ("43=N|43=Y|49=|49=A|56=B|55=X", false, false),
            ("43=|43=Y|49=A|56=B|55=X", false, true),
            ("49=A|55=X|43=Y|56=B", false, false),
            ("55=X|43=Y|49=A|56=B", false, false),
        ] {
            let line = format!("8=FIX.4.4|35=D|{fields}");
            let (_, values) = tokens(&line, false, &ctx);
            assert!(!values.is_empty(), "{line}");
            for token in values {
                assert_eq!(token.mods & Mod::PossDup.bit() != 0, duplicate, "{line}");
                let text = &line[token.range.start.index()..token.range.end.index()];
                if text == "A" || text == "B" {
                    let expected = if text == "A" { Mod::Peer1 } else { Mod::Peer2 };
                    assert_eq!(token.mods & expected.bit() != 0, peers, "{line}");
                }
            }
        }
    }

    #[test]
    fn only_active_poss_dup_values_are_flags() {
        for (value, expected) in [("Y", Kind::Flag), ("N", Kind::EnumMember)] {
            let line = format!("8=FIX.4.4|35=D|43={value}|141=Y|");
            let (bytes, values) = tokens(&line, false, &Ctx::for_test("FIX.4.4"));
            let analysis = analyze(&bytes, &Ctx::for_test("FIX.4.4"));
            let message = analysis.message().unwrap();
            let field = message.first(43).unwrap();
            assert_eq!(
                values
                    .iter()
                    .find(|token| token.range.start == field.value_start())
                    .unwrap()
                    .kind,
                expected
            );
            assert_eq!(
                value_style(&bytes, message, field, &line_modifiers(&bytes, message))
                    .kind
                    .code(),
                if value == "Y" { 'B' } else { 'E' }
            );
            assert!(
                values
                    .iter()
                    .filter(|token| token.kind == Kind::Flag)
                    .count()
                    <= 1
            );
        }
    }

    /// The wire says "type 4", not "keyword", so a reordering here silently
    /// recolours every client. Written out rather than derived from the enums.
    #[test]
    fn the_legend_is_the_order_on_the_wire() {
        assert_eq!(
            TYPES,
            [
                "property",
                "enumMember",
                "number",
                "price",
                "quantity",
                "money",
                "string",
                "keyword",
                "namespace",
                "comment",
                "timestamp",
                "group",
                "flag",
            ]
        );
        assert_eq!(
            MODIFIERS,
            [
                "deprecated",
                "header",
                "trailer",
                "session",
                "possDup",
                "unknown",
                "count",
                "group1a",
                "group1b",
                "group2a",
                "group2b",
                "group3a",
                "group3b",
                "peer1",
                "peer2",
            ]
        );
        assert_eq!(
            Kind::ALL.iter().map(|kind| kind.code()).collect::<String>(),
            "FENPQMSKUCTGB"
        );
        assert_eq!(Kind::Property as u32, 0);
        assert_eq!(Kind::Flag as u32, TYPES.len() as u32 - 1);
        assert_eq!(TYPES[Kind::Price as usize], "price");
        assert_eq!(Mod::Deprecated.bit(), 1);
        assert_eq!(Mod::Peer2.bit(), 1 << (MODIFIERS.len() - 1));
    }

    fn tokens(line: &str, overlays: bool, ctx: &Ctx) -> (Vec<u8>, Vec<Token>) {
        let bytes = line.as_bytes().to_vec();
        let analysis = analyze(&bytes, ctx);
        let mut out = Vec::new();
        classify(&bytes, &analysis, overlays, &mut out);
        (bytes, out)
    }

    /// Every token as `text:type:modifiers`, which is what a reader of a failing
    /// assertion actually wants to see.
    fn spelled(line: &str, overlays: bool) -> Vec<String> {
        spelled_in(line, overlays, &Ctx::for_test("FIX.4.4"))
    }

    fn spelled_in(line: &str, overlays: bool, ctx: &Ctx) -> Vec<String> {
        let (bytes, out) = tokens(line, overlays, ctx);
        out.iter()
            .map(|token| {
                let text = String::from_utf8_lossy(
                    &bytes[token.range.start.index()..token.range.end.index()],
                );
                let mods: Vec<&str> = MODIFIERS
                    .iter()
                    .enumerate()
                    .filter(|(bit, _)| token.mods & (1 << bit) != 0)
                    .map(|(_, name)| *name)
                    .collect();
                format!("{text}:{}:{}", TYPES[token.kind as usize], mods.join("+"))
            })
            .collect()
    }

    #[test]
    fn a_tag_is_a_property_and_its_value_takes_the_datatype() {
        assert_eq!(
            spelled("8=FIX.4.4|44=1.5|60=20251026-09:02:00|55=AAPL", false),
            [
                "8:property:header",
                "FIX.4.4:namespace:header",
                "44:property:",
                "1.5:price:",
                "60:property:",
                "20251026-09:02:00:timestamp:",
                "55:property:",
                "AAPL:string:",
            ]
        );
    }

    /// A price, a quantity and a money amount are three quantities that share a
    /// numeric shape; a sequence number is the plain one they are told from.
    #[test]
    fn money_and_quantity_are_not_the_same_number_as_a_price() {
        assert_eq!(
            spelled("8=FIX.4.4|34=7|31=1.5|32=100|12=2.75|451=-1.25", false),
            [
                "8:property:header",
                "FIX.4.4:namespace:header",
                "34:property:header",
                "7:number:header",
                "31:property:",
                "1.5:price:",
                "32:property:",
                "100:quantity:",
                "12:property:",
                "2.75:money:",
                "451:property:",
                "-1.25:money:",
            ]
        );
    }

    /// A QuickFIX dictionary synthesises an enum for every message type, so
    /// enum-first would leave nothing spelled as a keyword.
    #[test]
    fn the_message_type_is_a_keyword_and_not_an_enum_member() {
        let out = spelled("8=FIX.4.4|35=D|54=1", false);
        assert!(out.contains(&"D:keyword:header".to_owned()), "{out:?}");
        assert!(out.contains(&"1:enumMember:".to_owned()), "{out:?}");
    }

    #[test]
    fn a_session_message_marks_every_token_and_a_poss_dup_too() {
        let out = spelled("8=FIX.4.4|35=0|43=Y", false);
        for token in &out {
            assert!(token.contains("session"), "{token}");
            assert!(token.contains("possDup"), "{token}");
        }
    }

    #[test]
    fn the_session_layer_marks_the_tag_it_belongs_to() {
        let out = spelled("8=FIX.4.4|34=1|55=AAPL|10=171", false);
        assert!(out.contains(&"34:property:header".to_owned()), "{out:?}");
        assert!(out.contains(&"55:property:".to_owned()), "{out:?}");
        assert!(out.contains(&"10:property:trailer".to_owned()), "{out:?}");
    }

    /// The counter is marked, and adjacent entries of one group alternate so a
    /// reader can see where one ends and the next begins.
    #[test]
    fn entries_of_one_group_alternate_and_the_counter_says_so() {
        let out = spelled("8=FIX.4.4|35=W|268=2|269=0|270=1.5|269=1|270=1.6", false);
        assert!(out.contains(&"268:property:count".to_owned()), "{out:?}");
        assert!(out.contains(&"269:property:group1a".to_owned()), "{out:?}");
        assert!(out.contains(&"270:property:group1a".to_owned()), "{out:?}");
        assert!(out.contains(&"269:property:group1b".to_owned()), "{out:?}");
        assert!(out.contains(&"270:property:group1b".to_owned()), "{out:?}");
    }

    /// A counter that opened no entries is still the field that counts them,
    /// and a count larger than the entries present is still a count.
    #[test]
    fn a_group_counter_is_marked_whatever_its_value_says() {
        let empty = spelled("8=FIX.4.4|35=W|268=0|55=X", false);
        assert!(
            empty.contains(&"268:property:count".to_owned()),
            "{empty:?}"
        );
        assert!(empty.contains(&"0:number:count".to_owned()), "{empty:?}");
        assert!(empty.contains(&"55:property:".to_owned()), "{empty:?}");

        let short = spelled("8=FIX.4.4|35=W|268=9|269=0|270=1.5", false);
        assert!(
            short.contains(&"268:property:count".to_owned()),
            "{short:?}"
        );
    }

    /// NoHops(627) is a header group: its counter counts, and its members sit
    /// in an entry and stay header tags.
    #[test]
    fn a_header_group_counter_is_marked() {
        let out = spelled("8=FIX.4.4|35=0|627=1|628=A", false);
        assert!(
            out.contains(&"627:property:header+session+count".to_owned()),
            "{out:?}"
        );
        assert!(
            out.contains(&"628:property:header+session+group1a".to_owned()),
            "{out:?}"
        );
    }

    /// A trailer group counts and its members stay trailer tags.
    #[test]
    fn a_trailer_group_counter_is_marked() {
        use crate::dictionary::parse::{fixtures::source, parse_quickfix_bytes};
        let xml = "<fix major='4' minor='4'>\
            <header><field name='BeginString' required='Y'/><field name='MsgType' required='Y'/></header>\
            <trailer><group name='NoHops' required='N'><field name='HopCompID' required='N'/></group>\
            <field name='CheckSum' required='Y'/></trailer>\
            <messages><message name='NewOrderSingle' msgtype='D' msgcat='app'/></messages>\
            <fields>\
            <field number='8' name='BeginString' type='STRING'/>\
            <field number='10' name='CheckSum' type='STRING'/>\
            <field number='35' name='MsgType' type='STRING'/>\
            <field number='627' name='NoHops' type='NUMINGROUP'/>\
            <field number='628' name='HopCompID' type='STRING'/>\
            </fields></fix>";
        let parsed = parse_quickfix_bytes(&source("custom.xml", xml.to_owned())).unwrap();
        let ctx = Ctx::for_test_with_dict("FIX.4.4", parsed);
        let out = spelled_in("8=FIX.4.4|35=D|627=1|628=H|10=000", false, &ctx);
        assert!(
            out.contains(&"627:property:trailer+count".to_owned()),
            "{out:?}"
        );
        assert!(
            out.contains(&"628:property:trailer+group1a".to_owned()),
            "{out:?}"
        );
    }

    /// An empty `<group/>` still declares its counter, so the counter counts
    /// though it can open no entry.
    #[test]
    fn an_empty_group_counter_in_a_custom_dictionary_is_marked() {
        use crate::dictionary::parse::{fixtures::source, parse_quickfix_bytes};
        let xml = "<fix major='4' minor='4'><header/><trailer/><messages>\
            <message name='NewOrderSingle' msgtype='D' msgcat='app'>\
            <field name='ClOrdID' required='Y'/><group name='NoAllocs' required='N'/>\
            </message></messages><fields>\
            <field number='11' name='ClOrdID' type='STRING'/>\
            <field number='35' name='MsgType' type='STRING'/>\
            <field number='78' name='NoAllocs' type='NUMINGROUP'/>\
            </fields></fix>";
        let parsed = parse_quickfix_bytes(&source("custom.xml", xml.to_owned())).unwrap();
        let ctx = Ctx::for_test_with_dict("FIX.4.4", parsed);
        let out = spelled_in("8=FIX.4.4|35=D|11=a|78=0", false, &ctx);
        assert!(out.contains(&"78:property:count".to_owned()), "{out:?}");
        assert!(out.contains(&"0:number:count".to_owned()), "{out:?}");
        assert!(out.contains(&"11:property:".to_owned()), "{out:?}");
    }

    /// The overlay follows the entry's first tag, so a client that declared
    /// overlap and does not render it drops the overlay, not the field.
    #[test]
    fn an_overlay_covers_a_whole_entry_and_never_precedes_it() {
        let line = "8=FIX.4.4|35=W|268=2|269=0|270=1.5|269=1|270=1.6";
        let plain = spelled(line, false);
        let with = spelled(line, true);
        assert_eq!(with.len(), plain.len() + 2, "one overlay per entry");
        let overlays: Vec<&String> = with.iter().filter(|t| t.contains(":group:")).collect();
        assert_eq!(
            overlays,
            [
                &"269=0|270=1.5:group:group1a".to_owned(),
                &"269=1|270=1.6:group:group1b".to_owned(),
            ]
        );
        let first = with
            .iter()
            .position(|t| t.contains(":group:"))
            .expect("an overlay");
        assert_eq!(with[first - 1], "269:property:group1a");
    }

    #[test]
    fn an_unknown_tag_is_marked_and_its_value_stays_text() {
        let out = spelled("8=FIX.4.4|9999=x", false);
        assert!(out.contains(&"9999:property:unknown".to_owned()), "{out:?}");
        assert!(out.contains(&"x:string:unknown".to_owned()), "{out:?}");
    }

    #[test]
    fn a_log_prefix_and_a_comment_line_are_both_comments() {
        let out = spelled("09:02:00.123 8=FIX.4.4|35=0", false);
        assert_eq!(out[0], "09:02:00.123 :comment:");
        assert_eq!(spelled("# a note", false), ["# a note:comment:"]);
        assert!(spelled("", false).is_empty());
    }

    #[test]
    fn an_empty_value_emits_no_token() {
        let out = spelled("8=FIX.4.4|55=|56=X", false);
        assert!(out.contains(&"55:property:".to_owned()), "{out:?}");
        assert!(!out.iter().any(|t| t.starts_with(":string")), "{out:?}");
    }

    #[test]
    fn depth_beyond_the_marked_pairs_reuses_the_deepest() {
        let first = EntryOrdinal::new(1).unwrap();
        let second = EntryOrdinal::new(2).unwrap();
        assert_eq!(Mod::of_entry(1, first), Mod::Group1a);
        assert_eq!(Mod::of_entry(1, second), Mod::Group1b);
        assert_eq!(Mod::of_entry(3, first), Mod::Group3a);
        assert_eq!(Mod::of_entry(9, second), Mod::Group3b);
    }
}
