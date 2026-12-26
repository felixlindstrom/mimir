//! Small interactive building blocks: a one-line text input, a fuzzy picker, and a branch
//! chooser (type a new branch name or pick an existing one).
//!
//! Editing keys shared by `TextInput` and `TextArea`: Ctrl+Backspace / Alt+Backspace / Ctrl+H
//! delete the previous word, Ctrl+Delete / Alt+Delete / Alt+D the next, Ctrl+W deletes the
//! previous whitespace-delimited word, Ctrl+K / Ctrl+U delete to the end / start of the line,
//! Ctrl+Left / Alt+Left / Alt+B and Ctrl+Right / Alt+Right / Alt+F move by word, Ctrl+B / Ctrl+F
//! move a char, Ctrl+D deletes the char under the cursor, Ctrl+A/E and Home/End jump to the
//! line ends. `TextArea` also has Ctrl+Home / Ctrl+End for the whole buffer.

/// Word characters for word-wise editing (readline-style): alphanumeric or `_`.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Start of the word before `i`: skip non-word chars leftwards, then the word run.
fn prev_word_start(chars: &[char], mut i: usize) -> usize {
    while i > 0 && !is_word(chars[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word(chars[i - 1]) {
        i -= 1;
    }
    i
}

/// End of the word after `i`: skip non-word chars rightwards, then the word run.
fn next_word_end(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && !is_word(chars[i]) {
        i += 1;
    }
    while i < chars.len() && is_word(chars[i]) {
        i += 1;
    }
    i
}

/// Start of the whitespace-delimited word before `i` (unix-word-rubout, Ctrl+W).
fn prev_space_word_start(chars: &[char], mut i: usize) -> usize {
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

use crate::git::Branch;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Debug, Default)]
pub struct TextInput {
    chars: Vec<char>,
    cursor: usize,
}

impl TextInput {
    pub fn new(s: &str) -> Self {
        let chars: Vec<char> = s.chars().collect();
        TextInput {
            cursor: chars.len(),
            chars,
        }
    }
    pub fn value(&self) -> String {
        self.chars.iter().collect()
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    #[cfg(test)]
    pub fn set(&mut self, s: &str) {
        *self = TextInput::new(s);
    }
    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }
    /// Apply an editing key. Returns true if the key was consumed (and maybe changed the text).
    pub fn handle_key(&mut self, ev: &KeyEvent) -> bool {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        let n = self.chars.len();
        match ev.code {
            KeyCode::Backspace if ctrl || alt => self.kill_prev(prev_word_start),
            KeyCode::Char('h') if ctrl => self.kill_prev(prev_word_start),
            KeyCode::Char('w') if ctrl => self.kill_prev(prev_space_word_start),
            KeyCode::Delete if ctrl || alt => self.kill_next_word(),
            KeyCode::Char('d') if alt => self.kill_next_word(),
            KeyCode::Char('u') if ctrl => {
                self.chars.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.chars.truncate(self.cursor),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = n,
            KeyCode::Char('b') if ctrl => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('f') if ctrl => self.cursor = (self.cursor + 1).min(n),
            KeyCode::Char('d') if ctrl => self.delete_char(),
            KeyCode::Left if ctrl || alt => self.cursor = prev_word_start(&self.chars, self.cursor),
            KeyCode::Char('b') if alt => self.cursor = prev_word_start(&self.chars, self.cursor),
            KeyCode::Right if ctrl || alt => self.cursor = next_word_end(&self.chars, self.cursor),
            KeyCode::Char('f') if alt => self.cursor = next_word_end(&self.chars, self.cursor),
            KeyCode::Char(_) if ctrl || alt => return false,
            KeyCode::Char(c) => {
                self.chars.insert(self.cursor, c);
                self.cursor += 1;
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
            }
            KeyCode::Delete => self.delete_char(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(n),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = n,
            _ => return false,
        }
        true
    }
    fn delete_char(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }
    fn kill_prev(&mut self, start: fn(&[char], usize) -> usize) {
        let i = start(&self.chars, self.cursor);
        self.chars.drain(i..self.cursor);
        self.cursor = i;
    }
    fn kill_next_word(&mut self) {
        let j = next_word_end(&self.chars, self.cursor);
        self.chars.drain(self.cursor..j);
    }
}

/// A small multi-line editor: Enter inserts a newline; submitting is left to the caller
/// (alt-enter / ctrl-s by convention). Wrapping happens only when drawing (`wrapped`).
#[derive(Clone, Debug)]
pub struct TextArea {
    lines: Vec<Vec<char>>,
    /// (line, column) in chars.
    row: usize,
    col: usize,
}

impl Default for TextArea {
    fn default() -> Self {
        TextArea {
            lines: vec![vec![]],
            row: 0,
            col: 0,
        }
    }
}

impl TextArea {
    pub fn new(s: &str) -> Self {
        let mut t = TextArea::default();
        t.insert_str(s);
        t
    }
    pub fn value(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
    pub fn is_blank(&self) -> bool {
        self.lines
            .iter()
            .all(|l| l.iter().all(|c| c.is_whitespace()))
    }
    #[cfg(test)]
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }
    fn newline(&mut self) {
        let rest = self.lines[self.row].split_off(self.col);
        self.row += 1;
        self.lines.insert(self.row, rest);
        self.col = 0;
    }
    fn len(&self) -> usize {
        self.lines[self.row].len()
    }
    pub fn insert_str(&mut self, s: &str) {
        let s = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        for c in s.chars() {
            if c == '\n' {
                self.newline();
            } else if !c.is_control() {
                self.lines[self.row].insert(self.col, c);
                self.col += 1;
            }
        }
    }
    /// Apply an editing key. Returns true if consumed.
    pub fn handle_key(&mut self, ev: &KeyEvent) -> bool {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        match ev.code {
            KeyCode::Enter if !alt && !ctrl => self.newline(),
            KeyCode::Backspace if ctrl || alt => self.kill_prev(prev_word_start),
            KeyCode::Char('h') if ctrl => self.kill_prev(prev_word_start),
            KeyCode::Char('w') if ctrl => self.kill_prev(prev_space_word_start),
            KeyCode::Delete if ctrl || alt => self.kill_next_word(),
            KeyCode::Char('d') if alt => self.kill_next_word(),
            KeyCode::Char('u') if ctrl => {
                self.lines[self.row].drain(..self.col);
                self.col = 0;
            }
            KeyCode::Char('k') if ctrl => {
                if self.col < self.len() {
                    self.lines[self.row].truncate(self.col);
                } else {
                    self.delete_char();
                }
            }
            KeyCode::Char('a') if ctrl => self.col = 0,
            KeyCode::Char('e') if ctrl => self.col = self.len(),
            KeyCode::Char('b') if ctrl => self.move_left(),
            KeyCode::Char('f') if ctrl => self.move_right(),
            KeyCode::Char('d') if ctrl => self.delete_char(),
            KeyCode::Left if ctrl || alt => self.word_left(),
            KeyCode::Char('b') if alt => self.word_left(),
            KeyCode::Right if ctrl || alt => self.word_right(),
            KeyCode::Char('f') if alt => self.word_right(),
            KeyCode::Char(_) if ctrl || alt => return false,
            KeyCode::Char(c) => {
                self.lines[self.row].insert(self.col, c);
                self.col += 1;
            }
            KeyCode::Backspace => {
                if self.col > 0 {
                    self.col -= 1;
                    self.lines[self.row].remove(self.col);
                } else {
                    self.join_prev();
                }
            }
            KeyCode::Delete => self.delete_char(),
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Up if self.row > 0 => {
                self.row -= 1;
                self.col = self.col.min(self.len());
            }
            KeyCode::Down if self.row + 1 < self.lines.len() => {
                self.row += 1;
                self.col = self.col.min(self.len());
            }
            KeyCode::Up | KeyCode::Down => {}
            KeyCode::Home if ctrl => {
                self.row = 0;
                self.col = 0;
            }
            KeyCode::End if ctrl => {
                self.row = self.lines.len() - 1;
                self.col = self.len();
            }
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.len(),
            _ => return false,
        }
        true
    }

    /// Join the current line onto the previous one (no-op on the first line).
    fn join_prev(&mut self) {
        if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.len();
            self.lines[self.row].extend(line);
        }
    }
    /// Delete the char under the cursor, or join the next line at end of line.
    fn delete_char(&mut self) {
        if self.col < self.len() {
            self.lines[self.row].remove(self.col);
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].extend(next);
        }
    }
    fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.len();
        }
    }
    fn move_right(&mut self) {
        if self.col < self.len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }
    fn kill_prev(&mut self, start: fn(&[char], usize) -> usize) {
        if self.col == 0 {
            self.join_prev();
            return;
        }
        let i = start(&self.lines[self.row], self.col);
        self.lines[self.row].drain(i..self.col);
        self.col = i;
    }
    fn kill_next_word(&mut self) {
        if self.col >= self.len() {
            self.delete_char();
            return;
        }
        let j = next_word_end(&self.lines[self.row], self.col);
        self.lines[self.row].drain(self.col..j);
    }
    fn word_left(&mut self) {
        if self.col == 0 {
            self.move_left();
        } else {
            self.col = prev_word_start(&self.lines[self.row], self.col);
        }
    }
    fn word_right(&mut self) {
        if self.col >= self.len() {
            self.move_right();
        } else {
            self.col = next_word_end(&self.lines[self.row], self.col);
        }
    }

    /// Soft-wrap to `width` columns: the visual lines and the cursor's (visual row, column).
    pub fn wrapped(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(1);
        let mut out: Vec<String> = vec![];
        let mut cursor = (0, 0);
        for (r, line) in self.lines.iter().enumerate() {
            let first = out.len();
            if line.is_empty() {
                out.push(String::new());
            } else {
                out.extend(line.chunks(width).map(|c| c.iter().collect::<String>()));
            }
            if r == self.row {
                let vr = first + self.col / width;
                if vr >= out.len() {
                    // Cursor right after a full-width line: on a fresh row.
                    out.push(String::new());
                }
                cursor = (vr, self.col % width);
            }
        }
        (out, cursor)
    }
}

/// Indices of `items` matching `query`, best match first. Empty query keeps the original order.
pub fn fuzzy_filter<S: AsRef<str>>(query: &str, items: &[S]) -> Vec<usize> {
    if query.trim().is_empty() {
        return (0..items.len()).collect();
    }
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
    let mut buf = Vec::new();
    let mut scored: Vec<(usize, u32)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            pattern
                .score(Utf32Str::new(s.as_ref(), &mut buf), &mut matcher)
                .map(|sc| (i, sc))
        })
        .collect();
    // Stable sort keeps original order among equal scores.
    scored.sort_by_key(|&(_, sc)| std::cmp::Reverse(sc));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// A fuzzy-filterable list with a query line.
#[derive(Clone, Debug)]
pub struct Picker<T> {
    pub title: String,
    pub items: Vec<(String, T)>,
    pub query: TextInput,
    pub filtered: Vec<usize>,
    pub cursor: usize,
}

pub enum PickerOutcome<T> {
    Chosen(T),
    Cancel,
    Continue,
}

impl<T: Clone> Picker<T> {
    pub fn new(title: impl Into<String>, items: Vec<(String, T)>) -> Self {
        let filtered = (0..items.len()).collect();
        Picker {
            title: title.into(),
            items,
            query: TextInput::default(),
            filtered,
            cursor: 0,
        }
    }

    pub fn with_cursor_on(mut self, pred: impl Fn(&T) -> bool) -> Self {
        if let Some(pos) = self.filtered.iter().position(|&i| pred(&self.items[i].1)) {
            self.cursor = pos;
        }
        self
    }

    fn refilter(&mut self) {
        let labels: Vec<&str> = self.items.iter().map(|(l, _)| l.as_str()).collect();
        self.filtered = fuzzy_filter(&self.query.value(), &labels);
        self.cursor = 0;
    }

    pub fn paste(&mut self, s: &str) {
        self.query.insert_str(s);
        self.refilter();
    }

    pub fn selected(&self) -> Option<&T> {
        self.filtered.get(self.cursor).map(|&i| &self.items[i].1)
    }

    pub fn handle_key(&mut self, ev: &KeyEvent) -> PickerOutcome<T> {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.filtered.len();
        match ev.code {
            KeyCode::Esc => return PickerOutcome::Cancel,
            KeyCode::Enter => {
                return match self.selected() {
                    Some(t) => PickerOutcome::Chosen(t.clone()),
                    None => PickerOutcome::Continue,
                };
            }
            KeyCode::Down | KeyCode::Tab => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + 1) % n }
            }
            KeyCode::Char('n' | 'j') if ctrl => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + 1) % n }
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + n - 1) % n }
            }
            KeyCode::Char('p' | 'k') if ctrl => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + n - 1) % n }
            }
            _ => {
                let before = self.query.value();
                if self.query.handle_key(ev) && self.query.value() != before {
                    self.refilter();
                }
            }
        }
        PickerOutcome::Continue
    }
}

/// Branch input for a new worktree: a text field over a fuzzy-filtered list of existing
/// branches. Row 0 is "the typed name" (or `default` if nothing is typed); rows 1.. are the
/// branches matching the typed text.
#[derive(Clone, Debug, Default)]
pub struct BranchChooser {
    pub input: TextInput,
    pub default: String,
    pub branches: Vec<Branch>,
    pub filtered: Vec<usize>,
    pub cursor: usize,
}

impl BranchChooser {
    pub fn new(default: impl Into<String>, branches: Vec<Branch>) -> Self {
        let filtered = (0..branches.len()).collect();
        BranchChooser {
            input: TextInput::default(),
            default: default.into(),
            branches,
            filtered,
            cursor: 0,
        }
    }

    /// The name on row 0: what was typed, or the default.
    pub fn typed(&self) -> String {
        let v = self.input.value().trim().to_string();
        if v.is_empty() {
            self.default.clone()
        } else {
            v
        }
    }

    /// The branch under the cursor.
    pub fn selected(&self) -> Branch {
        match self
            .cursor
            .checked_sub(1)
            .and_then(|k| self.filtered.get(k))
        {
            Some(&i) => self.branches[i].clone(),
            None => {
                let name = self.typed();
                self.branches
                    .iter()
                    .find(|b| b.name == name)
                    .cloned()
                    .unwrap_or_else(|| Branch::local(name))
            }
        }
    }

    /// Whether the selection is a branch that already exists (locally or on a remote).
    pub fn selected_exists(&self) -> bool {
        let sel = self.selected();
        self.branches.iter().any(|b| b.name == sel.name)
    }

    fn refilter(&mut self) {
        let names: Vec<&str> = self.branches.iter().map(|b| b.name.as_str()).collect();
        self.filtered = fuzzy_filter(&self.input.value(), &names);
        self.cursor = 0;
    }

    pub fn paste(&mut self, s: &str) {
        self.input.insert_str(s);
        self.refilter();
    }

    /// Movement and editing keys. Enter and Esc are left to the caller.
    pub fn handle_key(&mut self, ev: &KeyEvent) {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.filtered.len() + 1;
        match ev.code {
            KeyCode::Down | KeyCode::Tab => self.cursor = (self.cursor + 1) % n,
            KeyCode::Char('n' | 'j') if ctrl => self.cursor = (self.cursor + 1) % n,
            KeyCode::Up | KeyCode::BackTab => self.cursor = (self.cursor + n - 1) % n,
            KeyCode::Char('p' | 'k') if ctrl => self.cursor = (self.cursor + n - 1) % n,
            _ => {
                let before = self.input.value();
                if self.input.handle_key(ev) && self.input.value() != before {
                    self.refilter();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(c, m)
    }

    #[test]
    fn text_input_editing() {
        let mut t = TextInput::new("hello big world");
        t.handle_key(&key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(t.value(), "hello big ");
        t.handle_key(&key(KeyCode::Left, KeyModifiers::NONE));
        t.handle_key(&key(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(t.value(), "hello big! ");
        t.handle_key(&key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(t.value(), "hello big ");
        t.handle_key(&key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(t.value(), " ");
        assert_eq!(t.cursor(), 0);
    }

    #[test]
    fn text_area_editing_and_wrap() {
        let k = |c| key(c, KeyModifiers::NONE);
        let mut t = TextArea::new("ab\ncd");
        assert_eq!(t.cursor(), (1, 2));
        t.handle_key(&k(KeyCode::Home));
        t.handle_key(&k(KeyCode::Backspace)); // joins with the previous line
        assert_eq!(t.value(), "abcd");
        assert_eq!(t.cursor(), (0, 2));
        t.handle_key(&k(KeyCode::Enter));
        t.handle_key(&k(KeyCode::Char('x')));
        assert_eq!(t.value(), "ab\nxcd");
        // Alt-enter / ctrl-s are left to the caller (submit).
        assert!(!t.handle_key(&key(KeyCode::Enter, KeyModifiers::ALT)));
        assert!(!t.handle_key(&key(KeyCode::Char('s'), KeyModifiers::CONTROL)));
        t.handle_key(&k(KeyCode::Up));
        assert_eq!(t.cursor(), (0, 1));
        let w = TextArea::new("abcdef");
        let (lines, cur) = w.wrapped(3);
        assert_eq!(lines, vec!["abc", "def", ""]);
        assert_eq!(cur, (2, 0));
        assert!(TextArea::new(" \n ").is_blank());
    }

    fn ctrl(c: KeyCode) -> KeyEvent {
        key(c, KeyModifiers::CONTROL)
    }
    fn alt(c: KeyCode) -> KeyEvent {
        key(c, KeyModifiers::ALT)
    }

    #[test]
    fn delete_prev_word_variants() {
        for ev in [
            ctrl(KeyCode::Backspace),
            alt(KeyCode::Backspace),
            ctrl(KeyCode::Char('h')),
        ] {
            let mut t = TextInput::new("foo.bar baz  ");
            assert!(t.handle_key(&ev));
            assert_eq!(t.value(), "foo.bar ");
            t.handle_key(&ev);
            assert_eq!(t.value(), "foo.");
            t.handle_key(&ev);
            assert_eq!(t.value(), "");
            t.handle_key(&ev); // no-op at start
            let mut t = TextInput::new("hello world");
            t.handle_key(&ev);
            assert_eq!(t.value(), "hello ");
            let mut a = TextArea::new("foo.bar baz  ");
            a.handle_key(&ev);
            assert_eq!(a.value(), "foo.bar ");
        }
        // Plain Ctrl+W is whitespace-delimited.
        let mut t = TextInput::new("foo.bar baz  ");
        t.handle_key(&ctrl(KeyCode::Char('w')));
        assert_eq!(t.value(), "foo.bar ");
        t.handle_key(&ctrl(KeyCode::Char('w')));
        assert_eq!(t.value(), "");
    }

    #[test]
    fn delete_next_word_and_kill_line() {
        for ev in [
            ctrl(KeyCode::Delete),
            alt(KeyCode::Delete),
            alt(KeyCode::Char('d')),
        ] {
            let mut t = TextInput::new("foo.bar baz");
            t.handle_key(&ctrl(KeyCode::Char('a')));
            t.handle_key(&ev);
            assert_eq!(t.value(), ".bar baz");
            t.handle_key(&ev);
            assert_eq!(t.value(), " baz");
            assert_eq!(t.cursor(), 0);
        }
        let mut t = TextInput::new("hello world");
        t.handle_key(&key(KeyCode::Left, KeyModifiers::NONE));
        t.handle_key(&ctrl(KeyCode::Char('b')));
        t.handle_key(&ctrl(KeyCode::Char('k')));
        assert_eq!(t.value(), "hello wor");
        t.handle_key(&ctrl(KeyCode::Char('f')));
        assert_eq!(t.cursor(), 9);
        t.handle_key(&ctrl(KeyCode::Char('a')));
        t.handle_key(&ctrl(KeyCode::Char('d')));
        assert_eq!(t.value(), "ello wor");
        assert!(!t.handle_key(&alt(KeyCode::Char('x'))));
        assert_eq!(t.value(), "ello wor");
    }

    #[test]
    fn word_movement() {
        let mut t = TextInput::new("foo.bar baz");
        for (ev, pos) in [
            (ctrl(KeyCode::Left), 8),
            (alt(KeyCode::Left), 4),
            (alt(KeyCode::Char('b')), 0),
            (ctrl(KeyCode::Right), 3),
            (alt(KeyCode::Right), 7),
            (alt(KeyCode::Char('f')), 11),
            (ctrl(KeyCode::Right), 11),
        ] {
            t.handle_key(&ev);
            assert_eq!(t.cursor(), pos);
        }
    }

    #[test]
    fn text_area_word_editing_across_lines() {
        let mut t = TextArea::new("ab cd\nef gh");
        t.handle_key(&ctrl(KeyCode::Char('a')));
        t.handle_key(&ctrl(KeyCode::Backspace)); // joins at col 0
        assert_eq!(t.value(), "ab cdef gh");
        assert_eq!(t.cursor(), (0, 5));
        t.handle_key(&ctrl(KeyCode::Char('k')));
        assert_eq!(t.value(), "ab cd");
        let mut t = TextArea::new("ab\ncd\nef");
        t.handle_key(&ctrl(KeyCode::Home));
        t.handle_key(&ctrl(KeyCode::Char('e')));
        t.handle_key(&ctrl(KeyCode::Char('k'))); // at end of line: joins next
        assert_eq!(t.value(), "abcd\nef");
        t.handle_key(&ctrl(KeyCode::Char('d')));
        assert_eq!(t.value(), "abd\nef");
        let mut t = TextArea::new("ab\ncd");
        t.handle_key(&ctrl(KeyCode::Home));
        t.handle_key(&ctrl(KeyCode::Char('e')));
        t.handle_key(&alt(KeyCode::Delete)); // end of line: joins next
        assert_eq!(t.value(), "abcd");
        // Word jumps cross lines.
        let mut t = TextArea::new("ab\ncd ef");
        t.handle_key(&ctrl(KeyCode::Home));
        t.handle_key(&ctrl(KeyCode::Right));
        assert_eq!(t.cursor(), (0, 2));
        t.handle_key(&ctrl(KeyCode::Right));
        assert_eq!(t.cursor(), (1, 0));
        t.handle_key(&ctrl(KeyCode::Right));
        assert_eq!(t.cursor(), (1, 2));
        t.handle_key(&ctrl(KeyCode::Left));
        assert_eq!(t.cursor(), (1, 0));
        t.handle_key(&alt(KeyCode::Char('b')));
        assert_eq!(t.cursor(), (0, 2));
        t.handle_key(&ctrl(KeyCode::End));
        assert_eq!(t.cursor(), (1, 5));
        t.handle_key(&ctrl(KeyCode::Home));
        assert_eq!(t.cursor(), (0, 0));
        // Shift+Backspace behaves like Backspace.
        let mut t = TextArea::new("abc");
        t.handle_key(&key(KeyCode::Backspace, KeyModifiers::SHIFT));
        assert_eq!(t.value(), "ab");
        assert!(!t.handle_key(&alt(KeyCode::Char('x'))));
    }

    #[test]
    fn fuzzy() {
        let items = [
            "shop / fix login",
            "api / add metrics",
            "shop / refactor ui",
        ];
        assert_eq!(fuzzy_filter("", &items), vec![0, 1, 2]);
        let r = fuzzy_filter("shpui", &items);
        assert_eq!(r, vec![2]);
        let r = fuzzy_filter("metrics", &items);
        assert_eq!(r, vec![1]);
        assert!(fuzzy_filter("zzzz", &items).is_empty());
    }

    #[test]
    fn picker_filters_and_chooses() {
        let mut p = Picker::new("t", vec![("alpha".into(), 1), ("beta".into(), 2)]);
        p.handle_key(&key(KeyCode::Char('b'), KeyModifiers::NONE));
        assert!(matches!(
            p.handle_key(&key(KeyCode::Enter, KeyModifiers::NONE)),
            PickerOutcome::Chosen(2)
        ));
        assert!(matches!(
            p.handle_key(&key(KeyCode::Esc, KeyModifiers::NONE)),
            PickerOutcome::Cancel
        ));
    }

    #[test]
    fn branch_chooser() {
        let b = |name: &str, remote| {
            if remote {
                Branch::remote(name)
            } else {
                Branch::local(name)
            }
        };
        let mut c = BranchChooser::new(
            "mimir/task",
            vec![
                b("feature/login", false),
                b("old-spike", false),
                b("origin/their-work", true),
            ],
        );
        // Nothing typed: row 0 is the default new branch.
        assert_eq!(c.selected(), b("mimir/task", false));
        assert!(!c.selected_exists());
        // Move into the list.
        c.handle_key(&key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(c.selected(), b("feature/login", false));
        assert!(c.selected_exists());
        // Typing filters and goes back to row 0 (the typed name).
        for ch in "work".chars() {
            c.handle_key(&key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(c.selected(), b("work", false));
        c.handle_key(&key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(c.selected(), b("origin/their-work", true));
        // Wraps around back to the typed row.
        c.handle_key(&key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(c.selected(), b("work", false));
        // Typing an existing name exactly counts as picking it.
        c.input.set("old-spike");
        assert!(c.selected_exists());
    }
}
