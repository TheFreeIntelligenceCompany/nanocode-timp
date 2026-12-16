use crate::input::{KeyCode, KeyEvent, KeyModifiers};
use crate::ui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use nanocode_sync::SwapOption;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{format::normalize_line_endings, history::History, theme::Theme, unicode};

const PROMPT: &str = "› ";
const CONTINUATION: &str = "  ";
const UNDO_EDITS_MAX: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    Ignored,
    Edited,
    Moved,
    Submit(String),
}

#[derive(Debug, Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    history: History,
    placeholder: String,
    bare: bool,
    preferred_column: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    killed: String,
    layout: SwapOption<(usize, Arc<[Row]>)>,
    width: AtomicUsize,
    view_rows: AtomicUsize,
    scroll: AtomicUsize,
}

#[derive(Clone, Debug)]
struct Row {
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
struct Edit {
    start: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
    cursor_after: usize,
    typing: bool,
}

impl Clone for Composer {
    fn clone(&self) -> Self {
        Self {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            history: self.history.clone(),
            placeholder: self.placeholder.clone(),
            bare: self.bare,
            preferred_column: self.preferred_column,
            undo: self.undo.clone(),
            redo: self.redo.clone(),
            killed: self.killed.clone(),
            layout: SwapOption::new(self.layout.load_full()),
            width: AtomicUsize::new(self.width.load(Ordering::Relaxed)),
            view_rows: AtomicUsize::new(self.view_rows.load(Ordering::Relaxed)),
            scroll: AtomicUsize::new(self.scroll.load(Ordering::Relaxed)),
        }
    }
}

impl Composer {
    #[must_use]
    pub fn new(placeholder: impl Into<String>, history: History) -> Self {
        Self {
            placeholder: placeholder.into(),
            history,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn bare(mut self, bare: bool) -> Self {
        self.bare = bare;
        self
    }

    const fn prompt(&self) -> (&'static str, &'static str) {
        if self.bare {
            ("", "")
        } else {
            (PROMPT, CONTINUATION)
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[must_use]
    pub const fn history(&self) -> &History {
        &self.history
    }

    pub const fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.replace(0, self.text.len(), &text, false);
        self.cursor = self.text.len();
    }

    pub fn take(&mut self) -> String {
        self.layout.store(None);
        self.cursor = 0;
        self.anchor = None;
        self.preferred_column = None;
        self.undo.clear();
        self.redo.clear();
        self.scroll.store(0, Ordering::Relaxed);
        self.history.reset();
        std::mem::take(&mut self.text)
    }

    pub fn insert_str(&mut self, text: &str) {
        let text = normalize_line_endings(text);
        self.replace_selection(&text, false);
    }

    #[must_use]
    pub fn mention(&self, sigil: char) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        let start = before.rfind(char::is_whitespace).map_or(0, |index| {
            index + before[index..].chars().next().map_or(1, char::len_utf8)
        });
        let token = &before[start..];
        token.strip_prefix(sigil).map(|query| (start, query))
    }

    pub fn replace_before_cursor(&mut self, start: usize, replacement: &str) {
        if start <= self.cursor && self.text.is_char_boundary(start) {
            self.replace(start, self.cursor, replacement, false);
        }
    }

    pub fn paste(&mut self, text: &str) -> ComposerAction {
        self.insert_str(text);
        ComposerAction::Edited
    }

    #[must_use]
    pub fn selection(&self) -> Option<&str> {
        self.selection_range()
            .map(|(start, end)| &self.text[start..end])
    }

    pub fn cut(&mut self) -> Option<String> {
        let (start, end) = self.selection_range()?;
        let text = self.text[start..end].to_owned();
        self.replace(start, end, "", false);
        Some(text)
    }

    pub fn select_all(&mut self) -> ComposerAction {
        if self.text.is_empty() {
            return ComposerAction::Ignored;
        }
        self.anchor = Some(0);
        self.cursor = self.text.len();
        self.end_typing();
        ComposerAction::Moved
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selection_range().is_some() && self.anchor.take().is_some()
    }

    #[must_use]
    pub fn overflows(&self) -> bool {
        let rows = self.current_rows();
        rows.len() > self.view_rows.load(Ordering::Relaxed)
    }

    pub fn undo(&mut self) -> ComposerAction {
        let Some(mut edit) = self.undo.pop() else {
            return ComposerAction::Ignored;
        };
        let end = edit.start + edit.inserted.len();
        assert_eq!(
            self.text.get(edit.start..end),
            Some(edit.inserted.as_str()),
            "an undo step finds the text it inserted"
        );
        self.text.replace_range(edit.start..end, &edit.removed);
        self.cursor = edit.cursor_before;
        self.changed();
        edit.typing = false;
        self.redo.push(edit);
        ComposerAction::Edited
    }

    pub fn redo(&mut self) -> ComposerAction {
        let Some(edit) = self.redo.pop() else {
            return ComposerAction::Ignored;
        };
        let end = edit.start + edit.removed.len();
        assert_eq!(
            self.text.get(edit.start..end),
            Some(edit.removed.as_str()),
            "a redo step finds the text it removed"
        );
        self.text.replace_range(edit.start..end, &edit.inserted);
        self.cursor = edit.cursor_after;
        self.changed();
        self.undo.push(edit);
        ComposerAction::Edited
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let command = key.modifiers.contains(KeyModifiers::SUPER);
        if command {
            return self.command_key(key.code, shift);
        }
        match key.code {
            KeyCode::Enter if shift || alt => self.edit(|composer| composer.insert_str("\n")),
            KeyCode::Enter => self.enter(),
            KeyCode::Char('j') if control => self.edit(|composer| composer.insert_str("\n")),
            KeyCode::Char('_' | '7') if control => self.undo(),
            KeyCode::Char('-') if control && shift => self.undo(),
            KeyCode::Char('y') if control => self.yank(),
            KeyCode::Char('n') if control => self.history_newer(),
            KeyCode::Char('a') if control => self.moved(shift, Self::line_start),
            KeyCode::Char('e') if control => self.moved(shift, Self::line_end),
            KeyCode::Char('b') if control => self.moved(shift, Self::left),
            KeyCode::Char('f') if control => self.moved(shift, Self::right),
            KeyCode::Char('b') if alt => self.moved(shift, Self::word_left),
            KeyCode::Char('f') if alt => self.moved(shift, Self::word_right),
            KeyCode::Char('u') if control => self.kill_to_line_start(),
            KeyCode::Char('k') if control => self.kill_to_line_end(),
            KeyCode::Char('w') if control => self.kill_whitespace_word_back(),
            KeyCode::Char('h') if control => self.delete_back(),
            KeyCode::Char('d') if control => self.delete_forward(),
            KeyCode::Char('d') if alt => self.delete_word_forward(),
            KeyCode::Char(character) if !control => {
                let mut bytes = [0; 4];
                let typed = character.encode_utf8(&mut bytes);
                self.edit(|composer| composer.replace_selection(typed, true))
            }
            KeyCode::Tab if !control && !alt => {
                self.edit(|composer| composer.replace_selection("    ", false))
            }
            KeyCode::Backspace if alt || control => self.delete_word_back(),
            KeyCode::Backspace => self.delete_back(),
            KeyCode::Delete if alt || control => self.delete_word_forward(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left if control || alt => self.moved(shift, Self::word_left),
            KeyCode::Right if control || alt => self.moved(shift, Self::word_right),
            KeyCode::Left => self.horizontal(shift, false),
            KeyCode::Right => self.horizontal(shift, true),
            KeyCode::Home if control => self.moved(shift, Self::draft_start),
            KeyCode::End if control => self.moved(shift, Self::draft_end),
            KeyCode::Home => self.moved(shift, Self::line_start),
            KeyCode::End => self.moved(shift, Self::line_end),
            KeyCode::Up if alt => self.moved(shift, Self::paragraph_up),
            KeyCode::Down if alt => self.moved(shift, Self::paragraph_down),
            KeyCode::Up => self.vertical(true, shift),
            KeyCode::Down => self.vertical(false, shift),
            KeyCode::PageUp => self.page(true, shift),
            KeyCode::PageDown => self.page(false, shift),
            _ => ComposerAction::Ignored,
        }
    }

    fn command_key(&mut self, code: KeyCode, shift: bool) -> ComposerAction {
        match code {
            KeyCode::Char('z' | 'Z') if shift => self.redo(),
            KeyCode::Char('Z') => self.redo(),
            KeyCode::Char('z') => self.undo(),
            KeyCode::Char('a') => self.select_all(),
            KeyCode::Left => self.moved(shift, Self::line_start),
            KeyCode::Right => self.moved(shift, Self::line_end),
            KeyCode::Up => self.moved(shift, Self::draft_start),
            KeyCode::Down => self.moved(shift, Self::draft_end),
            KeyCode::Backspace => self.kill_to_line_start(),
            KeyCode::Delete => self.kill_to_line_end(),
            _ => ComposerAction::Ignored,
        }
    }

    fn enter(&mut self) -> ComposerAction {
        if self.selection_range().is_none() && self.text[..self.cursor].ends_with('\\') {
            return self.edit(|composer| {
                composer.replace(composer.cursor - 1, composer.cursor, "\n", false);
            });
        }
        if self.text.trim().is_empty() {
            return ComposerAction::Ignored;
        }
        let text = self.take();
        self.history.push(text.clone());
        ComposerAction::Submit(text)
    }

    fn edit(&mut self, change: impl FnOnce(&mut Self)) -> ComposerAction {
        change(self);
        self.preferred_column = None;
        ComposerAction::Edited
    }

    fn moved(&mut self, select: bool, movement: impl FnOnce(&mut Self)) -> ComposerAction {
        self.start_motion(select);
        movement(self);
        self.preferred_column = None;
        ComposerAction::Moved
    }

    fn start_motion(&mut self, select: bool) {
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.end_typing();
    }

    fn end_typing(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.typing = false;
        }
    }

    fn horizontal(&mut self, select: bool, forward: bool) -> ComposerAction {
        match self.selection_range() {
            Some((start, end)) if !select => self.moved(false, |composer| {
                composer.cursor = if forward { end } else { start };
            }),
            _ if forward => self.moved(select, Self::right),
            _ => self.moved(select, Self::left),
        }
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        assert!(
            anchor <= self.text.len(),
            "the selection anchor lies in the draft"
        );
        match anchor.cmp(&self.cursor) {
            std::cmp::Ordering::Less => Some((anchor, self.cursor)),
            std::cmp::Ordering::Greater => Some((self.cursor, anchor)),
            std::cmp::Ordering::Equal => None,
        }
    }

    fn replace(&mut self, start: usize, end: usize, inserted: &str, typing: bool) {
        assert!(start <= end, "an edit's range starts before it ends");
        assert!(end <= self.text.len(), "an edit's range lies in the draft");
        if start == end && inserted.is_empty() || self.text[start..end] == *inserted {
            return;
        }
        let cursor_before = self.cursor;
        let removed = self.text[start..end].to_owned();
        self.text.replace_range(start..end, inserted);
        self.cursor = start + inserted.len();
        self.changed();
        self.record(Edit {
            start,
            removed,
            inserted: inserted.to_owned(),
            cursor_before,
            cursor_after: self.cursor,
            typing,
        });
    }

    fn changed(&mut self) {
        self.layout.store(None);
        self.anchor = None;
        self.preferred_column = None;
    }

    fn record(&mut self, edit: Edit) {
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && edit.typing
            && edit.removed.is_empty()
            && last.typing
            && last.cursor_after == edit.cursor_before
            && last.start + last.inserted.len() == edit.start
            && !last.inserted.ends_with(char::is_whitespace)
        {
            last.inserted.push_str(&edit.inserted);
            last.cursor_after = edit.cursor_after;
            return;
        }
        if self.undo.len() == UNDO_EDITS_MAX {
            self.undo.remove(0);
        }
        self.undo.push(edit);
    }

    fn replace_selection(&mut self, inserted: &str, typing: bool) {
        let (start, end) = self.selection_range().unwrap_or((self.cursor, self.cursor));
        self.replace(start, end, inserted, typing);
    }

    fn delete(&mut self, start: usize, end: usize) -> ComposerAction {
        let (start, end) = self.selection_range().unwrap_or((start, end));
        if start == end {
            return ComposerAction::Ignored;
        }
        self.edit(|composer| composer.replace(start, end, "", false))
    }

    fn kill(&mut self, start: usize, end: usize) -> ComposerAction {
        let (start, end) = self.selection_range().unwrap_or((start, end));
        if start == end {
            return ComposerAction::Ignored;
        }
        self.killed = self.text[start..end].to_owned();
        self.edit(|composer| composer.replace(start, end, "", false))
    }

    fn yank(&mut self) -> ComposerAction {
        if self.killed.is_empty() {
            return ComposerAction::Ignored;
        }
        let killed = std::mem::take(&mut self.killed);
        self.edit(|composer| composer.replace_selection(&killed, false));
        self.killed = killed;
        ComposerAction::Edited
    }

    fn delete_back(&mut self) -> ComposerAction {
        self.delete(self.previous_boundary(self.cursor), self.cursor)
    }

    fn delete_forward(&mut self) -> ComposerAction {
        self.delete(self.cursor, self.next_boundary(self.cursor))
    }

    fn delete_word_back(&mut self) -> ComposerAction {
        self.delete(self.word_left_offset(), self.cursor)
    }

    fn delete_word_forward(&mut self) -> ComposerAction {
        let after = &self.text[self.cursor..];
        let rest = after.trim_start_matches(is_word);
        let rest = rest.trim_start_matches(|character: char| !is_word(character));
        self.delete(self.cursor, self.text.len() - rest.len())
    }

    fn kill_to_line_start(&mut self) -> ComposerAction {
        let start = self.line_start_offset();
        let start = if start == self.cursor && start > 0 {
            start - 1
        } else {
            start
        };
        self.kill(start, self.cursor)
    }

    fn kill_to_line_end(&mut self) -> ComposerAction {
        let end = self.line_end_offset();
        let end = if end == self.cursor && end < self.text.len() {
            end + 1
        } else {
            end
        };
        self.kill(self.cursor, end)
    }

    fn kill_whitespace_word_back(&mut self) -> ComposerAction {
        let line_start = self.line_start_offset();
        let before = &self.text[line_start..self.cursor];
        let trimmed = before.trim_end_matches(|character: char| character.is_ascii_whitespace());
        let start = trimmed
            .rfind(|character: char| character.is_ascii_whitespace())
            .map_or(0, |index| index + 1);
        self.kill(line_start + start, self.cursor)
    }

    fn current_rows(&self) -> Arc<[Row]> {
        match self.width.load(Ordering::Relaxed) {
            0 => self.rows(usize::MAX),
            width => self.rows(width),
        }
    }

    fn row_offset(&self, rows: &[Row], index: usize, column: usize) -> usize {
        let row = &rows[index];
        let mut width = 0;
        for (offset, grapheme) in unicode::grapheme_indices(&self.text[row.start..row.end]) {
            width += unicode::width(grapheme);
            if width > column {
                return row.start + offset;
            }
        }
        if rows
            .get(index + 1)
            .is_some_and(|next| next.start == row.end)
        {
            return self.previous_boundary(row.end);
        }
        row.end
    }

    fn move_rows(&mut self, up: bool, count: usize, select: bool) -> bool {
        let rows = self.current_rows();
        let (row, _) = self.cursor_cell(&rows);
        let target = if up {
            row.saturating_sub(count)
        } else {
            (row + count).min(rows.len() - 1)
        };
        if target == row {
            return false;
        }
        let column = self
            .preferred_column
            .unwrap_or_else(|| unicode::width(&self.text[rows[row].start..self.cursor]));
        self.start_motion(select);
        self.cursor = self.row_offset(&rows, target, column);
        self.preferred_column = Some(column);
        true
    }

    fn vertical(&mut self, up: bool, select: bool) -> ComposerAction {
        if self.history.is_browsing() && !select {
            return self.history_step(up);
        }
        if self.move_rows(up, 1, select) {
            return ComposerAction::Moved;
        }
        let edge = if up { 0 } else { self.text.len() };
        if select || self.cursor != edge {
            return self.moved(select, |composer| composer.cursor = edge);
        }
        if up {
            return self.history_step(true);
        }
        ComposerAction::Ignored
    }

    fn page(&mut self, up: bool, select: bool) -> ComposerAction {
        let page = self.view_rows.load(Ordering::Relaxed).max(1);
        if self.move_rows(up, page, select) {
            return ComposerAction::Moved;
        }
        let edge = if up { 0 } else { self.text.len() };
        self.moved(select, |composer| composer.cursor = edge)
    }

    fn history_newer(&mut self) -> ComposerAction {
        if !self.history.is_browsing() {
            return ComposerAction::Ignored;
        }
        self.history_step(false)
    }

    fn history_step(&mut self, up: bool) -> ComposerAction {
        let entry = if up {
            self.history.older(&self.text).map(str::to_owned)
        } else {
            self.history.newer().map(str::to_owned)
        };
        match entry {
            Some(entry) => {
                self.text = entry;
                self.cursor = self.text.len();
                self.undo.clear();
                self.redo.clear();
                self.changed();
                ComposerAction::Edited
            }
            None => ComposerAction::Ignored,
        }
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        unicode::grapheme_indices(&self.text[..offset])
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        unicode::graphemes(&self.text[offset..])
            .next()
            .map_or(self.text.len(), |grapheme| offset + grapheme.len())
    }

    fn left(&mut self) {
        self.cursor = self.previous_boundary(self.cursor);
    }

    fn right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
    }

    fn line_start_offset(&self) -> usize {
        line_start_at(&self.text, self.cursor)
    }

    fn line_end_offset(&self) -> usize {
        line_end_at(&self.text, self.cursor)
    }

    fn line_start(&mut self) {
        self.cursor = self.line_start_offset();
    }

    fn line_end(&mut self) {
        self.cursor = self.line_end_offset();
    }

    const fn draft_start(&mut self) {
        self.cursor = 0;
    }

    const fn draft_end(&mut self) {
        self.cursor = self.text.len();
    }

    fn paragraph_up(&mut self) {
        self.cursor = previous_paragraph_start(&self.text, self.cursor);
    }

    fn paragraph_down(&mut self) {
        self.cursor = next_paragraph_start(&self.text, self.cursor);
    }

    fn word_left_offset(&self) -> usize {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches(|character: char| !is_word(character));
        trimmed
            .rfind(|character: char| !is_word(character))
            .map_or(0, |index| {
                index + trimmed[index..].chars().next().map_or(1, char::len_utf8)
            })
    }

    fn word_right_offset(&self) -> usize {
        let after = &self.text[self.cursor..];
        let skipped = after.len()
            - after
                .trim_start_matches(|character: char| !is_word(character))
                .len();
        let rest = &after[skipped..];
        let word = rest
            .find(|character: char| !is_word(character))
            .unwrap_or(rest.len());
        self.cursor + skipped + word
    }

    fn word_left(&mut self) {
        self.cursor = self.word_left_offset();
    }

    fn word_right(&mut self) {
        self.cursor = self.word_right_offset();
    }

    fn rows(&self, width: usize) -> Arc<[Row]> {
        if let Some(cached) = self.layout.load_full()
            && cached.0 == width
        {
            return Arc::clone(&cached.1);
        }
        let content = width.saturating_sub(unicode::width(self.prompt().0)).max(1);
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in self.text.split('\n') {
            if crate::text::ascii_prefix(line, false) == line.len() {
                for start in (0..line.len()).step_by(content) {
                    rows.push(Row {
                        start: line_start + start,
                        end: line_start + (start + content).min(line.len()),
                    });
                }
                if line.is_empty() {
                    rows.push(Row {
                        start: line_start,
                        end: line_start,
                    });
                }
                line_start += line.len() + 1;
                continue;
            }
            let mut row_start = line_start;
            let mut row_width = 0;
            for (index, grapheme) in unicode::grapheme_indices(line) {
                let grapheme_width = unicode::width(grapheme);
                if row_width + grapheme_width > content && row_width > 0 {
                    rows.push(Row {
                        start: row_start,
                        end: line_start + index,
                    });
                    row_start = line_start + index;
                    row_width = 0;
                }
                row_width += grapheme_width;
            }
            rows.push(Row {
                start: row_start,
                end: line_start + line.len(),
            });
            line_start += line.len() + 1;
        }
        let rows: Arc<[Row]> = rows.into();
        self.layout
            .store(Some(Arc::new((width, Arc::clone(&rows)))));
        rows
    }

    fn cursor_cell(&self, rows: &[Row]) -> (usize, usize) {
        let cursor = self.cursor;
        rows.iter()
            .enumerate()
            .find(|(index, row)| {
                row.start <= cursor
                    && (cursor < row.end
                        || cursor == row.end
                            && rows.get(index + 1).is_none_or(|next| next.start != cursor))
            })
            .map_or((0, unicode::width(self.prompt().0)), |(index, row)| {
                (
                    index,
                    unicode::width(self.prompt().0) + unicode::width(&self.text[row.start..cursor]),
                )
            })
    }

    #[must_use]
    pub fn height(&self, width: u16) -> u16 {
        let _span =
            nanocode_trace::info_span!("tui.composer.layout", width, text.bytes = self.text.len())
                .entered();
        self.width.store(usize::from(width), Ordering::Relaxed);
        u16::try_from(self.rows(usize::from(width)).len()).unwrap_or(u16::MAX)
    }

    pub fn render(
        &self,
        area: Rect,
        buffer: &mut Buffer,
        theme: &Theme,
        active: bool,
    ) -> Option<Position> {
        let _span = nanocode_trace::info_span!(
            "tui.composer.render",
            width = area.width,
            height = area.height,
            text.bytes = self.text.len(),
            active
        )
        .entered();
        if area.width == 0 || area.height == 0 {
            return None;
        }
        self.width.store(usize::from(area.width), Ordering::Relaxed);
        self.view_rows
            .store(usize::from(area.height), Ordering::Relaxed);
        let prompt_style = Style::default()
            .fg(if active {
                theme.accent()
            } else {
                theme.muted()
            })
            .add_modifier(Modifier::BOLD);
        if self.text.is_empty() {
            self.scroll.store(0, Ordering::Relaxed);
            Paragraph::new(Line::from(vec![
                Span::styled(self.prompt().0, prompt_style),
                Span::styled(self.placeholder.clone(), Style::default().fg(theme.muted())),
            ]))
            .render(area, buffer);
            return active
                .then(|| Position::new(area.x + unicode::width(self.prompt().0) as u16, area.y));
        }
        let rows = self.rows(usize::from(area.width));
        let (cursor_row, cursor_column) = self.cursor_cell(&rows);
        let visible = usize::from(area.height);
        let offset = self.scroll_offset(rows.len(), cursor_row, visible);
        let text_style = Style::default().fg(theme.text());
        let selected_style = text_style.add_modifier(Modifier::REVERSED);
        let selection = self.selection_range();
        let lines = rows
            .iter()
            .skip(offset)
            .take(visible)
            .enumerate()
            .map(|(index, row)| {
                let prefix = if index + offset == 0 {
                    Span::styled(self.prompt().0, prompt_style)
                } else {
                    Span::raw(self.prompt().1)
                };
                let mut spans = vec![prefix];
                let (start, end) = selection.map_or((row.end, row.end), |(start, end)| {
                    (
                        start.clamp(row.start, row.end),
                        end.clamp(row.start, row.end),
                    )
                });
                for (range, style) in [
                    (row.start..start, text_style),
                    (start..end, selected_style),
                    (end..row.end, text_style),
                ] {
                    if !range.is_empty() {
                        spans.push(Span::styled(self.text[range].to_owned(), style));
                    }
                }
                Line::from(spans)
            })
            .collect::<Vec<_>>();
        Paragraph::new(lines).render(area, buffer);
        let column = u16::try_from(cursor_column)
            .unwrap_or(u16::MAX)
            .min(area.width - 1);
        let row = u16::try_from(cursor_row - offset).unwrap_or(0);
        active.then(|| Position::new(area.x + column, area.y + row))
    }

    fn scroll_offset(&self, rows: usize, cursor_row: usize, visible: usize) -> usize {
        let last = rows.saturating_sub(visible);
        let offset = self.scroll.load(Ordering::Relaxed).min(last);
        let offset = if cursor_row < offset {
            cursor_row
        } else if cursor_row >= offset + visible {
            cursor_row + 1 - visible
        } else {
            offset
        };
        self.scroll.store(offset, Ordering::Relaxed);
        offset
    }
}

fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn line_start_at(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end_at(text: &str, offset: usize) -> usize {
    text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index)
}

fn previous_line_start(text: &str, line_start: usize) -> Option<usize> {
    line_start
        .checked_sub(1)
        .map(|end| line_start_at(text, end))
}

fn is_blank_line(text: &str, line_start: usize) -> bool {
    text[line_start..line_end_at(text, line_start)]
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
}

fn paragraph_start(text: &str, line_start: usize) -> usize {
    let mut start = line_start;
    while let Some(previous) = previous_line_start(text, start)
        && !is_blank_line(text, previous)
    {
        start = previous;
    }
    start
}

fn previous_paragraph_start(text: &str, cursor: usize) -> usize {
    let mut line = line_start_at(text, cursor);
    while is_blank_line(text, line) {
        let Some(previous) = previous_line_start(text, line) else {
            return 0;
        };
        line = previous;
    }
    let start = paragraph_start(text, line);
    if cursor > start {
        return start;
    }
    let Some(mut previous) = previous_line_start(text, start) else {
        return 0;
    };
    while is_blank_line(text, previous) {
        let Some(earlier) = previous_line_start(text, previous) else {
            return 0;
        };
        previous = earlier;
    }
    paragraph_start(text, previous)
}

fn next_paragraph_start(text: &str, cursor: usize) -> usize {
    let mut line = line_start_at(text, cursor);
    let mut blank = false;
    loop {
        let end = line_end_at(text, line);
        let line_blank = is_blank_line(text, line);
        if blank && !line_blank {
            return line;
        }
        blank |= line_blank;
        if end == text.len() {
            return text.len();
        }
        line = end + 1;
    }
}
