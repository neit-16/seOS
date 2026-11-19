//! GUI widgets, immediate mode (ADR-26): on every event the program draws its whole
//! window again from its own state; each widget call draws itself and returns what the event
//! did to it (a click, an Enter). No widget tree, no frame loop: nothing is drawn without an
//! event. Pixels are XRGB8888, as `libos::gfx` surfaces; this crate knows nothing of `ui`, so
//! its logic is tested on the host.
//!
//! Widgets: `label`, `button`, `TextInput` (one line), `TextArea` (many lines, scrolling,
//! selection), `ListView`, a scroll bar (in both), `menu_bar`, `Dialog` (message, confirm,
//! input) and `FileDialog` (open / save). Layout: `row` and `column` split a rectangle.
#![no_std]

extern crate alloc;

mod edit;
mod keys;
mod list;

use alloc::string::String;
use alloc::vec::Vec;

pub use edit::{TextArea, TextInput};
pub use keys::{Key, KeyDecoder};
pub use list::{FileDialog, FileDialogResult, ListView, join, parent};

/// The beeswax theme, shared with `ui`'s window frames: cream surfaces, amber accents, warm
/// dark brown text.
pub mod theme {
    pub const WINDOW: u32 = 0xfbf6ec;
    pub const TEXT: u32 = 0x2e2214;
    pub const MUTED: u32 = 0x7a6650;
    pub const FIELD: u32 = 0xffffff;
    pub const BORDER: u32 = 0xc9b48e;
    pub const BUTTON: u32 = 0xf1e4ca;
    pub const BUTTON_DOWN: u32 = 0xe2cda4;
    pub const ACCENT: u32 = 0xa8661a;
    pub const SELECTION: u32 = 0xf6dda6;
    pub const ON_ACCENT: u32 = 0xffffff;
    pub const ERROR: u32 = 0xb03a2e;
    pub const BAR: u32 = 0xf3e7d0;
}

pub const CHAR_W: i32 = font::WIDTH as i32;
pub const CHAR_H: i32 = font::HEIGHT as i32;
/// Height of buttons, inputs and list rows.
pub const LINE: i32 = 26;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn intersect(self, o: Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let r = (self.x + self.w).min(o.x + o.w);
        let b = (self.y + self.h).min(o.y + o.h);
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }

    /// Smaller by `d` on every side.
    pub fn inset(self, d: i32) -> Rect {
        Rect::new(
            self.x + d,
            self.y + d,
            (self.w - 2 * d).max(0),
            (self.h - 2 * d).max(0),
        )
    }
}

/// A size along a row or column: pixels, or a share of what is left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Px(i32),
    Fill,
}

fn split(total: i32, gap: i32, sizes: &[Size]) -> Vec<(i32, i32)> {
    let fixed: i32 = sizes
        .iter()
        .map(|s| match s {
            Size::Px(p) => *p,
            Size::Fill => 0,
        })
        .sum();
    let fills = sizes.iter().filter(|s| **s == Size::Fill).count() as i32;
    let gaps = gap * (sizes.len() as i32 - 1).max(0);
    let share = if fills > 0 {
        ((total - fixed - gaps) / fills).max(0)
    } else {
        0
    };
    let mut at = 0;
    sizes
        .iter()
        .map(|s| {
            let len = match s {
                Size::Px(p) => *p,
                Size::Fill => share,
            };
            let part = (at, len);
            at += len + gap;
            part
        })
        .collect()
}

/// `r` split left to right.
pub fn row(r: Rect, gap: i32, sizes: &[Size]) -> Vec<Rect> {
    split(r.w, gap, sizes)
        .into_iter()
        .map(|(at, len)| Rect::new(r.x + at, r.y, len, r.h))
        .collect()
}

/// `r` split top to bottom.
pub fn column(r: Rect, gap: i32, sizes: &[Size]) -> Vec<Rect> {
    split(r.h, gap, sizes)
        .into_iter()
        .map(|(at, len)| Rect::new(r.x, r.y + at, r.w, len))
        .collect()
}

/// Text width in pixels.
pub fn text_width(s: &str) -> i32 {
    s.chars().filter(|&c| !font::is_combining(c)).count() as i32 * CHAR_W
}

/// What happened since the last draw: the pointer, and at most one key.
#[derive(Clone, Copy, Debug, Default)]
pub struct Input {
    pub x: i32,
    pub y: i32,
    pub buttons: u8,
    /// Buttons that went down / up with this event.
    pub pressed: u8,
    pub released: u8,
    pub wheel: i8,
    pub key: Option<Key>,
    /// Milliseconds since boot (double clicks).
    pub now_ms: u64,
}

impl Input {
    pub fn clicked(&self, r: Rect) -> bool {
        self.pressed & 1 != 0 && r.contains(self.x, self.y)
    }
}

/// Where widgets draw: a window's pixels.
pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
    clip: Rect,
}

impl<'a> Canvas<'a> {
    pub fn new(px: &'a mut [u32], w: usize, h: usize) -> Canvas<'a> {
        Canvas {
            px,
            w: w as i32,
            h: h as i32,
            clip: Rect::new(0, 0, w as i32, h as i32),
        }
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// Draws only inside `r` until `unclip`.
    pub fn clip(&mut self, r: Rect) {
        self.clip = r.intersect(self.bounds());
    }

    pub fn unclip(&mut self) {
        self.clip = self.bounds();
    }

    pub fn fill(&mut self, r: Rect, colour: u32) {
        let r = r.intersect(self.clip);
        for y in r.y..r.y + r.h {
            let at = (y * self.w) as usize;
            self.px[at + r.x as usize..at + (r.x + r.w) as usize].fill(colour);
        }
    }

    /// A one-pixel border.
    pub fn frame(&mut self, r: Rect, colour: u32) {
        self.fill(Rect::new(r.x, r.y, r.w, 1), colour);
        self.fill(Rect::new(r.x, r.y + r.h - 1, r.w, 1), colour);
        self.fill(Rect::new(r.x, r.y, 1, r.h), colour);
        self.fill(Rect::new(r.x + r.w - 1, r.y, 1, r.h), colour);
    }

    /// Text with its top left at (x, y); its width.
    pub fn text(&mut self, x: i32, y: i32, s: &str, colour: u32) -> i32 {
        let mut cx = x;
        for c in s.chars() {
            if font::is_combining(c) {
                cx -= CHAR_W;
            }
            let cell = Rect::new(cx, y, CHAR_W, CHAR_H).intersect(self.clip);
            let g = font::glyph(c);
            for py in cell.y..cell.y + cell.h {
                let bits = g[(py - y) as usize];
                for px in cell.x..cell.x + cell.w {
                    if bits & (0x80 >> (px - cx)) != 0 {
                        self.px[(py * self.w + px) as usize] = colour;
                    }
                }
            }
            cx += CHAR_W;
        }
        cx - x
    }

    /// Text centred vertically in `r`, cut at its right edge.
    pub fn text_in(&mut self, r: Rect, s: &str, colour: u32) {
        let old = self.clip;
        self.clip = old.intersect(r);
        self.text(r.x, r.y + (r.h - CHAR_H) / 2, s, colour);
        self.clip = old;
    }
}

pub fn label(c: &mut Canvas, r: Rect, s: &str) {
    c.text_in(r, s, theme::TEXT);
}

/// A push button; whether this event clicked it.
pub fn button(c: &mut Canvas, i: &Input, r: Rect, s: &str) -> bool {
    let down = i.buttons & 1 != 0 && r.contains(i.x, i.y);
    c.fill(
        r,
        if down {
            theme::BUTTON_DOWN
        } else {
            theme::BUTTON
        },
    );
    c.frame(r, theme::BORDER);
    let tx = r.x + (r.w - text_width(s)) / 2;
    c.text_in(
        Rect::new(tx.max(r.x + 4), r.y, r.w - 8, r.h),
        s,
        theme::TEXT,
    );
    i.released & 1 != 0 && r.contains(i.x, i.y)
}

/// A row of menu entries at the top of a window; the one this event clicked.
pub fn menu_bar(c: &mut Canvas, i: &Input, r: Rect, entries: &[&str]) -> Option<usize> {
    c.fill(r, theme::BAR);
    c.fill(Rect::new(r.x, r.y + r.h - 1, r.w, 1), theme::BORDER);
    let mut x = r.x + 4;
    let mut hit = None;
    for (k, e) in entries.iter().enumerate() {
        let b = Rect::new(x, r.y + 2, text_width(e) + 20, r.h - 4);
        if b.contains(i.x, i.y) && i.buttons & 1 != 0 {
            c.fill(b, theme::BUTTON_DOWN);
        }
        c.text_in(Rect::new(b.x + 10, b.y, b.w - 10, b.h), e, theme::TEXT);
        if i.released & 1 != 0 && b.contains(i.x, i.y) {
            hit = Some(k);
        }
        x += b.w;
    }
    hit
}

/// A vertical scroll bar for `total` rows of which `shown` fit, from `top`.
pub fn scroll_bar(c: &mut Canvas, r: Rect, total: usize, shown: usize, top: usize) {
    c.fill(r, theme::BAR);
    if total <= shown {
        return;
    }
    let h = (r.h as usize * shown / total).max(12) as i32;
    let y = r.y + ((r.h - h) as usize * top / (total - shown).max(1)) as i32;
    c.fill(Rect::new(r.x + 2, y, r.w - 4, h), theme::BORDER);
}

/// A modal box over the window: a message (OK), a question (OK / Cancel) or an input.
pub struct Dialog {
    pub title: String,
    pub text: String,
    pub kind: DialogKind,
    pub input: TextInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
    Message,
    Confirm,
    Input,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogResult {
    Ok,
    /// The text typed (input dialogs).
    Text(String),
    Cancel,
}

impl Dialog {
    pub fn message(title: &str, text: &str) -> Dialog {
        Self::make(title, text, DialogKind::Message, "")
    }

    pub fn confirm(title: &str, text: &str) -> Dialog {
        Self::make(title, text, DialogKind::Confirm, "")
    }

    pub fn input(title: &str, text: &str, value: &str) -> Dialog {
        Self::make(title, text, DialogKind::Input, value)
    }

    fn make(title: &str, text: &str, kind: DialogKind, value: &str) -> Dialog {
        Dialog {
            title: title.into(),
            text: text.into(),
            kind,
            input: TextInput::new(value),
        }
    }

    /// Draws the dialog centred in the canvas; its result once the user answered.
    pub fn show(&mut self, c: &mut Canvas, i: &Input) -> Option<DialogResult> {
        let w = (text_width(&self.text) + 48).clamp(320, c.w - 20);
        let h = if self.kind == DialogKind::Input {
            170
        } else {
            140
        };
        let r = Rect::new((c.w - w) / 2, (c.h - h) / 2, w, h);
        c.fill(r, theme::WINDOW);
        c.frame(r, theme::ACCENT);
        c.fill(Rect::new(r.x, r.y, r.w, 28), theme::ACCENT);
        c.text_in(
            Rect::new(r.x + 12, r.y, r.w - 24, 28),
            &self.title,
            theme::ON_ACCENT,
        );
        c.text_in(
            Rect::new(r.x + 16, r.y + 40, r.w - 32, 20),
            &self.text,
            theme::TEXT,
        );
        if self.kind == DialogKind::Input {
            let field = Rect::new(r.x + 16, r.y + 70, r.w - 32, LINE);
            if self.input.show(c, i, field, true) {
                return Some(DialogResult::Text(self.input.text.clone()));
            }
        }
        let buttons = Rect::new(r.x + r.w - 220, r.y + r.h - 44, 204, 30);
        let parts = row(buttons, 12, &[Size::Fill, Size::Fill]);
        let ok = button(c, i, parts[1], "OK");
        let cancel = self.kind != DialogKind::Message && button(c, i, parts[0], "Cancel");
        match i.key {
            Some(Key::Enter) if self.kind != DialogKind::Input => return Some(DialogResult::Ok),
            Some(Key::Esc) => return Some(DialogResult::Cancel),
            _ => {}
        }
        if ok {
            return Some(match self.kind {
                DialogKind::Input => DialogResult::Text(self.input.text.clone()),
                _ => DialogResult::Ok,
            });
        }
        cancel.then_some(DialogResult::Cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let r = Rect::new(10, 0, 100, 20);
        let parts = row(r, 10, &[Size::Px(20), Size::Fill, Size::Fill]);
        assert_eq!(parts[0], Rect::new(10, 0, 20, 20));
        assert_eq!(parts[1], Rect::new(40, 0, 30, 20));
        assert_eq!(parts[2], Rect::new(80, 0, 30, 20));
        let col = column(Rect::new(0, 0, 50, 100), 0, &[Size::Px(30), Size::Fill]);
        assert_eq!(col[1], Rect::new(0, 30, 50, 70));
    }

    #[test]
    fn button_clicks_on_release_inside() {
        let mut px = alloc::vec![0u32; 100 * 50];
        let mut c = Canvas::new(&mut px, 100, 50);
        let r = Rect::new(10, 10, 60, 26);
        let press = Input {
            x: 20,
            y: 20,
            buttons: 1,
            pressed: 1,
            ..Input::default()
        };
        assert!(!button(&mut c, &press, r, "OK"));
        let release = Input {
            x: 20,
            y: 20,
            released: 1,
            ..Input::default()
        };
        assert!(button(&mut c, &release, r, "OK"));
        let outside = Input {
            x: 90,
            y: 45,
            released: 1,
            ..Input::default()
        };
        assert!(!button(&mut c, &outside, r, "OK"));
    }

    #[test]
    fn dialog_answers() {
        let mut px = alloc::vec![0u32; 400 * 300];
        let mut c = Canvas::new(&mut px, 400, 300);
        let mut d = Dialog::input("Name", "New name:", "a");
        let typed = Input {
            key: Some(Key::Char('b')),
            ..Input::default()
        };
        assert_eq!(d.show(&mut c, &typed), None);
        let enter = Input {
            key: Some(Key::Enter),
            ..Input::default()
        };
        assert_eq!(
            d.show(&mut c, &enter),
            Some(DialogResult::Text("ab".into()))
        );
        let mut q = Dialog::confirm("Delete", "Delete a.txt?");
        let esc = Input {
            key: Some(Key::Esc),
            ..Input::default()
        };
        assert_eq!(q.show(&mut c, &esc), Some(DialogResult::Cancel));
    }
}
