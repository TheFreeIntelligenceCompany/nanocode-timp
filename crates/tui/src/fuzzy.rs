use std::cmp::Reverse;

pub const SUGGESTION_EDITS_MAX: usize = 2;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Tier {
    Fuzzy,
    Words,
    Substring,
    Prefix,
    Exact,
}

#[derive(Clone, Copy, Debug)]
pub enum Field<'a> {
    Name(&'a str),
    Text(&'a str),
}

impl<'a> Field<'a> {
    const fn text(self) -> &'a str {
        match self {
            Self::Name(text) | Self::Text(text) => text,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Match {
    pub tier: Tier,
    pub field: usize,
}

impl Match {
    #[must_use]
    pub const fn rank(self) -> (Reverse<Tier>, usize) {
        (Reverse(self.tier), self.field)
    }
}

#[must_use]
pub fn find(query: &str, fields: &[Field<'_>]) -> Option<Match> {
    assert!(!fields.is_empty());
    let query = query.trim().chars().collect::<Vec<_>>();
    if query.is_empty() {
        return Some(Match {
            tier: Tier::Exact,
            field: 0,
        });
    }
    let fields = fields
        .iter()
        .map(|field| (*field, field.text().chars().collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    whole(&query, &fields).or_else(|| words(&query, &fields))
}

#[must_use]
pub fn nearest<'a>(word: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let word = word.to_lowercase().chars().collect::<Vec<_>>();
    let mut best: Option<(&str, usize)> = None;
    for candidate in candidates {
        let distance = edits(&word, &candidate.to_lowercase().chars().collect::<Vec<_>>());
        if distance <= SUGGESTION_EDITS_MAX && best.is_none_or(|(_, best)| distance < best) {
            best = Some((candidate, distance));
        }
    }
    best.map(|(candidate, _)| candidate)
}

fn edits(left: &[char], right: &[char]) -> usize {
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    let mut current = vec![0; right.len() + 1];
    for (row, left) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, right) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left != right);
            current[column + 1] = (previous[column + 1] + 1)
                .min(current[column] + 1)
                .min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn whole(query: &[char], fields: &[(Field<'_>, Vec<char>)]) -> Option<Match> {
    let mut best: Option<Match> = None;
    for (index, (field, text)) in fields.iter().enumerate() {
        let tier = match field {
            Field::Name(_) if starts_with(text, query) => {
                if text.len() == query.len() {
                    Tier::Exact
                } else {
                    Tier::Prefix
                }
            }
            _ if contains(text, query) => Tier::Substring,
            _ => continue,
        };
        if best.is_none_or(|best| tier > best.tier) {
            best = Some(Match { tier, field: index });
        }
        if tier == Tier::Exact {
            break;
        }
    }
    best
}

fn words(query: &[char], fields: &[(Field<'_>, Vec<char>)]) -> Option<Match> {
    let mut found = Match {
        tier: Tier::Words,
        field: usize::MAX,
    };
    let mut saw_word = false;
    for word in query.split(|character| character.is_whitespace()) {
        let letters = word
            .iter()
            .copied()
            .filter(|character| word_char(*character))
            .collect::<Vec<_>>();
        if letters.is_empty() {
            continue;
        }
        saw_word = true;
        let matched = word_match(word, &letters, word.len() == query.len(), fields)?;
        if matched.tier == Tier::Fuzzy {
            found.tier = Tier::Fuzzy;
        }
        found.field = found.field.min(matched.field);
    }
    saw_word.then_some(found)
}

fn word_match(
    word: &[char],
    letters: &[char],
    whole_query: bool,
    fields: &[(Field<'_>, Vec<char>)],
) -> Option<Match> {
    let run = fields.iter().position(|(field, text)| match field {
        Field::Name(_) => contains_run(text, letters),
        Field::Text(_) => !whole_query && contains(text, word),
    });
    if let Some(field) = run {
        return Some(Match {
            tier: Tier::Words,
            field,
        });
    }
    fields
        .iter()
        .position(|(field, text)| {
            matches!(field, Field::Name(_)) && word_start_subsequence(text, letters)
        })
        .map(|field| Match {
            tier: Tier::Fuzzy,
            field,
        })
}

const fn word_char(character: char) -> bool {
    !character.is_ascii() || character.is_ascii_alphanumeric()
}

fn same(left: char, right: char) -> bool {
    left == right || left.to_lowercase().eq(right.to_lowercase())
}

fn starts_with(text: &[char], prefix: &[char]) -> bool {
    text.len() >= prefix.len()
        && text
            .iter()
            .zip(prefix)
            .all(|(left, right)| same(*left, *right))
}

fn contains(text: &[char], needle: &[char]) -> bool {
    needle.is_empty()
        || text
            .windows(needle.len())
            .any(|window| starts_with(window, needle))
}

fn contains_run(text: &[char], letters: &[char]) -> bool {
    (0..text.len()).any(|start| same(text[start], letters[0]) && run_at(text, start, letters))
}

fn run_at(text: &[char], start: usize, letters: &[char]) -> bool {
    let mut position = start;
    for letter in letters {
        while position < text.len() && !word_char(text[position]) {
            position += 1;
        }
        if position == text.len() || !same(text[position], *letter) {
            return false;
        }
        position += 1;
    }
    true
}

fn word_start(text: &[char], position: usize) -> bool {
    word_char(text[position])
        && (position == 0
            || !word_char(text[position - 1])
            || text[position - 1].is_ascii_digit() != text[position].is_ascii_digit())
}

fn word_start_subsequence(text: &[char], letters: &[char]) -> bool {
    let Some(anchor) = (0..text.len())
        .find(|position| word_start(text, *position) && same(text[*position], letters[0]))
    else {
        return false;
    };
    let mut rest = text[anchor + 1..].iter();
    letters[1..]
        .iter()
        .all(|letter| rest.any(|character| same(*character, *letter)))
}
