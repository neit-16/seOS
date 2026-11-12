//! The shell's pure logic, host-tested: splitting a command line into arguments,
//! decoding keys from terminal bytes (ANSI/VT100 escape sequences), editing a line with history,
//! and completing command names. Never panics on any input.
#![no_std]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

mod parse;
pub use parse::{Command, ParseError, Pipeline, Then, parse, split_list};

#[derive(Debug, PartialEq, Eq)]
pub enum SplitError {
    UnterminatedQuote,
}

/// Splits on whitespace; `"..."` and `'...'` group words, `\\` escapes the next character.
pub fn split(line: &str) -> Result<Vec<String>, SplitError> {
    let mut args = Vec::new();
    let (mut cur, mut in_word, mut quote) = (String::new(), false, None);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (q, '\\') if q != Some('\'') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    args.push(core::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (_, c) => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err(SplitError::UnterminatedQuote);
    }
    if in_word {
        args.push(cur);
    }
    Ok(args)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    Tab,
    /// Ctrl+C.
    Interrupt,
    /// Ctrl+D.
    Eof,
    /// Ctrl+L.
    Clear,
    PageUp,
    PageDown,
    /// Another Ctrl+letter (`'s'` for Ctrl+S).
    Ctrl(char),
}

#[derive(Default)]
enum State {
    #[default]
    Normal,
    Esc,
    /// `ESC [`, with the numeric parameter so far.
    Csi(u16),
    /// `ESC O`.
    Ss3,
    /// Inside a UTF-8 sequence: bytes still expected, and the value so far.
    Utf8(u8, u32),
}

/// Turns terminal bytes into keys. Unknown or malformed sequences are dropped.
#[derive(Default)]
pub struct Decoder {
    state: State,
}

impl Decoder {
    pub fn feed(&mut self, b: u8) -> Option<Key> {
        let state = core::mem::take(&mut self.state);
        match (state, b) {
            (State::Normal, 0x1b) => self.state = State::Esc,
            (State::Normal, b'\r' | b'\n') => return Some(Key::Enter),
            (State::Normal, 0x7f | 0x08) => return Some(Key::Backspace),
            (State::Normal, b'\t') => return Some(Key::Tab),
            (State::Normal, 0x03) => return Some(Key::Interrupt),
            (State::Normal, 0x04) => return Some(Key::Eof),
            (State::Normal, 0x0c) => return Some(Key::Clear),
            (State::Normal, 0x01) => return Some(Key::Home),
            (State::Normal, 0x05) => return Some(Key::End),
            (State::Normal, 0x20..=0x7e) => return Some(Key::Char(b as char)),
            (State::Normal, 0x01..=0x1a) => return Some(Key::Ctrl((b'a' + b - 1) as char)),
            (State::Normal, 0xc2..=0xdf) => self.state = State::Utf8(1, (b & 0x1f) as u32),
            (State::Normal, 0xe0..=0xef) => self.state = State::Utf8(2, (b & 0x0f) as u32),
            (State::Normal, 0xf0..=0xf4) => self.state = State::Utf8(3, (b & 0x07) as u32),
            (State::Normal, _) => {} // other control bytes, stray UTF-8 bytes: ignored
            (State::Utf8(need, acc), 0x80..=0xbf) => {
                let acc = acc << 6 | (b & 0x3f) as u32;
                if need > 1 {
                    self.state = State::Utf8(need - 1, acc);
                } else {
                    // Overlong forms and surrogates come out as None and are dropped.
                    return char::from_u32(acc)
                        .filter(|&c| c >= '\u{80}')
                        .map(Key::Char);
                }
            }
            (State::Utf8(..), _) => return self.feed(b), // broken sequence: start over
            (State::Esc, b'[') => self.state = State::Csi(0),
            (State::Esc, b'O') => self.state = State::Ss3,
            (State::Esc, _) => {}
            (State::Csi(n), b'0'..=b'9') => {
                self.state = State::Csi(n.saturating_mul(10).saturating_add((b - b'0') as u16))
            }
            (State::Csi(n), b'~') => {
                return match n {
                    1 | 7 => Some(Key::Home),
                    4 | 8 => Some(Key::End),
                    3 => Some(Key::Delete),
                    5 => Some(Key::PageUp),
                    6 => Some(Key::PageDown),
                    _ => None,
                };
            }
            (State::Csi(_) | State::Ss3, b) => {
                return match b {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    // Parameters and intermediates: keep reading until the final byte.
                    0x20..=0x3f => {
                        self.state = State::Csi(u16::MAX);
                        None
                    }
                    _ => None,
                };
            }
        }
        None
    }
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Enter: the finished line.
    Submit(String),
    Interrupt,
    Eof,
    /// Tab: the caller completes the word at the cursor.
    Complete,
    /// Ctrl+L.
    Clear,
}

/// One editable line plus history. Every change appends the terminal bytes that redraw the line
/// to `out`.
pub struct Editor {
    prompt: String,
    line: Vec<char>,
    cursor: usize,
    max: usize,
    history: VecDeque<String>,
    max_history: usize,
    /// Position while browsing history, and the line typed before browsing.
    browsing: Option<(usize, String)>,
}

impl Editor {
    pub fn new(prompt: &str, max: usize, max_history: usize) -> Editor {
        Editor {
            prompt: prompt.into(),
            line: Vec::new(),
            cursor: 0,
            max,
            history: VecDeque::new(),
            max_history,
            browsing: None,
        }
    }

    pub fn line(&self) -> String {
        self.line.iter().collect()
    }

    /// The word before the cursor (for completion), and whether it is the command (first word).
    pub fn word(&self) -> (String, bool) {
        let before: String = self.line[..self.cursor].iter().collect();
        let start = before.rfind(' ').map_or(0, |i| i + 1);
        let first = before[..start].trim().is_empty();
        (before[start..].into(), first)
    }

    pub fn history(&self) -> impl Iterator<Item = &str> {
        self.history.iter().map(String::as_str)
    }

    pub fn set_prompt(&mut self, prompt: &str) {
        self.prompt = prompt.into();
    }

    /// Starts a fresh line: prints the prompt.
    pub fn prompt(&mut self, out: &mut Vec<u8>) {
        self.line.clear();
        self.cursor = 0;
        self.browsing = None;
        out.extend_from_slice(self.prompt.as_bytes());
    }

    /// Inserts `text` at the cursor (completion).
    pub fn insert(&mut self, text: &str, out: &mut Vec<u8>) {
        for c in text.chars() {
            if self.line.len() < self.max {
                self.line.insert(self.cursor, c);
                self.cursor += 1;
            }
        }
        self.redraw(out);
    }

    pub fn key(&mut self, key: Key, out: &mut Vec<u8>) -> Action {
        match key {
            Key::Char(c) => {
                if self.line.len() < self.max {
                    self.line.insert(self.cursor, c);
                    self.cursor += 1;
                    if self.cursor == self.line.len() {
                        // Typing at the end (the usual case): echo just the character.
                        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    } else {
                        self.redraw(out);
                    }
                } else {
                    out.push(0x07); // bell: line full
                }
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.line.remove(self.cursor);
                self.redraw(out);
            }
            Key::Delete if self.cursor < self.line.len() => {
                self.line.remove(self.cursor);
                self.redraw(out);
            }
            Key::Left if self.cursor > 0 => {
                self.cursor -= 1;
                self.redraw(out);
            }
            Key::Right if self.cursor < self.line.len() => {
                self.cursor += 1;
                self.redraw(out);
            }
            Key::Home => {
                self.cursor = 0;
                self.redraw(out);
            }
            Key::End => {
                self.cursor = self.line.len();
                self.redraw(out);
            }
            Key::Up => self.browse(true, out),
            Key::Down => self.browse(false, out),
            Key::Enter => {
                out.extend_from_slice(b"\n");
                let line = self.line();
                let text = line.trim();
                if !text.is_empty() && self.history.back().map(String::as_str) != Some(text) {
                    if self.history.len() == self.max_history {
                        self.history.pop_front();
                    }
                    self.history.push_back(text.into());
                }
                (self.cursor, self.browsing) = (0, None);
                self.line.clear();
                return Action::Submit(line);
            }
            Key::Tab => return Action::Complete,
            Key::Interrupt => {
                out.extend_from_slice(b"^C\n");
                return Action::Interrupt;
            }
            Key::Eof if self.line.is_empty() => return Action::Eof,
            Key::Clear => return Action::Clear,
            _ => {}
        }
        Action::None
    }

    fn browse(&mut self, older: bool, out: &mut Vec<u8>) {
        if self.history.is_empty() {
            return;
        }
        let pos = match (&self.browsing, older) {
            (None, true) => {
                self.browsing = Some((self.history.len(), self.line()));
                self.history.len() - 1
            }
            (None, false) => return,
            (Some((p, _)), true) => p.saturating_sub(1),
            (Some((p, _)), false) => p + 1,
        };
        let text = if pos >= self.history.len() {
            self.browsing.take().map(|(_, t)| t).unwrap_or_default()
        } else {
            if let Some((p, _)) = &mut self.browsing {
                *p = pos;
            }
            self.history[pos].clone()
        };
        self.line = text.chars().take(self.max).collect();
        self.cursor = self.line.len();
        self.redraw(out);
    }

    /// Back to column 0, prompt, the line, erase to the end, then the cursor in place.
    fn redraw(&self, out: &mut Vec<u8>) {
        let mut s = String::new();
        let back = self.line.len() - self.cursor;
        let line: String = self.line.iter().collect();
        let _ = write!(s, "\r{}{}\x1b[K", self.prompt, line);
        if back > 0 {
            let _ = write!(s, "\x1b[{back}D");
        }
        out.extend_from_slice(s.as_bytes());
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Completion<'a> {
    None,
    /// The text to add to the word.
    One(String),
    /// Several candidates; `common` is what they share beyond the word.
    Many(Vec<&'a str>, String),
}

pub fn complete<'a>(word: &str, candidates: impl Iterator<Item = &'a str>) -> Completion<'a> {
    let mut matches: Vec<&str> = candidates.filter(|c| c.starts_with(word)).collect();
    matches.sort_unstable();
    matches.dedup();
    match matches.as_slice() {
        [] => Completion::None,
        [one] => {
            let mut rest = String::from(&one[word.len()..]);
            rest.push(' ');
            Completion::One(rest)
        }
        many => {
            let first = many[0];
            let common = (word.len()..=first.len())
                .rev()
                .find(|&n| {
                    many.iter()
                        .all(|m| m.as_bytes().get(..n) == first.as_bytes().get(..n))
                })
                .unwrap_or(word.len());
            let extra = String::from(&first[word.len()..common]);
            Completion::Many(matches, extra)
        }
    }
}

/// `path` taken relative to `cwd` (absolute), with `.`, `..` and repeated `/` resolved: always
/// an absolute path; `..` at the root stays at the root.
pub fn absolute(cwd: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let start = if path.starts_with('/') { "" } else { cwd };
    for part in start.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let mut out = String::new();
    for p in &parts {
        out.push('/');
        out.push_str(p);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| String::from(*x)).collect()
    }

    #[test]
    fn splits_words_and_quotes() {
        assert_eq!(split("  counter   5 ").unwrap(), s(&["counter", "5"]));
        assert_eq!(
            split(r#"echo "a b" 'c d' e\ f"#).unwrap(),
            s(&["echo", "a b", "c d", "e f"])
        );
        assert_eq!(split(r#"x "" y"#).unwrap(), s(&["x", "", "y"]));
        assert_eq!(split(r#"'no \escape'"#).unwrap(), s(&["no \\escape"]));
        assert_eq!(split("").unwrap(), Vec::<String>::new());
        assert_eq!(split(r#"echo "open"#), Err(SplitError::UnterminatedQuote));
    }

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut d = Decoder::default();
        bytes.iter().filter_map(|&b| d.feed(b)).collect()
    }

    #[test]
    fn decodes_utf8_and_ctrl() {
        let mut d = Decoder::default();
        let keys: Vec<Key> = "ch\u{e0}o \u{e9}"
            .bytes()
            .chain([0x13, 0x11, 0xff, b'x'])
            .filter_map(|b| d.feed(b))
            .collect();
        assert_eq!(
            keys,
            [
                Key::Char('c'),
                Key::Char('h'),
                Key::Char('\u{e0}'),
                Key::Char('o'),
                Key::Char(' '),
                Key::Char('\u{e9}'),
                Key::Ctrl('s'),
                Key::Ctrl('q'),
                Key::Char('x'),
            ]
        );
        // A broken sequence is dropped, the next key still comes through.
        let keys: Vec<Key> = [0xe1, b'a'].iter().filter_map(|&b| d.feed(b)).collect();
        assert_eq!(keys, [Key::Char('a')]);
        let mut ed = Editor::new("> ", 10, 5);
        let mut out = Vec::new();
        ed.key(Key::Char('\u{e0}'), &mut out);
        assert_eq!(out, "\u{e0}".as_bytes());
    }

    #[test]
    fn decodes_vt100_keys() {
        assert_eq!(
            keys(b"a\x1b[A\x1b[B\x1b[C\x1b[D"),
            vec![Key::Char('a'), Key::Up, Key::Down, Key::Right, Key::Left]
        );
        assert_eq!(
            keys(b"\x1b[H\x1b[F\x1bOH\x1bOF\x1b[1~\x1b[4~\x1b[3~"),
            vec![
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Delete
            ]
        );
        assert_eq!(
            keys(b"\x7f\t\r\x03\x04"),
            vec![
                Key::Backspace,
                Key::Tab,
                Key::Enter,
                Key::Interrupt,
                Key::Eof
            ]
        );
        // Unknown sequences (back-tab, bracketed paste, ESC Z) vanish; UTF-8 is a character.
        assert_eq!(
            keys(b"\x1b[1;5Z\x1b[200~x\xc3\xa9\x1bZy"),
            vec![Key::Char('x'), Key::Char('\u{e9}'), Key::Char('y')]
        );
        // Modified arrows still move (Ctrl+Right is Right).
        assert_eq!(keys(b"\x1b[1;5C"), vec![Key::Right]);
    }

    fn type_into(ed: &mut Editor, bytes: &[u8]) -> Vec<Action> {
        let mut d = Decoder::default();
        let mut out = Vec::new();
        bytes
            .iter()
            .filter_map(|&b| d.feed(b))
            .map(|k| ed.key(k, &mut out))
            .filter(|a| *a != Action::None)
            .collect()
    }

    #[test]
    fn edits_the_line() {
        let mut ed = Editor::new("> ", 64, 100);
        // Type "helo", left once, insert "l", Home, Delete "h", insert "H".
        let acts = type_into(&mut ed, b"helo\x1b[Dl\x1b[H\x1b[3~H\r");
        assert_eq!(acts, vec![Action::Submit("Hello".into())]);
    }

    #[test]
    fn browses_history() {
        let mut ed = Editor::new("> ", 64, 2);
        type_into(&mut ed, b"one\rtwo\rthree\r");
        assert_eq!(ed.history().collect::<Vec<_>>(), vec!["two", "three"]); // capped at 2
        let mut out = Vec::new();
        ed.prompt(&mut out);
        let acts = type_into(&mut ed, b"x\x1b[A\x1b[A\x1b[A\x1b[B\r");
        assert_eq!(acts, vec![Action::Submit("three".into())]);
        ed.prompt(&mut out);
        let acts = type_into(&mut ed, b"typed\x1b[A\x1b[B\r");
        assert_eq!(acts, vec![Action::Submit("typed".into())]);
    }

    #[test]
    fn garbage_never_panics_and_line_is_bounded() {
        let mut ed = Editor::new("> ", 1024, 100);
        let mut x: u32 = 1;
        let junk: Vec<u8> = (0..10_240)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if x.is_multiple_of(50) { b'\r' } else { x as u8 }
            })
            .collect();
        let _ = type_into(&mut ed, &junk);
        assert!(ed.line().chars().count() <= 1024);
        let long = alloc::vec![b'a'; 10_240];
        let _ = type_into(&mut ed, &long);
        assert_eq!(ed.line().chars().count(), 1024);
    }

    #[test]
    fn absolute_paths() {
        assert_eq!(absolute("/", "docs"), "/docs");
        assert_eq!(absolute("/docs", "note.txt"), "/docs/note.txt");
        assert_eq!(absolute("/docs", ".."), "/");
        assert_eq!(absolute("/docs", "../../.."), "/");
        assert_eq!(absolute("/a/b", "./c//d/../e"), "/a/b/c/e");
        assert_eq!(absolute("/a", "/tmp/x/"), "/tmp/x");
        assert_eq!(absolute("/", ""), "/");
    }

    #[test]
    fn completes_commands() {
        let cmds = ["help", "history", "hello", "kill"];
        assert_eq!(
            complete("ki", cmds.into_iter()),
            Completion::One("ll ".into())
        );
        assert_eq!(
            complete("h", cmds.into_iter()),
            Completion::Many(vec!["hello", "help", "history"], "".into())
        );
        assert_eq!(
            complete("he", cmds.into_iter()),
            Completion::Many(vec!["hello", "help"], "l".into())
        );
        assert_eq!(complete("z", cmds.into_iter()), Completion::None);
    }
}
