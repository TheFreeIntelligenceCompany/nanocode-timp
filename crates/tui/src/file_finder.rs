use crate::theme::Theme;
use crate::ui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

const TOP_K: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Entry {
    start: u32,
    len: u32,
    name_start: u32,
}

#[derive(Clone, Debug, Default)]
pub struct FileFinder {
    files: Vec<String>,
    folder_entries: Vec<String>,
    choice_count: usize,
    query: String,
    normalized_query: String,
    arena: Vec<u8>,
    entries: Vec<Entry>,
    masks: Vec<u64>,
    matches: Vec<usize>,
    selected: usize,
    listing: bool,
}

impl FileFinder {
    #[must_use]
    pub fn new(files: Vec<String>) -> Self {
        Self::with_choices(files, Vec::new())
    }

    #[must_use]
    pub fn with_choices(mut files: Vec<String>, mut choices: Vec<String>) -> Self {
        files.sort_unstable_by(|left, right| {
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        });
        files.dedup();
        let choice_count = choices.len();
        choices.extend(files);
        let total_bytes: usize = choices.iter().map(String::len).sum();
        let mut arena = Vec::with_capacity(total_bytes);
        let mut entries = Vec::with_capacity(choices.len());
        let mut masks = Vec::with_capacity(choices.len());
        for path in &choices {
            let start = u32::try_from(arena.len()).unwrap_or(u32::MAX);
            let mut mask = 0_u64;
            if path.is_ascii() {
                for &byte in path.as_bytes() {
                    let lower = byte.to_ascii_lowercase();
                    arena.push(lower);
                    mask |= byte_bit(lower);
                }
            } else {
                let lower = path.to_lowercase();
                for byte in lower.bytes() {
                    mask |= byte_bit(byte);
                }
                arena.extend_from_slice(lower.as_bytes());
            }
            let end = u32::try_from(arena.len()).unwrap_or(u32::MAX);
            let len = end.saturating_sub(start);
            let slice = &arena[start as usize..end as usize];
            let trimmed = slice.strip_suffix(b"/").unwrap_or(slice);
            let name_start = trimmed
                .iter()
                .rposition(|&byte| byte == b'/')
                .map_or(0, |index| u32::try_from(index + 1).unwrap_or(u32::MAX));
            entries.push(Entry {
                start,
                len,
                name_start,
            });
            masks.push(mask);
        }
        let mut finder = Self {
            files: choices,
            folder_entries: Vec::new(),
            choice_count,
            query: String::new(),
            normalized_query: String::new(),
            arena,
            entries,
            masks,
            matches: Vec::new(),
            selected: 0,
            listing: false,
        };
        finder.refresh("", false);
        finder
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: &str) {
        if self.query != query {
            let normalized = if query.is_ascii() {
                query.to_ascii_lowercase()
            } else {
                query.to_lowercase()
            };
            let narrowed =
                !self.normalized_query.is_empty() && normalized.starts_with(&self.normalized_query);
            query.clone_into(&mut self.query);
            self.normalized_query = normalized;
            let q = self.normalized_query.clone();
            self.refresh(&q, narrowed);
        }
    }

    #[must_use]
    pub const fn matches(&self) -> usize {
        self.matches.len()
    }

    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        let index = *self.matches.get(self.selected)?;
        Some(self.path_at(index))
    }

    #[must_use]
    pub fn selected_choice(&self) -> Option<usize> {
        self.matches
            .get(self.selected)
            .copied()
            .filter(|&index| index < self.choice_count)
    }

    pub const fn select_next(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    pub const fn select_previous(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + self.matches.len() - 1) % self.matches.len();
        }
    }

    fn path_at(&self, index: usize) -> &str {
        if index < self.files.len() {
            self.files[index].as_str()
        } else {
            self.folder_entries[index - self.files.len()].as_str()
        }
    }

    fn entry_str(&self, index: usize) -> (&str, usize) {
        let entry = self.entries[index];
        let start = entry.start as usize;
        let end = start + entry.len as usize;
        let bytes = &self.arena[start..end];
        let text = std::str::from_utf8(bytes).unwrap_or("");
        (text, entry.name_start as usize)
    }

    fn refresh(&mut self, query: &str, narrowed: bool) {
        let _span = nanocode_trace::info_span!(
            "tui.finder.filter",
            files = self.files.len(),
            query.bytes = self.query.len()
        )
        .entered();
        if query.is_empty() {
            self.folder_entries.clear();
            self.matches.clear();
            self.matches.extend(0..self.entries.len());
            self.selected = 0;
            self.listing = false;
            return;
        }
        if self.list_folder(query) {
            return;
        }
        let was_listing = std::mem::take(&mut self.listing);
        if was_listing {
            self.folder_entries.clear();
        }
        let query_mask = query_mask(query);
        let query_ascii = query.is_ascii();
        let mut scored = Vec::new();
        if narrowed && !was_listing {
            for &index in &self.matches {
                if self.masks[index] & query_mask != query_mask {
                    continue;
                }
                let (path, name_start) = self.entry_str(index);
                if let Some(value) = score(path, name_start, query, query_ascii) {
                    scored.push((std::cmp::Reverse(value), index));
                }
            }
        } else {
            for (index, &mask) in self.masks.iter().enumerate() {
                if mask & query_mask != query_mask {
                    continue;
                }
                let (path, name_start) = self.entry_str(index);
                if let Some(value) = score(path, name_start, query, query_ascii) {
                    scored.push((std::cmp::Reverse(value), index));
                }
            }
        }
        if scored.len() > TOP_K {
            scored.select_nth_unstable(TOP_K);
            scored[..TOP_K].sort_unstable();
        } else {
            scored.sort_unstable();
        }
        self.matches.clear();
        self.matches
            .extend(scored.into_iter().map(|(_, index)| index));
        self.selected = 0;
    }

    fn list_folder(&mut self, query: &str) -> bool {
        if !query.ends_with('/') {
            return false;
        }
        let mut direct_files = Vec::new();
        let mut subdirs = std::collections::BTreeSet::new();
        let query_bytes = query.as_bytes();
        for (index, entry) in self.entries.iter().enumerate() {
            let start = entry.start as usize;
            let len = entry.len as usize;
            if len <= query_bytes.len() {
                continue;
            }
            let norm = &self.arena[start..start + len];
            if !norm.starts_with(query_bytes) {
                continue;
            }
            let rest = &norm[query_bytes.len()..];
            if let Some(slash) = memchr::memchr(b'/', rest) {
                if slash > 0 {
                    let orig = &self.files[index];
                    let prefix_len = self.query.len() + slash + 1;
                    if orig.is_char_boundary(prefix_len) {
                        subdirs.insert(orig[..prefix_len].to_owned());
                    }
                }
            } else if !rest.is_empty() {
                direct_files.push(index);
            }
        }
        if subdirs.is_empty() && direct_files.is_empty() {
            return false;
        }
        self.folder_entries.clear();
        let base = self.files.len();
        self.folder_entries.extend(subdirs);
        self.matches.clear();
        self.matches.extend(base..base + self.folder_entries.len());
        self.matches.extend(direct_files);
        self.selected = 0;
        self.listing = true;
        true
    }

    #[must_use]
    pub fn lines(&self, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let offset = (self.selected + 1).saturating_sub(rows);
        let mut lines = self
            .matches
            .iter()
            .enumerate()
            .skip(offset)
            .take(rows)
            .map(|(position, index)| {
                let path = self.path_at(*index);
                let folder = path.strip_suffix('/');
                let (directory, name) = folder
                    .unwrap_or(path)
                    .rsplit_once('/')
                    .map_or(("", folder.unwrap_or(path)), |(directory, name)| {
                        (directory, name)
                    });
                let name = if folder.is_some() {
                    format!("{name}/")
                } else {
                    name.to_owned()
                };
                let selected = position == self.selected;
                let marker = if selected { "› " } else { "  " };
                let mut name_style = Style::default().fg(theme.text());
                if selected {
                    name_style = name_style.fg(theme.accent()).add_modifier(Modifier::BOLD);
                }
                let mut spans = vec![
                    Span::styled(marker, Style::default().fg(theme.accent())),
                    Span::styled(name, name_style),
                ];
                if !directory.is_empty() {
                    spans.push(Span::styled(
                        format!("  {directory}/"),
                        Style::default().fg(theme.muted()),
                    ));
                }
                Line::from(spans)
            })
            .collect::<Vec<_>>();
        if lines.is_empty() {
            lines.push(Line::styled(
                "  no matching files",
                Style::default().fg(theme.muted()),
            ));
        }
        lines
    }
}

#[inline]
const fn byte_bit(byte: u8) -> u64 {
    match byte {
        b'a'..=b'z' => 1_u64 << (byte - b'a'),
        b'0'..=b'9' => 1_u64 << (26 + (byte - b'0')),
        b'/' => 1_u64 << 36,
        b'.' => 1_u64 << 37,
        b'-' => 1_u64 << 38,
        b'_' => 1_u64 << 39,
        b' ' => 1_u64 << 40,
        b':' => 1_u64 << 41,
        b'@' => 1_u64 << 42,
        b'+' => 1_u64 << 43,
        b'~' => 1_u64 << 44,
        b'$' => 1_u64 << 45,
        0..=127 => 1_u64 << (46 + (byte % 17)),
        _ => 1_u64 << 63,
    }
}

#[inline]
fn query_mask(query: &str) -> u64 {
    let mut mask = 0_u64;
    for byte in query.bytes() {
        mask |= byte_bit(byte);
    }
    mask
}

fn score(path: &str, name_start: usize, query: &str, query_ascii: bool) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let bytes = path.as_bytes();
    let mut total = 0_i64;
    let mut position = 0;
    let mut previous: Option<usize> = None;
    if query_ascii {
        for &byte in query.as_bytes() {
            let found = memchr::memchr(byte, &bytes[position..])? + position;
            total += 1;
            if previous.is_some_and(|prev| prev + 1 == found) {
                total += 5;
            }
            if found >= name_start {
                total += 3;
            }
            if found == name_start
                || found > 0 && matches!(bytes[found - 1], b'/' | b'_' | b'-' | b'.')
            {
                total += 4;
            }
            previous = Some(found);
            position = found + 1;
        }
    } else {
        for character in query.chars() {
            let found = if character.is_ascii() {
                memchr::memchr(character as u8, &bytes[position..])?
            } else {
                path[position..].find(character)?
            } + position;
            total += 1;
            if previous.is_some_and(|prev| prev + 1 == found) {
                total += 5;
            }
            if found >= name_start {
                total += 3;
            }
            if found == name_start
                || found > 0 && matches!(bytes[found - 1], b'/' | b'_' | b'-' | b'.')
            {
                total += 4;
            }
            previous = Some(found);
            position = found + character.len_utf8();
        }
    }
    if path.as_bytes()[name_start..].starts_with(query.as_bytes()) {
        total += 20;
    }
    Some(total)
}
