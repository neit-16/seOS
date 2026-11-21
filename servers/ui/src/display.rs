//! The screen (it): the `ramfb` framebuffer and what is drawn on
//! it. Three modes: the text console (boot), the login screen, the desktop (wallpaper, windows
//! in z order, the taskbar and its menus). The pointer is always on top. Only changed
//! rectangles are drawn, straight into the framebuffer (cacheable RAM the host reads): when
//! nothing changes, nothing is drawn.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use fw_cfg::FwCfg;
use server::Token;
use term::{PALETTE, Term};

pub const DEFAULT_WIDTH: usize = 1920;
pub const DEFAULT_HEIGHT: usize = 1080;
pub const CELL_W: usize = font::WIDTH;
pub const CELL_H: usize = font::HEIGHT;
/// Window frame: the title bar above the content, a border around both.
pub const TITLE_H: i32 = 26;
const BORDER: i32 = 1;
pub const TASKBAR_H: i32 = 34;
const MENU_ITEM_H: i32 = 30;
const GRIP: i32 = 14;

// The beeswax theme: honey to amber, warm browns, cream panels. `crates/widgets`
// uses the same colours (`widgets::theme`).
const WALL_TOP: u32 = 0xf2c462;
const WALL_BOTTOM: u32 = 0xb57a23;
/// The honeycomb's lines: the wallpaper's colour mixed with this, a quarter of it.
const COMB: u32 = 0x6e4210;
const FRAME: u32 = 0x5a3e1b;
const TITLE_ACTIVE: u32 = 0x9a5f14;
const TITLE_INACTIVE: u32 = 0x9c8664;
const TASKBAR: u32 = 0x3a2a16;
const TASK_BUTTON: u32 = 0x5a4426;
const TASK_ACTIVE: u32 = 0x9a6a24;
const PANEL: u32 = 0xfcf6e9;
const FIELD: u32 = 0xffffff;
const FIELD_BORDER: u32 = 0xcdb58c;
const ACCENT: u32 = 0xa8661a;
const TEXT: u32 = 0x2e2214;
const MUTED: u32 = 0x7a6650;
const ERROR: u32 = 0xb03a2e;
const WHITE: u32 = 0xffffff;
/// The honeycomb tile: hexagons 52 px apart, rows 45 px apart (offset by half), so the tile
/// repeats every 52 × 90 px.
const COMB_W: usize = 52;
const COMB_H: usize = 90;

/// The tile's pixels on a cell's edge (1) or inside it (0): the triangular lattice's Voronoi
/// cells are hexagons; a pixel is on an edge when its two nearest centres are about as near.
fn honeycomb() -> Vec<u8> {
    let mut tile = alloc::vec![0u8; COMB_W * COMB_H];
    for y in 0..COMB_H as i32 {
        for x in 0..COMB_W as i32 {
            let (mut d1, mut d2) = (i32::MAX, i32::MAX);
            for row in -1..=3 {
                for col in -1..=2 {
                    let cx = col * 52 + if row % 2 != 0 { 26 } else { 0 };
                    let cy = row * 45;
                    let d = (x - cx).pow(2) + (y - cy).pow(2);
                    if d < d1 {
                        (d1, d2) = (d, d1);
                    } else if d < d2 {
                        d2 = d;
                    }
                }
            }
            // d2 - d1 = (r2 - r1)(r2 + r1) with r1 + r2 about 52: lines about 2 px wide.
            tile[y as usize * COMB_W + x as usize] = (d2 - d1 < 104) as u8;
        }
    }
    tile
}

/// `a` with a quarter of `b` mixed in.
fn mix(a: u32, b: u32) -> u32 {
    let ch = |s: u32| ((((a >> s) & 0xff) * 3 + ((b >> s) & 0xff)) / 4) << s;
    ch(16) | ch(8) | ch(0)
}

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

    pub fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn intersect(self, o: Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (r, b) = (
            (self.x + self.w).min(o.x + o.w),
            (self.y + self.h).min(o.y + o.h),
        );
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn right(self) -> i32 {
        self.x + self.w
    }

    fn bottom(self) -> i32 {
        self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The text console over the whole screen (boot, or no session).
    Console,
    /// The login screen (`ui::ASK`).
    Login,
    /// A session's desktop.
    Desktop,
}

pub enum Content {
    /// A program's surface: `rect.w × rect.h` pixels at `SURFACES` + its index.
    // shortcut: one CPU. `init` frees an ended program's surface memory before `ui` hears of
    // it, which is safe only because `ui` never runs (draws) at that moment; with SMP, `init`
    // must wait for `ui` to drop the surface first.
    Surface,
    /// A Terminal window: terminal `tty`'s cells.
    Term { tty: usize, term: Term },
}

pub struct Window {
    pub id: u32,
    /// The process it belongs to (the program, or the one that opened the Terminal).
    pub client: usize,
    pub title: String,
    /// The content's place on the screen; the frame lies around it.
    pub rect: Rect,
    pub content: Content,
    pub minimized: bool,
    /// Events not read yet, and the read waiting for one (surfaces).
    pub events: VecDeque<u64>,
    pub reader: Option<Token>,
    pub ticks: bool,
    /// When the user closed it (µs since boot), and whether the program let 3 s pass.
    pub closing: Option<u64>,
    pub stuck: bool,
    /// Its first frame is on the screen (for `app_open_us`).
    pub shown: bool,
}

impl Window {
    pub fn frame(&self) -> Rect {
        let r = self.rect;
        Rect::new(
            r.x - BORDER,
            r.y - TITLE_H - BORDER,
            r.w + 2 * BORDER,
            r.h + TITLE_H + 2 * BORDER,
        )
    }

    fn title_bar(&self) -> Rect {
        let f = self.frame();
        Rect::new(f.x, f.y, f.w, TITLE_H + BORDER)
    }

    pub fn close_button(&self) -> Rect {
        let t = self.title_bar();
        Rect::new(t.right() - 30, t.y + 2, 28, TITLE_H - 3)
    }

    pub fn minimize_button(&self) -> Rect {
        let t = self.title_bar();
        Rect::new(t.right() - 60, t.y + 2, 28, TITLE_H - 3)
    }

    pub fn grip(&self) -> Rect {
        let f = self.frame();
        Rect::new(f.right() - GRIP, f.bottom() - GRIP, GRIP, GRIP)
    }

    pub fn in_title(&self, x: i32, y: i32) -> bool {
        self.title_bar().contains(x, y)
    }

    fn pixels(&self) -> *const u32 {
        let len = self.rect.w as usize * self.rect.h as usize * 4;
        (abi::SURFACES + self.client * abi::SURFACE_MAX + abi::surface_offset(len)) as *const u32
    }

    pub fn tty(&self) -> Option<usize> {
        match self.content {
            Content::Term { tty, .. } => Some(tty),
            Content::Surface => None,
        }
    }
}

/// The login screen's state.
#[derive(Default)]
pub struct Greeter {
    /// The name typed last (shown in the first field while the password is asked).
    pub user: String,
    pub label: String,
    pub message: String,
    pub secret: bool,
    /// What is being typed.
    pub text: String,
    /// `login`'s pending `ASK`: its badge and reply.
    pub asker: Option<(u64, Token)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Popup {
    None,
    /// The application menu, with the highlighted entry.
    Apps(usize),
    /// Log out / restart / power off.
    Power(usize),
}

/// On the login screen: seOS stands on the seL4 microkernel.
pub const THANKS: &str = "Built on the seL4 microkernel. Thank you to the seL4 developers.";

pub const POWER_ITEMS: [&str; 3] = ["Log out", "Restart", "Shut down"];

/// The arrow: `#` outline, `o` fill.
const POINTER: [&[u8; 11]; 19] = [
    b"#..........",
    b"##.........",
    b"#o#........",
    b"#oo#.......",
    b"#ooo#......",
    b"#oooo#.....",
    b"#ooooo#....",
    b"#oooooo#...",
    b"#ooooooo#..",
    b"#oooooooo#.",
    b"#ooooo#####",
    b"#oo#oo#....",
    b"#o#.#oo#...",
    b"##..#oo#...",
    b"#....#oo#..",
    b".....#oo#..",
    b"......#oo#.",
    b"......#oo#.",
    b".......##..",
];

pub struct Display {
    fw: FwCfg,
    pub width: usize,
    pub height: usize,
    /// The console's terminal (terminal 0).
    pub term: Term,
    pub mode: Mode,
    /// Bottom to top; the topmost one shown has the focus.
    pub windows: Vec<Window>,
    pub pointer: (i32, i32),
    pub greeter: Greeter,
    pub user: String,
    pub menu: Vec<String>,
    pub popup: Popup,
    pub clock: String,
    comb: Vec<u8>,
}

/// Text width in pixels (combining marks take no cell).
pub fn text_width(s: &str) -> i32 {
    (s.chars().filter(|&c| !font::is_combining(c)).count() * CELL_W) as i32
}

impl Display {
    /// Finds `ramfb` through `fw_cfg` (mapped at `abi::FW_CFG`) and shows a `width × height`
    /// screen.
    pub fn start(width: usize, height: usize) -> Result<Display, String> {
        // SAFETY: init mapped the fw_cfg registers at abi::FW_CFG for ui alone.
        let fw = unsafe { FwCfg::new(abi::FW_CFG) }.map_err(|e| format!("fw_cfg: {e:?}"))?;
        fw.find("etc/ramfb").ok_or("the machine has no ramfb")?;
        let mut d = Display {
            fw,
            width: 0,
            height: 0,
            term: Term::new(width / CELL_W, height / CELL_H),
            mode: Mode::Console,
            windows: Vec::new(),
            pointer: (width as i32 / 2, height as i32 / 2),
            greeter: Greeter::default(),
            user: String::new(),
            menu: Vec::new(),
            popup: Popup::None,
            clock: String::new(),
            comb: honeycomb(),
        };
        d.set_mode(width, height)?;
        Ok(d)
    }

    /// A new framebuffer of `width × height` (the old one is freed first), shown at once.
    pub fn set_mode(&mut self, width: usize, height: usize) -> Result<(), String> {
        let len = (width * height * 4).next_multiple_of(abi::PAGE);
        // One page more for the fw_cfg DMA record (usually in the 2 MiB rounding anyway).
        let init = libos::Handle::from_slot(abi::CAP_INIT);
        let pa = init
            .control(abi::init::FRAMEBUFFER, (len + abi::PAGE) as u64)
            .map_err(|e| format!("framebuffer of {width} x {height}: {e:?}"))?;
        // SAFETY: init mapped len + PAGE bytes at FRAMEBUFFER; ui alone uses this page.
        let scratch = unsafe {
            core::slice::from_raw_parts_mut((abi::FRAMEBUFFER + len) as *mut u8, abi::PAGE)
        };
        ramfb::set_mode(
            &self.fw,
            pa,
            width as u32,
            height as u32,
            scratch,
            pa + len as u64,
        )
        .map_err(|e| format!("ramfb: {e:?}"))?;
        (self.width, self.height) = (width, height);
        self.term.resize(width / CELL_W, height / CELL_H);
        self.pointer = (
            self.pointer.0.min(width as i32 - 1),
            self.pointer.1.min(height as i32 - 1),
        );
        self.compose(self.screen());
        Ok(())
    }

    pub fn screen(&self) -> Rect {
        Rect::new(0, 0, self.width as i32, self.height as i32)
    }

    pub fn taskbar(&self) -> Rect {
        Rect::new(
            0,
            self.height as i32 - TASKBAR_H,
            self.width as i32,
            TASKBAR_H,
        )
    }

    #[allow(clippy::mut_from_ref)]
    fn fb(&self) -> &mut [u32] {
        // SAFETY: set_mode mapped width × height pixels at FRAMEBUFFER; ui is single-threaded
        // and no other reference to them is alive while drawing.
        unsafe {
            core::slice::from_raw_parts_mut(abi::FRAMEBUFFER as *mut u32, self.width * self.height)
        }
    }

    fn pointer_rect(&self) -> Rect {
        Rect::new(self.pointer.0, self.pointer.1, 11, 19)
    }

    // ---- Drawing primitives (all clipped to `clip`, which lies inside the screen).

    fn fill(&self, r: Rect, clip: Rect, colour: u32) {
        let r = r.intersect(clip);
        if r.is_empty() {
            return;
        }
        let fb = self.fb();
        for y in r.y..r.bottom() {
            let at = y as usize * self.width;
            fb[at + r.x as usize..at + r.right() as usize].fill(colour);
        }
    }

    /// Text in the console font, `scale` times as large; its background is left as is.
    fn text(&self, x: i32, y: i32, s: &str, colour: u32, scale: i32, clip: Rect) -> i32 {
        let fb = self.fb();
        let mut cx = x;
        for c in s.chars() {
            if font::is_combining(c) {
                cx -= CELL_W as i32 * scale;
            }
            let cell = Rect::new(cx, y, CELL_W as i32 * scale, CELL_H as i32 * scale);
            let r = cell.intersect(clip);
            if !r.is_empty() {
                let g = font::glyph(c);
                for py in r.y..r.bottom() {
                    let bits = g[((py - y) / scale) as usize];
                    for px in r.x..r.right() {
                        if bits & (0x80 >> ((px - cx) / scale)) != 0 {
                            fb[py as usize * self.width + px as usize] = colour;
                        }
                    }
                }
            }
            cx += CELL_W as i32 * scale;
        }
        cx - x
    }

    /// The cells of `t` with its top left at (`ox`, `oy`), within `area`; outside the grid,
    /// background.
    fn cells(&self, t: &Term, ox: i32, oy: i32, area: Rect, clip: Rect, cursor: bool) {
        let r = area.intersect(clip);
        if r.is_empty() {
            return;
        }
        let fb = self.fb();
        let blank = font::glyph(' ');
        let (cw, ch) = (CELL_W as i32, CELL_H as i32);
        for cy in (r.y - oy) / ch..=(r.bottom() - 1 - oy) / ch {
            for cx in (r.x - ox) / cw..=(r.right() - 1 - ox) / cw {
                let (col, row) = (cx as usize, cy as usize);
                let (glyph, mark, fg, bg) = match t.cells.get(row * t.cols + col) {
                    Some(c) if col < t.cols && row < t.rows => {
                        let here =
                            cursor && t.cursor_shown && row == t.y && col == t.x.min(t.cols - 1);
                        let (fg, bg) = if here { (c.bg, c.fg) } else { (c.fg, c.bg) };
                        let mark = (c.mark != '\0').then(|| font::glyph(c.mark));
                        (font::glyph(c.ch), mark, fg, bg)
                    }
                    _ => (blank, None, 0, 0),
                };
                let (fg, bg) = (PALETTE[fg as usize], PALETTE[bg as usize]);
                let cell = Rect::new(ox + cx * cw, oy + cy * ch, cw, ch).intersect(r);
                for py in cell.y..cell.bottom() {
                    let gy = (py - oy - cy * ch) as usize;
                    let bits = glyph[gy] | mark.map_or(0, |m| m[gy]);
                    let at = py as usize * self.width;
                    for px in cell.x..cell.right() {
                        fb[at + px as usize] = if bits & (0x80 >> (px - ox - cx * cw)) != 0 {
                            fg
                        } else {
                            bg
                        };
                    }
                }
            }
        }
    }

    fn wallpaper(&self, clip: Rect) {
        let h = self.height.max(2) as i32 - 1;
        let lerp = |a: u32, b: u32, shift: u32, y: i32| {
            let (a, b) = ((a >> shift) & 0xff, (b >> shift) & 0xff) as (u32, u32);
            ((a as i32 + (b as i32 - a as i32) * y / h) as u32) << shift
        };
        let fb = self.fb();
        for y in clip.y..clip.bottom() {
            let base = lerp(WALL_TOP, WALL_BOTTOM, 16, y)
                | lerp(WALL_TOP, WALL_BOTTOM, 8, y)
                | lerp(WALL_TOP, WALL_BOTTOM, 0, y);
            let colours = [base, mix(base, COMB)];
            let tile = &self.comb[(y as usize % COMB_H) * COMB_W..][..COMB_W];
            let at = y as usize * self.width;
            let mut tx = clip.x as usize % COMB_W;
            for px in &mut fb[at + clip.x as usize..at + clip.right() as usize] {
                *px = colours[tile[tx] as usize];
                tx += 1;
                if tx == COMB_W {
                    tx = 0;
                }
            }
        }
        let s = self.screen();
        self.text(s.w - 200, s.h - TASKBAR_H - 70, "seOS", 0xf6dc9a, 4, clip);
    }

    fn window(&self, w: &Window, focused: bool, clip: Rect) {
        let f = w.frame();
        if f.intersect(clip).is_empty() {
            return;
        }
        self.fill(f, clip, FRAME);
        let t = w.title_bar();
        self.fill(
            t,
            clip,
            if focused {
                TITLE_ACTIVE
            } else {
                TITLE_INACTIVE
            },
        );
        let title = if w.stuck {
            format!("{} — not responding: click × to close it", w.title)
        } else {
            w.title.clone()
        };
        let text_clip = Rect::new(t.x, t.y, t.w - 64, t.h).intersect(clip);
        self.text(t.x + 10, t.y + 5, &title, WHITE, 1, text_clip);
        for (b, label) in [(w.minimize_button(), "–"), (w.close_button(), "×")] {
            self.text(b.x + 10, b.y + 3, label, WHITE, 1, clip);
        }
        let r = w.rect.intersect(clip);
        match &w.content {
            Content::Surface => {
                let fb = self.fb();
                for y in r.y..r.bottom() {
                    let from = ((y - w.rect.y) * w.rect.w + (r.x - w.rect.x)) as usize;
                    // SAFETY: init mapped rect.w × rect.h pixels for this client (checked
                    // when the surface was made); ui drops a window before its memory goes.
                    let src =
                        unsafe { core::slice::from_raw_parts(w.pixels().add(from), r.w as usize) };
                    let at = y as usize * self.width + r.x as usize;
                    fb[at..at + r.w as usize].copy_from_slice(src);
                }
            }
            Content::Term { term, .. } => {
                self.cells(term, w.rect.x + 4, w.rect.y + 2, w.rect, clip, focused);
            }
        }
        if self.mode == Mode::Desktop {
            let g = w.grip();
            for i in 0..3 {
                let d = 4 + i * 4;
                self.fill(Rect::new(g.right() - d, g.bottom() - 3, 2, 2), clip, MUTED);
                self.fill(Rect::new(g.right() - 3, g.bottom() - d, 2, 2), clip, MUTED);
            }
        }
    }

    /// The taskbar's buttons: (place, window index) for each window.
    pub fn task_buttons(&self) -> Vec<(Rect, usize)> {
        let bar = self.taskbar();
        (0..self.windows.len())
            .map(|i| {
                (
                    Rect::new(140 + i as i32 * 196, bar.y + 4, 190, TASKBAR_H - 8),
                    i,
                )
            })
            .filter(|(r, _)| r.right() < bar.right() - 330)
            .collect()
    }

    pub fn apps_button(&self) -> Rect {
        let bar = self.taskbar();
        Rect::new(4, bar.y + 4, 128, TASKBAR_H - 8)
    }

    pub fn power_button(&self) -> Rect {
        let bar = self.taskbar();
        Rect::new(bar.right() - 92, bar.y + 4, 88, TASKBAR_H - 8)
    }

    /// The open popup's place and its item rows.
    pub fn popup_items(&self) -> Vec<Rect> {
        let (n, x, w) = match self.popup {
            Popup::None => return Vec::new(),
            Popup::Apps(_) => (self.menu.len(), 4, 260),
            Popup::Power(_) => (POWER_ITEMS.len(), self.width as i32 - 224, 220),
        };
        let top = self.taskbar().y - 6 - n as i32 * MENU_ITEM_H;
        (0..n)
            .map(|i| Rect::new(x, top + i as i32 * MENU_ITEM_H, w, MENU_ITEM_H))
            .collect()
    }

    pub fn popup_rect(&self) -> Rect {
        let items = self.popup_items();
        match (items.first(), items.last()) {
            (Some(a), Some(b)) => Rect::new(a.x - 2, a.y - 4, a.w + 4, b.bottom() - a.y + 8),
            _ => Rect::default(),
        }
    }

    fn taskbar_and_popup(&self, clip: Rect) {
        let bar = self.taskbar();
        if !bar.intersect(clip).is_empty() {
            self.fill(bar, clip, TASKBAR);
            let a = self.apps_button();
            let open = matches!(self.popup, Popup::Apps(_));
            self.fill(a, clip, if open { TASK_ACTIVE } else { TASK_BUTTON });
            self.text(a.x + 12, a.y + 5, "▦ Applications", WHITE, 1, clip);
            let top = self.focused();
            for (r, i) in self.task_buttons() {
                let w = &self.windows[i];
                let colour = if Some(i) == top {
                    TASK_ACTIVE
                } else {
                    TASK_BUTTON
                };
                self.fill(r, clip, colour);
                let title_clip = Rect::new(r.x, r.y, r.w - 8, r.h).intersect(clip);
                let fg = if w.minimized { 0x9aa3ad } else { WHITE };
                self.text(r.x + 8, r.y + 5, &w.title, fg, 1, title_clip);
            }
            let p = self.power_button();
            let open = matches!(self.popup, Popup::Power(_));
            self.fill(p, clip, if open { TASK_ACTIVE } else { TASK_BUTTON });
            self.text(p.x + 12, p.y + 5, "○ Power", WHITE, 1, clip);
            let status = format!("{}   {}", self.user, self.clock);
            let x = p.x - 16 - text_width(&status);
            self.text(x, bar.y + 9, &status, WHITE, 1, clip);
        }
        let items = self.popup_items();
        if items.is_empty() {
            return;
        }
        self.fill(self.popup_rect(), clip, FRAME);
        let (names, sel): (Vec<&str>, usize) = match self.popup {
            Popup::Apps(s) => (self.menu.iter().map(String::as_str).collect(), s),
            Popup::Power(s) => (POWER_ITEMS.to_vec(), s),
            Popup::None => return,
        };
        for (i, r) in items.iter().enumerate() {
            let hot = i == sel;
            self.fill(*r, clip, if hot { ACCENT } else { PANEL });
            self.text(
                r.x + 14,
                r.y + 7,
                names[i],
                if hot { WHITE } else { TEXT },
                1,
                clip,
            );
        }
    }

    pub fn login_panel(&self) -> Rect {
        let (w, h) = (480, 330);
        Rect::new(
            (self.width as i32 - w) / 2,
            (self.height as i32 - h) / 2,
            w,
            h,
        )
    }

    fn greeter(&self, clip: Rect) {
        let p = self.login_panel();
        // Below the panel, centred; drawn whatever the clip, so a pointer passing over it
        // does not erase it.
        let thanks = THANKS;
        let x = (self.width as i32 - text_width(thanks)) / 2;
        self.text(x, p.bottom() + 24, thanks, TEXT, 1, clip);
        if p.intersect(clip).is_empty() {
            return;
        }
        self.fill(Rect::new(p.x - 1, p.y - 1, p.w + 2, p.h + 2), clip, FRAME);
        self.fill(p, clip, PANEL);
        self.text(p.x + 32, p.y + 24, "seOS", ACCENT, 3, clip);
        self.text(p.x + 32, p.y + 80, "Log in", MUTED, 1, clip);
        let g = &self.greeter;
        let asking_name = g.asker.is_some() && !g.secret;
        let name = if asking_name { &g.text } else { &g.user };
        let second = if g.secret && g.label.is_empty() {
            "Password"
        } else if g.secret {
            g.label.as_str()
        } else {
            "Password"
        };
        let dots: String = if g.secret && g.asker.is_some() {
            g.text.chars().map(|_| '•').collect()
        } else {
            String::new()
        };
        let fields = [
            ("User name", name.as_str(), asking_name),
            (second, dots.as_str(), g.secret && g.asker.is_some()),
        ];
        for (i, (label, value, active)) in fields.into_iter().enumerate() {
            let y = p.y + 110 + i as i32 * 70;
            self.text(p.x + 32, y, label, TEXT, 1, clip);
            let field = Rect::new(p.x + 32, y + 22, p.w - 64, 32);
            self.fill(field, clip, if active { ACCENT } else { FIELD_BORDER });
            let inner = Rect::new(field.x + 2, field.y + 2, field.w - 4, field.h - 4);
            self.fill(inner, clip, FIELD);
            let w = self.text(
                inner.x + 8,
                inner.y + 6,
                value,
                TEXT,
                1,
                inner.intersect(clip),
            );
            if active {
                self.fill(Rect::new(inner.x + 9 + w, inner.y + 5, 2, 18), clip, TEXT);
            }
        }
        let (msg, colour) = if g.asker.is_none() && !g.user.is_empty() {
            ("Logging in…", MUTED)
        } else if !g.message.is_empty() {
            (g.message.as_str(), ERROR)
        } else {
            ("Press Enter to continue", MUTED)
        };
        self.text(p.x + 32, p.y + p.h - 34, msg, colour, 1, clip);
    }

    /// The window with the focus: the topmost one shown.
    pub fn focused(&self) -> Option<usize> {
        self.windows.iter().rposition(|w| !w.minimized)
    }

    /// Draws `r` again.
    pub fn compose(&mut self, r: Rect) {
        let r = r.intersect(self.screen());
        if r.is_empty() {
            return;
        }
        match self.mode {
            Mode::Console => {
                self.cells(&self.term, 0, 0, self.screen(), r, true);
                // earlier surfaces without a desktop: plain, no frame.
                for w in self.windows.iter().filter(|w| w.tty().is_none()) {
                    let i = w.rect.intersect(r);
                    for y in i.y..i.bottom() {
                        let from = ((y - w.rect.y) * w.rect.w + (i.x - w.rect.x)) as usize;
                        // SAFETY: as in `window`.
                        let src = unsafe {
                            core::slice::from_raw_parts(w.pixels().add(from), i.w as usize)
                        };
                        let at = y as usize * self.width + i.x as usize;
                        self.fb()[at..at + i.w as usize].copy_from_slice(src);
                    }
                }
            }
            Mode::Login => {
                self.wallpaper(r);
                self.greeter(r);
            }
            Mode::Desktop => {
                self.wallpaper(r);
                let top = self.focused();
                for (i, w) in self.windows.iter().enumerate() {
                    if !w.minimized {
                        self.window(w, Some(i) == top, r);
                    }
                }
                self.taskbar_and_popup(r);
            }
        }
        let fb = self.fb();
        let p = self.pointer_rect().intersect(r);
        for y in p.y..p.bottom() {
            let row = POINTER[(y - self.pointer.1) as usize];
            for x in p.x..p.right() {
                let colour = match row[(x - self.pointer.0) as usize] {
                    b'#' => 0x000000,
                    b'o' => 0xffffff,
                    _ => continue,
                };
                fb[y as usize * self.width + x as usize] = colour;
            }
        }
    }

    /// Draws what the console changed (console mode): scrolled lines move inside the
    /// framebuffer when nothing lies over the console, else the whole screen is drawn.
    pub fn refresh_console(&mut self) -> bool {
        let (scrolled, rows) = self.term.take_damage();
        if self.mode != Mode::Console {
            return false;
        }
        let width = self.width as i32;
        let line = |a: usize, b: usize| {
            Rect::new(0, (a * CELL_H) as i32, width, ((b - a) * CELL_H) as i32)
        };
        if scrolled > 0 {
            let height = self.term.rows * CELL_H;
            if !self.windows.is_empty() || scrolled >= self.term.rows {
                self.compose(self.screen());
                return true;
            }
            let by = scrolled * CELL_H;
            self.fb()
                .copy_within(by * self.width..height * self.width, 0);
            // The pointer moved up with the pixels: draw both places again.
            let p = self.pointer_rect();
            self.compose(Rect {
                y: p.y - by as i32,
                ..p
            });
            self.compose(p);
        }
        if let Some((a, b)) = rows {
            self.compose(line(a, b));
        }
        scrolled > 0 || rows.is_some()
    }

    /// Draws what Terminal window `i` changed; whether anything was.
    pub fn refresh_window(&mut self, i: usize) -> bool {
        let w = &mut self.windows[i];
        let Content::Term { term, .. } = &mut w.content else {
            return false;
        };
        let (scrolled, rows) = term.take_damage();
        let r = w.rect;
        if w.minimized || self.mode != Mode::Desktop {
            return false;
        }
        if scrolled > 0 {
            self.compose(r);
        } else if let Some((a, b)) = rows {
            let y = r.y + 2 + (a * CELL_H) as i32;
            self.compose(Rect::new(r.x, y, r.w, ((b - a) * CELL_H) as i32));
        }
        scrolled > 0 || rows.is_some()
    }

    pub fn move_pointer(&mut self, x: i32, y: i32) {
        let old = self.pointer_rect();
        self.pointer = (x, y);
        self.compose(old);
        self.compose(self.pointer_rect());
    }

    /// The topmost window shown whose frame holds (x, y).
    pub fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.windows
            .iter()
            .rposition(|w| !w.minimized && w.frame().contains(x, y))
    }

    /// Takes window `i` off the screen.
    pub fn remove(&mut self, i: usize) -> Window {
        let w = self.windows.remove(i);
        self.compose(w.frame());
        self.compose(self.taskbar());
        w
    }

    /// Where a new window of `w × h` goes: cascading from the top left.
    pub fn place(&self, w: i32, h: i32) -> Rect {
        let n = self.windows.len() as i32 % 8;
        let (sw, sh) = (self.width as i32, self.height as i32 - TASKBAR_H);
        let x = (80 + n * 40).min((sw - w - 8).max(8));
        let y = (60 + n * 36).min((sh - h - 8).max(TITLE_H + 8));
        Rect::new(x, y, w, h)
    }

    /// Timings for the report: drawing the whole screen, and copying 1 MiB inside
    /// the framebuffer.
    pub fn measure(&mut self) -> (u64, u64) {
        let t0 = crate::usb::now_us();
        self.compose(self.screen());
        let t1 = crate::usb::now_us();
        let mib = (1 << 20) / 4;
        if self.fb().len() >= 2 * mib {
            self.fb().copy_within(0..mib, mib);
        }
        let t2 = crate::usb::now_us();
        self.compose(self.screen());
        (t1 - t0, (1_000_000 / (t2 - t1).max(1)))
    }
}
