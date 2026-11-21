//! File Manager: browse, open (text files in the editor), new folder, rename, delete
//! (confirmed), copy and paste.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use libos::fs;
use widgets::{
    Canvas, Dialog, DialogResult, Input, Key, ListView, Size, button, column, join, label, parent,
    row, theme,
};

use crate::app::App;

enum Pending {
    NewDir,
    Rename(String),
    Delete(String),
    Message,
}

pub struct Files {
    dir: String,
    /// Names, directories first and ending in '/'.
    entries: Vec<String>,
    list: ListView,
    dialog: Option<(Dialog, Pending)>,
    /// A file copied, to paste in another directory.
    copied: Option<String>,
    status: String,
}

impl Files {
    pub fn new(dir: &str) -> Files {
        let mut f = Files {
            dir: dir.into(),
            entries: Vec::new(),
            list: ListView::default(),
            dialog: None,
            copied: None,
            status: String::new(),
        };
        f.reload();
        f
    }

    fn reload(&mut self) {
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        match fs::read_dir(&self.dir) {
            Ok(list) => {
                for e in list.into_iter().filter(|e| e.name != "." && e.name != "..") {
                    if e.kind == fs::Kind::Dir {
                        dirs.push(format!("{}/", e.name));
                    } else {
                        files.push(e.name);
                    }
                }
            }
            Err(e) => self.status = format!("Cannot open {}: {e:?}", self.dir),
        }
        dirs.sort();
        files.sort();
        dirs.extend(files);
        self.entries = dirs;
        self.list.selected = self.list.selected.min(self.entries.len().saturating_sub(1));
    }

    fn selected(&self) -> Option<&String> {
        self.entries.get(self.list.selected)
    }

    fn open(&mut self, name: &str) {
        if let Some(d) = name.strip_suffix('/') {
            self.dir = join(&self.dir, d);
            self.list = ListView::default();
            self.reload();
            return;
        }
        let path = join(&self.dir, name);
        // a WebAssembly module runs in a Terminal window; other files are text.
        let (tool, args, what) = if name.ends_with(".wasm") {
            ("terminal", ["run", path.as_str()], "Running")
        } else {
            ("editor", [path.as_str(), ""], "Opening")
        };
        let args: alloc::vec::Vec<&str> = args.into_iter().filter(|a| !a.is_empty()).collect();
        match libos::which(tool)
            .and_then(|e| libos::Command::new(&e).args(&args).focus(false).spawn())
        {
            Ok(_) => self.status = format!("{what} {path}"),
            Err(e) => self.status = format!("Cannot open {path}: {e:?}"),
        }
    }

    fn message(&mut self, text: String) {
        self.dialog = Some((Dialog::message("File Manager", &text), Pending::Message));
    }

    fn paste(&mut self) {
        let Some(from) = self.copied.clone() else {
            self.status = "Nothing copied yet".into();
            return;
        };
        let name = from.rsplit('/').next().unwrap_or("copy");
        let mut to = join(&self.dir, name);
        if to == from || fs::metadata(&to).is_ok() {
            to = join(&self.dir, &format!("copy of {name}"));
        }
        match fs::read(&from).and_then(|data| fs::write(&to, &data)) {
            Ok(()) => self.status = format!("Pasted {to}"),
            Err(e) => self.message(format!("Cannot paste: {e:?}")),
        }
        self.reload();
    }

    fn answered(&mut self, pending: Pending, r: DialogResult) {
        let result = match (pending, r) {
            (Pending::NewDir, DialogResult::Text(name)) if !name.is_empty() => {
                fs::create_dir(&join(&self.dir, &name))
            }
            (Pending::Rename(old), DialogResult::Text(name)) if !name.is_empty() => {
                fs::rename(&join(&self.dir, &old), &join(&self.dir, &name))
            }
            (Pending::Delete(name), DialogResult::Ok) => {
                let path = join(&self.dir, name.trim_end_matches('/'));
                if name.ends_with('/') {
                    fs::remove_dir(&path)
                } else {
                    fs::remove_file(&path)
                }
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            self.message(format!("Failed: {e:?}"));
        }
        self.reload();
    }
}

impl App for Files {
    fn title(&self) -> String {
        "File Manager".into()
    }

    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool {
        c.fill(c.bounds(), theme::WINDOW);
        let parts = column(
            c.bounds().inset(10),
            8,
            &[Size::Px(30), Size::Px(20), Size::Fill, Size::Px(20)],
        );
        let modal = self.dialog.is_some();
        // Under a dialog the window draws but takes no input.
        let none = Input {
            x: -1,
            y: -1,
            ..Input::default()
        };
        let bi = if modal { &none } else { i };
        let tools = row(
            parts[0],
            6,
            &[
                Size::Px(70),
                Size::Px(70),
                Size::Px(120),
                Size::Px(90),
                Size::Px(70),
                Size::Px(90),
                Size::Px(70),
                Size::Fill,
            ],
        );
        let names = [
            "Up",
            "Open",
            "New folder",
            "Rename",
            "Delete",
            "Copy",
            "Paste",
        ];
        let mut clicked = None;
        for (k, n) in names.iter().enumerate() {
            if button(c, bi, tools[k], n) {
                clicked = Some(k);
            }
        }
        label(c, parts[1], &self.dir);
        let activated = self.list.show(c, bi, parts[2], &self.entries, !modal);
        c.text_in(parts[3], &self.status, theme::MUTED);
        let key = if modal { None } else { i.key };
        let action = clicked.or(match key {
            Some(Key::Backspace) => Some(0),
            Some(Key::Delete) => Some(4),
            Some(Key::Ctrl('c')) => Some(5),
            Some(Key::Ctrl('v')) => Some(6),
            Some(Key::Ctrl('n')) => Some(2),
            _ => None,
        });
        if let Some(k) = activated {
            let name = self.entries[k].clone();
            self.open(&name);
        }
        match action {
            Some(0) => {
                self.dir = parent(&self.dir);
                self.list = ListView::default();
                self.reload();
            }
            Some(1) => {
                if let Some(name) = self.selected().cloned() {
                    self.open(&name);
                }
            }
            Some(2) => {
                self.dialog = Some((
                    Dialog::input("New folder", "Folder name:", ""),
                    Pending::NewDir,
                ))
            }
            Some(3) => {
                if let Some(name) = self.selected().cloned() {
                    let old = name.trim_end_matches('/');
                    self.dialog = Some((
                        Dialog::input("Rename", &format!("New name for {old}:"), old),
                        Pending::Rename(old.into()),
                    ));
                }
            }
            Some(4) => {
                if let Some(name) = self.selected().cloned() {
                    self.dialog = Some((
                        Dialog::confirm("Delete", &format!("Delete {name}?")),
                        Pending::Delete(name),
                    ));
                }
            }
            Some(5) => {
                if let Some(name) = self.selected().filter(|n| !n.ends_with('/')).cloned() {
                    let path = join(&self.dir, &name);
                    let _ = libos::gfx::copy(path.as_bytes());
                    self.status = format!("Copied {path}");
                    self.copied = Some(path);
                }
            }
            Some(6) => self.paste(),
            _ => {}
        }
        if let Some((d, _)) = self.dialog.as_mut() {
            let result = d.show(c, i);
            if let Some(r) = result {
                let (_, pending) = self.dialog.take().unwrap();
                self.answered(pending, r);
                // Draw again without the dialog.
                return self.draw(c, &none);
            }
        }
        true
    }
}
