//! `ListView` and the file dialog built on it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::{
    Canvas, Input, Key, LINE, Rect, Size, TextInput, button, column, row, scroll_bar, theme,
};

/// A list of rows: one selected, scrolling; a double click or Enter activates a row.
#[derive(Clone, Debug, Default)]
pub struct ListView {
    pub selected: usize,
    pub top: usize,
    last_click: Option<(usize, u64)>,
}

impl ListView {
    /// Draws `items` in `r`; the row this event activated.
    pub fn show(
        &mut self,
        c: &mut Canvas,
        i: &Input,
        r: Rect,
        items: &[String],
        focused: bool,
    ) -> Option<usize> {
        let n = items.len();
        let rows = (r.h / LINE).max(1) as usize;
        let mut activated = None;
        if focused && n > 0 {
            match i.key {
                Some(Key::Up) => self.selected = self.selected.saturating_sub(1),
                Some(Key::Down) => self.selected = (self.selected + 1).min(n - 1),
                Some(Key::Home) => self.selected = 0,
                Some(Key::End) => self.selected = n - 1,
                Some(Key::PageUp) => self.selected = self.selected.saturating_sub(rows),
                Some(Key::PageDown) => self.selected = (self.selected + rows).min(n - 1),
                Some(Key::Enter) => activated = Some(self.selected),
                _ => {}
            }
        }
        let body = Rect::new(r.x, r.y, r.w - 12, r.h);
        if i.clicked(body) {
            let k = self.top + ((i.y - r.y) / LINE) as usize;
            if k < n {
                // Two clicks on one row within 400 ms: open it.
                if self
                    .last_click
                    .is_some_and(|(row, t)| row == k && i.now_ms.saturating_sub(t) < 400)
                {
                    activated = Some(k);
                    self.last_click = None;
                } else {
                    self.last_click = Some((k, i.now_ms));
                }
                self.selected = k;
            }
        }
        if i.wheel != 0 && r.contains(i.x, i.y) {
            let step = 3 * i.wheel.unsigned_abs() as usize;
            self.top = if i.wheel > 0 {
                self.top.saturating_sub(step)
            } else {
                self.top + step
            };
        } else if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + rows {
            self.top = self.selected + 1 - rows;
        }
        self.top = self.top.min(n.saturating_sub(rows));
        self.selected = self.selected.min(n.saturating_sub(1));
        c.fill(r, theme::FIELD);
        c.frame(
            body,
            if focused {
                theme::ACCENT
            } else {
                theme::BORDER
            },
        );
        c.clip(body.inset(1));
        for (k, item) in items.iter().enumerate().skip(self.top).take(rows) {
            let y = r.y + (k - self.top) as i32 * LINE;
            let line = Rect::new(body.x + 1, y + 1, body.w - 2, LINE - 1);
            let fg = if k == self.selected {
                c.fill(
                    line,
                    if focused {
                        theme::ACCENT
                    } else {
                        theme::SELECTION
                    },
                );
                if focused {
                    theme::ON_ACCENT
                } else {
                    theme::TEXT
                }
            } else {
                theme::TEXT
            };
            c.text_in(Rect::new(line.x + 8, line.y, line.w - 8, line.h), item, fg);
        }
        c.unclip();
        scroll_bar(
            c,
            Rect::new(r.x + r.w - 12, r.y, 12, r.h),
            n,
            rows,
            self.top,
        );
        activated
    }
}

/// What the file dialog wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDialogResult {
    /// The program lists `dir` (`FileDialog::list`) and shows the dialog again.
    Enter(String),
    /// The chosen file's path.
    Chosen(String),
    Cancel,
}

/// Open / save a file: the directory's entries, a name field, OK / Cancel. The program lists
/// directories itself (this crate has no file system).
pub struct FileDialog {
    pub title: String,
    pub dir: String,
    /// Names, directories ending in '/'.
    pub entries: Vec<String>,
    pub list: ListView,
    pub name: TextInput,
    name_focused: bool,
}

/// `dir` joined with `name`.
pub fn join(dir: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.into();
    }
    match dir {
        "/" => format!("/{name}"),
        d => format!("{d}/{name}"),
    }
}

/// The directory above `dir`.
pub fn parent(dir: &str) -> String {
    match dir.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.into(),
    }
}

impl FileDialog {
    pub fn new(title: &str, dir: &str, name: &str) -> FileDialog {
        FileDialog {
            title: title.into(),
            dir: dir.into(),
            entries: Vec::new(),
            list: ListView::default(),
            name: TextInput::new(name),
            name_focused: true,
        }
    }

    /// The entries of `dir` (directories ending in '/'), sorted by the program or not.
    pub fn list(&mut self, dir: &str, entries: Vec<String>) {
        self.dir = dir.into();
        self.entries = entries;
        self.list = ListView::default();
    }

    pub fn show(&mut self, c: &mut Canvas, i: &Input) -> Option<FileDialogResult> {
        let (w, h) = ((c.w - 40).min(560), (c.h - 40).min(420));
        let r = Rect::new((c.w - w) / 2, (c.h - h) / 2, w, h);
        c.fill(r, theme::WINDOW);
        c.frame(r, theme::ACCENT);
        let parts = column(
            r.inset(12),
            8,
            &[
                Size::Px(20),
                Size::Px(20),
                Size::Fill,
                Size::Px(LINE),
                Size::Px(30),
            ],
        );
        c.text_in(parts[0], &self.title, theme::ACCENT);
        c.text_in(parts[1], &self.dir, theme::MUTED);
        if i.key == Some(Key::Tab) {
            self.name_focused = !self.name_focused;
        }
        let key_free = Input {
            key: i.key.filter(|&k| k != Key::Tab),
            ..*i
        };
        if i.clicked(parts[2]) {
            self.name_focused = false;
        }
        if i.clicked(parts[3]) {
            self.name_focused = true;
        }
        let mut items: Vec<String> = Vec::new();
        items.push("../".into());
        items.extend(self.entries.iter().cloned());
        let opened = self
            .list
            .show(c, &key_free, parts[2], &items, !self.name_focused);
        if !self.name_focused
            && let Some(name) = items.get(self.list.selected).filter(|n| !n.ends_with('/'))
            && (i.clicked(parts[2]) || matches!(i.key, Some(Key::Up | Key::Down)))
        {
            self.name = TextInput::new(name);
        }
        let entered = self.name.show(c, &key_free, parts[3], self.name_focused);
        let buttons = row(parts[4], 12, &[Size::Fill, Size::Px(110), Size::Px(110)]);
        let cancel = button(c, i, buttons[1], "Cancel") || i.key == Some(Key::Esc);
        let ok = button(c, i, buttons[2], "OK");
        if let Some(k) = opened {
            let name = &items[k];
            return Some(match name.as_str() {
                "../" => FileDialogResult::Enter(parent(&self.dir)),
                n if n.ends_with('/') => {
                    FileDialogResult::Enter(join(&self.dir, n.trim_end_matches('/')))
                }
                n => FileDialogResult::Chosen(join(&self.dir, n)),
            });
        }
        if cancel {
            return Some(FileDialogResult::Cancel);
        }
        if (ok || entered) && !self.name.text.is_empty() {
            return Some(FileDialogResult::Chosen(join(&self.dir, &self.name.text)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/home/alice", "b.txt"), "/home/alice/b.txt");
        assert_eq!(join("/x", "/abs"), "/abs");
        assert_eq!(parent("/home/alice"), "/home");
        assert_eq!(parent("/home"), "/");
        assert_eq!(parent("/"), "/");
    }

    #[test]
    fn list_keys_and_double_click() {
        let mut px = alloc::vec![0u32; 300 * 200];
        let mut c = Canvas::new(&mut px, 300, 200);
        let items: Vec<String> = ["a", "b", "c"].iter().map(|s| String::from(*s)).collect();
        let mut l = ListView::default();
        let r = Rect::new(0, 0, 300, 200);
        let down = Input {
            key: Some(Key::Down),
            ..Input::default()
        };
        assert_eq!(l.show(&mut c, &down, r, &items, true), None);
        assert_eq!(l.selected, 1);
        let click = |t| Input {
            x: 20,
            y: LINE * 2 + 5,
            pressed: 1,
            buttons: 1,
            now_ms: t,
            ..Input::default()
        };
        assert_eq!(l.show(&mut c, &click(1000), r, &items, true), None);
        assert_eq!(l.show(&mut c, &click(1200), r, &items, true), Some(2));
    }
}
