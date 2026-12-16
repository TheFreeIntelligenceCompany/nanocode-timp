#[cfg(feature = "unicode-regex")]
use std::sync::LazyLock;

#[cfg(feature = "unicode-regex")]
use super::properties::{
    CASE_FOLDS, PROPERTY_RANGES, TABLE_OFFSETS, binary_property, general_category, script,
};
use super::set::{CodePointSet, Interval};

#[cfg(feature = "unicode-regex")]
const WORD_BYTES: u32 = 4;
#[cfg(feature = "unicode-regex")]
const PAIR_BYTES: usize = 8;

pub(super) const WORD_CHARACTERS: [Interval; 4] = [
    Interval::new('0' as u32, '9' as u32),
    Interval::new('A' as u32, 'Z' as u32),
    Interval::new('_' as u32, '_' as u32),
    Interval::new('a' as u32, 'z' as u32),
];

pub(super) const DIGITS: [Interval; 1] = [Interval::new('0' as u32, '9' as u32)];

pub(super) const WHITE_SPACE: [Interval; 9] = [
    Interval::new(0x0009, 0x000C),
    Interval::new(0x0020, 0x0020),
    Interval::new(0x00A0, 0x00A0),
    Interval::new(0x1680, 0x1680),
    Interval::new(0x2000, 0x200A),
    Interval::new(0x202F, 0x202F),
    Interval::new(0x205F, 0x205F),
    Interval::new(0x3000, 0x3000),
    Interval::new(0xFEFF, 0xFEFF),
];

pub(super) const LINE_TERMINATORS: [Interval; 3] = [
    Interval::new(0x000A, 0x000A),
    Interval::new(0x000D, 0x000D),
    Interval::new(0x2028, 0x2029),
];

const LONG_S: u32 = 0x017F;
const KELVIN_SIGN: u32 = 0x212A;

#[derive(Clone, Copy, Debug)]
pub(super) enum PropertyName {
    GeneralCategory,
    Script,
    ScriptExtensions,
}

pub(super) fn property_name(name: &str) -> Option<PropertyName> {
    match name {
        "General_Category" | "gc" => Some(PropertyName::GeneralCategory),
        "Script" | "sc" => Some(PropertyName::Script),
        "Script_Extensions" | "scx" => Some(PropertyName::ScriptExtensions),
        _ => None,
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn property(value: &str, name: Option<PropertyName>) -> Option<CodePointSet> {
    let table = match name {
        Some(PropertyName::GeneralCategory) => general_category(value)?,
        Some(PropertyName::Script) => script(value)?.0,
        Some(PropertyName::ScriptExtensions) => script(value)?.1,
        None => binary_property(value).or_else(|| general_category(value))?,
    };
    Some(table_set(table))
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn property(_value: &str, _name: Option<PropertyName>) -> Option<CodePointSet> {
    None
}

#[cfg(feature = "unicode-regex")]
fn read_word(bytes: &[u8], index: usize) -> u32 {
    let start = index * WORD_BYTES as usize;
    let word: [u8; WORD_BYTES as usize] = bytes[start..start + WORD_BYTES as usize]
        .try_into()
        .expect("embedded Unicode tables hold whole words");
    u32::from_le_bytes(word)
}

#[cfg(feature = "unicode-regex")]
fn table_set(table: usize) -> CodePointSet {
    let first = TABLE_OFFSETS[table] as usize;
    let end = TABLE_OFFSETS[table + 1] as usize;
    let intervals: Vec<Interval> = (first..end)
        .map(|pair| {
            Interval::new(
                read_word(&PROPERTY_RANGES, pair * 2),
                read_word(&PROPERTY_RANGES, pair * 2 + 1),
            )
        })
        .collect();
    CodePointSet::from_sorted(intervals)
}

#[cfg(feature = "unicode-regex")]
pub(super) fn is_identifier_start(code_point: u32) -> bool {
    table_contains(identifier_table("ID_Start"), code_point)
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn is_identifier_start(code_point: u32) -> bool {
    matches!(code_point, 0x41..=0x5A | 0x61..=0x7A)
}

#[cfg(feature = "unicode-regex")]
pub(super) fn is_identifier_continue(code_point: u32) -> bool {
    table_contains(identifier_table("ID_Continue"), code_point)
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn is_identifier_continue(code_point: u32) -> bool {
    is_word_character(code_point)
}

#[cfg(feature = "unicode-regex")]
fn identifier_table(name: &str) -> usize {
    binary_property(name).expect("ID_Start and ID_Continue are binary properties")
}

#[cfg(feature = "unicode-regex")]
fn table_contains(table: usize, code_point: u32) -> bool {
    let mut low = TABLE_OFFSETS[table] as usize;
    let mut high = TABLE_OFFSETS[table + 1] as usize;
    while low < high {
        let middle = low + (high - low) / 2;
        if read_word(&PROPERTY_RANGES, middle * 2 + 1) < code_point {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low < TABLE_OFFSETS[table + 1] as usize && read_word(&PROPERTY_RANGES, low * 2) <= code_point
}

#[cfg(feature = "unicode-regex")]
fn decode_folds(source_first: bool) -> Box<[(u32, u32)]> {
    assert_eq!(CASE_FOLDS.len() % PAIR_BYTES, 0);
    let mut pairs: Vec<(u32, u32)> = (0..CASE_FOLDS.len() / PAIR_BYTES)
        .map(|index| {
            let source = read_word(CASE_FOLDS, index * 2);
            let target = read_word(CASE_FOLDS, index * 2 + 1);
            if source_first {
                (source, target)
            } else {
                (target, source)
            }
        })
        .collect();
    pairs.sort_unstable();
    pairs.into_boxed_slice()
}

#[cfg(feature = "unicode-regex")]
static FOLDS_BY_SOURCE: LazyLock<Box<[(u32, u32)]>> = LazyLock::new(|| decode_folds(true));
#[cfg(feature = "unicode-regex")]
static FOLDS_BY_TARGET: LazyLock<Box<[(u32, u32)]>> = LazyLock::new(|| decode_folds(false));

#[cfg(feature = "unicode-regex")]
fn keyed_between(pairs: &[(u32, u32)], first: u32, last: u32) -> &[(u32, u32)] {
    let start = pairs.partition_point(|&(key, _)| key < first);
    let end = pairs.partition_point(|&(key, _)| key <= last);
    &pairs[start..end]
}

#[cfg(feature = "unicode-regex")]
fn sources_folding_into(first: u32, last: u32) -> impl Iterator<Item = u32> {
    keyed_between(&FOLDS_BY_TARGET, first, last)
        .iter()
        .map(|&(_, source)| source)
}

#[cfg(feature = "unicode-regex")]
fn singletons(mut code_points: Vec<u32>) -> CodePointSet {
    code_points.sort_unstable();
    code_points.dedup();
    let intervals: Vec<Interval> = code_points
        .into_iter()
        .map(|code_point| Interval::new(code_point, code_point))
        .collect();
    CodePointSet::from_intervals(&intervals)
}

#[cfg(feature = "unicode-regex")]
pub(super) fn fold(code_point: u32) -> u32 {
    match keyed_between(&FOLDS_BY_SOURCE, code_point, code_point) {
        [] => code_point,
        [(_, target)] => *target,
        _ => unreachable!("a code point folds to one target"),
    }
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn fold(code_point: u32) -> u32 {
    if code_point >= 0x41 && code_point <= 0x5A {
        code_point + 32
    } else {
        code_point
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn unfold(code_point: u32) -> Vec<u32> {
    let folded = fold(code_point);
    let mut unfolded = vec![code_point, folded];
    unfolded.extend(sources_folding_into(folded, folded));
    unfolded.sort_unstable();
    unfolded.dedup();
    unfolded
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn unfold(code_point: u32) -> Vec<u32> {
    if (0x41..=0x5A).contains(&code_point) {
        vec![code_point, code_point + 32]
    } else if (0x61..=0x7A).contains(&code_point) {
        vec![code_point - 32, code_point]
    } else {
        vec![code_point]
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn add_case_variants(set: &CodePointSet) -> CodePointSet {
    let mut targets = Vec::new();
    for interval in set.intervals() {
        targets.extend(
            keyed_between(&FOLDS_BY_SOURCE, interval.first, interval.last)
                .iter()
                .map(|&(_, target)| target),
        );
    }
    let mut folded = set.clone();
    folded.add_set(&singletons(targets));
    let mut sources = Vec::new();
    for interval in folded.intervals() {
        sources.extend(sources_folding_into(interval.first, interval.last));
    }
    let mut result = folded;
    result.add_set(&singletons(sources));
    result
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn add_case_variants(set: &CodePointSet) -> CodePointSet {
    let mut extra = Vec::new();
    for interval in set.intervals() {
        let up_start = interval.first.max(0x41);
        let up_end = interval.last.min(0x5A);
        if up_start <= up_end {
            extra.push(Interval::new(up_start + 32, up_end + 32));
        }
        let lo_start = interval.first.max(0x61);
        let lo_end = interval.last.min(0x7A);
        if lo_start <= lo_end {
            extra.push(Interval::new(lo_start - 32, lo_end - 32));
        }
    }
    if extra.is_empty() {
        return set.clone();
    }
    let mut result = set.clone();
    result.add_set(&CodePointSet::from_intervals(&extra));
    result
}

pub(super) const fn is_word_character(code_point: u32) -> bool {
    matches!(code_point, 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A)
}

pub(super) const fn is_word_character_ignoring_case(code_point: u32) -> bool {
    is_word_character(code_point) || code_point == LONG_S || code_point == KELVIN_SIGN
}

pub(super) const fn is_line_terminator(code_point: u32) -> bool {
    matches!(code_point, 0x000A | 0x000D | 0x2028 | 0x2029)
}
