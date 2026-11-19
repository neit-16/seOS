//! Text Editor: open, edit, save and save as; find; the clipboard; asks before
//! closing with unsaved changes.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use libos::fs;
use widgets::{
    Canvas, Dialog, DialogResult, FileDialog, FileDialogResult, Input, Key, LINE, Rect, Size,
    TextArea, TextInput, column, menu_bar, parent, row, theme,
};

use crate::app::App;

enum Pending {
    /// Close without saving?
    Discard,
    Message,
}

enum Picking {
    Open,
    SaveAs,
}

pub struct Editor {
    path: Option<String>,
    area: TextArea,
    find: Option<TextInput>,
    dialog: Option<(Dialog, Pending)>,
    picker: Option<(FileDialog, Picking)>,
    status: String,
}

fn listing(dir: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|l| {
            l.into_iter()
                .filter(|e| e.name != "." && e.name != "..")
                .map(|e| {
                    if e.kind == fs::Kind::Dir {
                        format!("{}/", e.name)
                    } else {
                        e.name
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

impl Editor {
    pub fn new(path: Option<&str>) -> Editor {
        let mut e = Editor {
            path: None,
            area: TextArea::default(),
            find: None,
            dialog: None,
            picker: None,
            status: "Ctrl+S save · Ctrl+O open · Ctrl+F find · Ctrl+C/X/V copy, cut, paste".into(),
        };
        if let Some(p) = path {
            e.load(&libos::absolute(p));
        }
        e
    }

    fn load(&mut self, path: &str) {
        match fs::read_to_string(path) {
            Ok(text) => {
                self.area = TextArea::new(&text);
                self.status = format!("Opened {path}");
            }
            // A new file: saved where asked.
            Err(libos::Error::NotFound) => {
                self.area = TextArea::default();
                self.status = format!("{path} (new file)");
            }
            Err(e) => return self.message(format!("Cannot open {path}: {e:?}")),
        }
        self.path = Some(path.into());
    }

    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return self.pick(Picking::SaveAs);
        };
        match fs::write(&path, self.area.text().as_bytes()) {
            Ok(()) => {
                self.area.modified = false;
                self.status = format!("Saved {path}");
            }
            Err(e) => self.message(format!("Cannot save {path}: {e:?}")),
        }
    }

    fn pick(&mut self, what: Picking) {
        let dir = self
            .path
            .as_deref()
            .map(parent)
            .unwrap_or_else(|| libos::cwd().into());
        let name = self
            .path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .unwrap_or("");
        let title = match what {
            Picking::Open => "Open file",
            Picking::SaveAs => "Save as",
        };
        let mut d = FileDialog::new(title, &dir, name);
        d.list(&dir, listing(&dir));
        self.picker = Some((d, what));
    }

    fn message(&mut self, text: String) {
        self.dialog = Some((Dialog::message("Text Editor", &text), Pending::Message));
    }
}

impl App for Editor {
    fn title(&self) -> String {
        "Text Editor".into()
    }

    fn close(&mut self) -> bool {
        if !self.area.modified {
            return true;
        }
        self.dialog = Some((
            Dialog::confirm("Not saved", "The text is not saved. Quit without saving?"),
            Pending::Discard,
        ));
        false
    }

    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool {
        c.fill(c.bounds(), theme::WINDOW);
        let modal = self.dialog.is_some() || self.picker.is_some();
        let none = Input {
            x: -1,
            y: -1,
            ..Input::default()
        };
        let bi = if modal { &none } else { i };
        let find_h = if self.find.is_some() { LINE } else { 0 };
        let parts = column(
            c.bounds(),
            0,
            &[Size::Px(28), Size::Px(find_h), Size::Fill, Size::Px(24)],
        );
        let mut action = menu_bar(c, bi, parts[0], &["Open", "Save", "Save as", "Find"]);
        let key = bi.key;
        action = action.or(match key {
            Some(Key::Ctrl('o')) => Some(0),
            Some(Key::Ctrl('s')) => Some(1),
            Some(Key::Ctrl('f')) => Some(3),
            _ => None,
        });
        // Keys for the find field, else the text.
        let mut text_input = *bi;
        if let Some(f) = self.find.as_mut() {
            let field = row(parts[1].inset(2), 8, &[Size::Px(40), Size::Fill]);
            c.text_in(field[0], "Find:", theme::TEXT);
            let enter = f.show(c, bi, field[1], true);
            if enter {
                let q = f.text.clone();
                self.status = if self.area.find(&q) {
                    format!("Found \"{q}\"")
                } else {
                    format!("Not found: \"{q}\"")
                };
            }
            if key == Some(Key::Esc) {
                self.find = None;
            }
            text_input.key = None;
        }
        match key.filter(|_| !modal) {
            Some(Key::Ctrl('c')) => {
                let _ = libos::gfx::copy(self.area.selected_text().as_bytes());
                text_input.key = None;
            }
            Some(Key::Ctrl('x')) => {
                let _ = libos::gfx::copy(self.area.selected_text().as_bytes());
                self.area.delete_selection();
                text_input.key = None;
            }
            Some(Key::Ctrl('v')) => {
                if let Ok(data) = libos::gfx::paste() {
                    self.area.insert(&String::from_utf8_lossy(&data));
                }
                text_input.key = None;
            }
            Some(Key::Ctrl(_)) => text_input.key = None,
            _ => {}
        }
        self.area.show(
            c,
            &text_input,
            parts[2].inset(4),
            !modal && self.find.is_none(),
        );
        let name = self.path.as_deref().unwrap_or("(untitled)");
        let flag = if self.area.modified {
            " • not saved"
        } else {
            ""
        };
        let (l, col) = self.area.cursor;
        let line = format!(
            "{name}{flag}   line {}, column {}   {}",
            l + 1,
            col + 1,
            self.status
        );
        c.fill(parts[3], theme::BAR);
        c.text_in(
            Rect::new(parts[3].x + 8, parts[3].y, parts[3].w - 16, parts[3].h),
            &line,
            theme::MUTED,
        );
        match action {
            Some(0) => self.pick(Picking::Open),
            Some(1) => self.save(),
            Some(2) => self.pick(Picking::SaveAs),
            Some(3) => self.find = Some(TextInput::new("")),
            _ => {}
        }
        if let Some((d, what)) = self.picker.as_mut() {
            match d.show(c, i) {
                Some(FileDialogResult::Enter(dir)) => {
                    let entries = listing(&dir);
                    d.list(&dir, entries);
                }
                Some(FileDialogResult::Chosen(path)) => {
                    let open = matches!(what, Picking::Open);
                    self.picker = None;
                    if open {
                        self.load(&path);
                    } else {
                        self.path = Some(path);
                        self.save();
                    }
                }
                Some(FileDialogResult::Cancel) => self.picker = None,
                None => return true,
            }
            return self.draw(c, &none);
        }
        if let Some((d, _)) = self.dialog.as_mut()
            && let Some(r) = d.show(c, i)
        {
            let (_, pending) = self.dialog.take().unwrap();
            if matches!(pending, Pending::Discard) && r == DialogResult::Ok {
                return false;
            }
            return self.draw(c, &none);
        }
        true
    }
}
