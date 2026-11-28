//! `ui` (ADR-3): the console, the screen and input. Owns the PL011; every program's
//! stdin/stdout/stderr is a handle here. Each write is shown at once, so lines from different
//! programs never mix. Input is line-edited and goes only to the foreground program of its
//! terminal, which `init` sets in the shared `UiPage` together with its log ring.
//!
//! the console is drawn on the `ramfb` screen (`display`). the login
//! screen, and the desktop: windows (programs' surfaces, and Terminal windows that are
//! terminals of their own, `ttys`), the taskbar and its menus, the clipboard.
#![no_std]
#![no_main]

extern crate alloc;

mod display;
mod usb;

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use abi::ui::{EV_CLOSE, EV_KEY, EV_POINTER, EV_RESIZE, EV_TICK};
use abi::{NOTIFY_IRQ, NOTIFY_LOG, UiPage};
use display::{CELL_H, CELL_W, Content, Display, Mode, Popup, Rect, TASKBAR_H, TITLE_H, Window};
use libos::sel4 as sys;
use pl011::Pl011;
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};
use term::Term;

libos::entry!(main);

/// A caller to answer later (ADR-50): its badge. The answer becomes its `Job`'s result.
#[derive(Clone, Copy)]
pub struct Later(u64);

/// A client's call that waits (ADR-50: no caller is kept waiting): answered `Pending`, and its
/// `result` given to the same request asked again (`key`). One per client.
struct Job {
    client: u64,
    key: [u64; 4],
    result: Option<Response>,
}

/// The caller of the request being handled (`key`) will wait: its job (any other it had
/// goes).
fn later(jobs: &mut Vec<Job>, key: [u64; 4], badge: u64) -> Later {
    let client = ipc::badge_client(badge);
    jobs.retain(|j| j.client != client);
    jobs.push(Job {
        client,
        key,
        result: None,
    });
    Later(badge)
}

/// The waiting call of `later`'s client ended with `r`: kept for its next ask, and the client
/// told to ask (its ready notification).
fn finish(jobs: &mut [Job], later: Later, r: Response) {
    let client = ipc::badge_client(later.0);
    if let Some(j) = jobs
        .iter_mut()
        .find(|j| j.client == client && j.result.is_none())
    {
        j.result = Some(r);
        server::ready(client);
    }
}

/// Typed input not yet read: finished lines end with b'\n', the line being edited follows.
const INPUT: usize = 2048;
const STDIN: u64 = 0;
/// A new Terminal window: 80 × 25 cells, plus a margin.
const TERM_COLS: usize = 80;
const TERM_ROWS: usize = 25;
/// A program gets this long to close its window before the user is offered to end it.
const CLOSE_GRACE_US: u64 = 3_000_000;

/// A terminal: the console (0) or a Terminal window's.
struct Tty {
    /// The process that opened it (its window closes when it ends) and its user, who alone
    /// (with root) may use it.
    owner: usize,
    uid: u64,
    input: Vec<u8>,
    /// Finished lines in `input` (line mode).
    lines: usize,
    /// The foreground program's pending read: (badge, token, offset, max length).
    reader: Option<(u64, Later, usize, usize)>,
    /// The window was closed: reads and writes fail with `Closed`.
    open: bool,
    /// A program that armed this stdin (`poll::ARM`, ADR-30) and waits for input.
    armed: Option<u64>,
    /// A pseudo-terminal (ADR-33): what its programs printed, for its master
    /// (the owner), instead of a window.
    pty: Option<Pty>,
}

#[derive(Default)]
struct Pty {
    out: VecDeque<u8>,
    /// The owner armed the master (`PTY_ARM`) and waits for output.
    armed: bool,
    /// Bytes dropped because the master did not read them in time.
    dropped: u64,
}

impl Tty {
    fn new(owner: usize, uid: u64) -> Tty {
        Tty {
            owner,
            uid,
            input: Vec::new(),
            lines: 0,
            reader: None,
            open: true,
            armed: None,
            pty: None,
        }
    }
}

#[derive(Clone, Copy)]
enum Drag {
    /// Moving window `id`, held at (dx, dy) from its content's corner.
    Move {
        id: u32,
        dx: i32,
        dy: i32,
    },
    Resize {
        id: u32,
    },
}

struct Ui {
    uart: Pl011,
    page: &'static UiPage,
    ttys: Vec<Option<Tty>>,
    /// Pointer events not read yet (`ui::MOUSE`), packed, kept for the program that reads
    /// them; and who waits for one.
    mice: VecDeque<u64>,
    mouse_client: Option<usize>,
    mouse_reader: Option<(u64, Later)>,
    /// Calls that wait (ADR-50), one per client, and the request being handled (`Job::key`).
    jobs: Vec<Job>,
    asking: [u64; 4],
    /// When the USB interrupt behind the typed bytes not yet delivered came (latency).
    key_t0: Option<u64>,
    /// The same, until the screen shows what the keys changed.
    screen_t0: Option<u64>,
    /// Measurement lines printed so far, per kind (a few of each per boot).
    printed: Vec<(&'static str, u32)>,
    /// Test builds: METRIC lines for latencies (`init` passes "metrics").
    metrics: bool,
    /// The screen; `None`: serial console only.
    display: Option<Display>,
    /// Output bytes of an escape sequence the console's terminal is reading, held back from
    /// the UART until it ends (a cursor position report answered here must not reach a
    /// serial terminal, which would answer too).
    held: Vec<u8>,
    /// Pointer buttons last seen.
    buttons: u8,
    drag: Option<Drag>,
    /// The window a press in its content captured, until the buttons are released.
    capture: Option<u32>,
    /// The process `init` was last told has the focus.
    focus_client: Option<usize>,
    next_id: u32,
    /// The desktop's session leader, the requests it has not read yet and its waiting read.
    session: Option<usize>,
    requests: VecDeque<u64>,
    request_reader: Option<Later>,
    clipboard: Vec<u8>,
    /// When the user last launched an application (`app_open_us`).
    launch_t0: Option<u64>,
    /// Timers (µs since boot): the taskbar clock, `EV_TICK`.
    next_minute: u64,
    next_tick: u64,
    /// The login screen is skipping an escape sequence (arrow keys and the like).
    esc: bool,
}

/// One line straight to the UART (ui cannot print through itself).
fn log_line(line: &str) {
    // SAFETY: ui owns the PL011 mapped at abi::UART; one more handle to it is just a writer.
    let uart = unsafe { Pl011::new(abi::UART) };
    for &b in line.as_bytes().iter().chain(b"\r\n") {
        uart.put(b);
    }
}

fn init() -> libos::Handle {
    libos::Handle::from_slot(abi::CAP_INIT)
}

/// A pointer event: x | y << 16 (i16) | buttons << 32 | wheel (i8) << 40.
fn pack(x: i32, y: i32, buttons: u8, wheel: i8) -> u64 {
    (x as u16 as u64)
        | (y as u16 as u64) << 16
        | (buttons as u64) << 32
        | (wheel as u8 as u64) << 40
}

/// A USB pointer position scaled to a `size` screen.
fn scale(m: &usb_hid::Mouse, max: (u32, u32), size: (usize, usize)) -> (i32, i32) {
    let s = |v: u32, max: u32, size: usize| {
        (v.min(max) as u64 * (size as u64 - 1) / max.max(1) as u64) as i32
    };
    (s(m.x, max.0, size.0), s(m.y, max.1, size.1))
}

/// Up to 128 bytes at the start of the client's session region, as text.
fn shm_text(badge: u64, len: usize) -> String {
    String::from_utf8_lossy(&server::shm(badge)[..len.min(128)]).into_owned()
}

impl Ui {
    fn uart_put(&self, b: u8) {
        if b == b'\n' {
            self.uart.put(b'\r');
        }
        self.uart.put(b);
    }

    /// One byte of output to terminal `tty`: the console goes to the UART and the screen's
    /// console; a Terminal window's to its cells.
    fn put(&mut self, tty: usize, b: u8) {
        if let Some(Some(t)) = self.ttys.get_mut(tty)
            && let Some(p) = t.pty.as_mut()
        {
            // shortcut: output beyond PTY_BUFFER drops the oldest bytes instead of making the
            // writer wait; a master (sshd) that keeps up never sees it.
            if p.out.len() >= abi::ui::PTY_BUFFER {
                p.out.pop_front();
                p.dropped += 1;
            }
            p.out.push_back(b);
            if p.armed {
                p.armed = false;
                server::ready(t.owner as u64);
            }
            return;
        }
        if tty != 0 {
            if let Some(d) = self.display.as_mut()
                && let Some(w) = d.windows.iter_mut().find(|w| w.tty() == Some(tty))
                && let Content::Term { term, .. } = &mut w.content
            {
                term.feed(b);
            }
            return;
        }
        let Some(d) = self.display.as_mut() else {
            return self.uart_put(b);
        };
        d.term.feed(b);
        if d.term.idle() && self.held.is_empty() {
            return self.uart_put(b);
        }
        self.held.push(b);
        if d.term.idle() || self.held.len() >= 64 {
            let held = core::mem::take(&mut self.held);
            if !d.term.swallowed {
                held.iter().for_each(|&b| self.uart_put(b));
            }
        }
    }

    fn screen_size(&self) -> (usize, usize) {
        self.display
            .as_ref()
            .map_or((display::DEFAULT_WIDTH, display::DEFAULT_HEIGHT), |d| {
                (d.width, d.height)
            })
    }

    /// Shows on the screen what the terminals changed; answers they owe become input.
    fn refresh(&mut self, ctx: &mut Ctx) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        let mut replies = Vec::new();
        replies.push((0, core::mem::take(&mut d.term.replies)));
        let mut drawn = d.refresh_console();
        let mut opened = false;
        for i in 0..d.windows.len() {
            if let Content::Term { tty, term } = &mut d.windows[i].content {
                replies.push((*tty, core::mem::take(&mut term.replies)));
            }
            if d.refresh_window(i) {
                drawn = true;
                if !d.windows[i].shown {
                    d.windows[i].shown = true;
                    opened = true;
                }
            }
        }
        if opened {
            self.opened();
        }
        if drawn && let Some(t0) = self.screen_t0.take() {
            self.metric("usb_key_to_screen_us", t0);
        }
        for (tty, bytes) in replies {
            if !bytes.is_empty() {
                bytes.into_iter().for_each(|b| self.input(tty, b));
                self.deliver(ctx, tty);
            }
        }
    }

    /// A window just showed its first frame: the time since the user launched it.
    fn opened(&mut self) {
        if let Some(t0) = self.launch_t0.take() {
            self.metric("app_open_us", t0);
        }
    }

    fn metric(&mut self, what: &'static str, t0: u64) {
        if !self.metrics {
            return;
        }
        let n = match self.printed.iter_mut().find(|(w, _)| *w == what) {
            Some((_, n)) => n,
            None => {
                self.printed.push((what, 0));
                &mut self.printed.last_mut().unwrap().1
            }
        };
        if *n < 20 {
            *n += 1;
            log_line(&format!(
                "METRIC {what}={}",
                usb::now_us().saturating_sub(t0)
            ));
        }
    }

    fn foreground(&self, tty: usize) -> u64 {
        self.page.foreground[tty % abi::TTYS].load(Ordering::Acquire) as u64
    }

    fn drain_log(&mut self) {
        let head = self.page.head.load(Ordering::Acquire);
        let mut tail = self.page.tail.load(Ordering::Relaxed);
        while tail != head {
            self.put(0, self.page.ring[tail as usize % abi::UI_RING]);
            tail = tail.wrapping_add(1);
        }
        self.page.tail.store(tail, Ordering::Release);
    }

    /// Raw mode (the shell): every byte, no echo, no editing. Kept in the `UiPage`.
    fn raw(&self, client: u64) -> bool {
        let word = &self.page.raw[(client / 64) as usize % 4];
        client < 256 && word.load(Ordering::Relaxed) & (1 << (client % 64)) != 0
    }

    fn set_raw(&self, client: usize, on: bool) {
        if client >= 256 {
            return;
        }
        let (word, bit) = (&self.page.raw[client / 64], 1u64 << (client % 64));
        if on {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// A typed byte for terminal `tty` (line discipline).
    fn input(&mut self, tty: usize, b: u8) {
        let raw = self.raw(self.foreground(tty));
        let Some(t) = self.ttys[tty].as_mut().filter(|t| t.open) else {
            return;
        };
        if raw {
            if t.input.len() < INPUT {
                t.input.push(b);
            }
            return;
        }
        if b == 0x03 {
            // Ctrl+C in line mode: init ends the terminal's foreground program (never the
            // console's shell).
            (t.input, t.lines) = (Vec::new(), 0);
            for c in b"^C\n" {
                self.put(tty, *c);
            }
            let _ = init().control(abi::init::INTERRUPT, tty as u64);
            return;
        }
        let editing = t.input.last().is_some_and(|&c| c != b'\n');
        match b {
            b'\r' | b'\n' if t.input.len() < INPUT => {
                t.input.push(b'\n');
                t.lines += 1;
                self.put(tty, b'\n');
            }
            // Ctrl+D on an empty line: a line of just 0x04, which programs take as the end of
            // input (`nc`; on a Linux tty it ends the input too).
            0x04 if !editing && t.input.len() + 2 < INPUT => {
                t.input.extend_from_slice(&[0x04, b'\n']);
                t.lines += 1;
                for c in b"^D\n" {
                    self.put(tty, *c);
                }
            }
            0x08 | 0x7f if editing => {
                t.input.pop();
                for c in [0x08, b' ', 0x08] {
                    self.put(tty, c);
                }
            }
            // Keep one byte for the newline that ends the line.
            0x20..=0x7e if t.input.len() + 1 < INPUT => {
                t.input.push(b);
                self.put(tty, b);
            }
            _ => {}
        }
    }

    /// Hands the oldest finished line (raw: every byte) to terminal `tty`'s foreground
    /// program if it is waiting for one.
    fn deliver(&mut self, _ctx: &mut Ctx, tty: usize) {
        let fg = self.foreground(tty);
        let raw = self.raw(fg);
        let Some(t) = self.ttys[tty].as_mut() else {
            return;
        };
        let Some((badge, token, offset, max)) = t.reader else {
            return;
        };
        if ipc::badge_client(badge) != fg {
            return;
        }
        let n = if raw {
            if t.input.is_empty() {
                return;
            }
            let n = t.input.len().min(max);
            server::shm(badge)[offset..offset + n].copy_from_slice(&t.input[..n]);
            t.input.drain(..n);
            // Lines typed ahead for a program in line mode may have been read raw here.
            t.lines = t.input.iter().filter(|&&b| b == b'\n').count();
            n
        } else {
            if t.lines == 0 {
                return;
            }
            let Some(end) = t.input.iter().position(|&b| b == b'\n') else {
                t.lines = 0;
                return;
            };
            let n = end.min(max);
            server::shm(badge)[offset..offset + n].copy_from_slice(&t.input[..n]);
            t.input.drain(..=end);
            t.lines -= 1;
            n
        };
        t.reader = None;
        finish(&mut self.jobs, token, Response::ok(n as u64));
        self.latency("usb_key_latency_us");
    }

    fn deliver_all(&mut self, ctx: &mut Ctx) {
        for tty in 0..abi::TTYS {
            self.deliver(ctx, tty);
            let armed = self.ttys[tty].as_ref().and_then(|t| t.armed);
            if let Some(client) = armed
                && self.stdin_ready(tty, client) != 0
            {
                server::ready(client);
                self.ttys[tty].as_mut().unwrap().armed = None;
            }
        }
    }

    /// What terminal `tty`'s stdin is ready for, for `client` (`poll::*`): a line (a key in raw
    /// mode) for its foreground program; `HUP` once the window closed. Writes never wait.
    fn stdin_ready(&self, tty: usize, client: u64) -> u64 {
        use abi::poll::{HUP, READ, WRITE};
        let Some(t) = self.ttys.get(tty).and_then(Option::as_ref) else {
            return HUP;
        };
        if !t.open {
            return READ | HUP;
        }
        let input = if self.raw(client) {
            !t.input.is_empty()
        } else {
            t.lines > 0
        };
        WRITE
            | if input && self.foreground(tty) == client {
                READ
            } else {
                0
            }
    }

    /// Processes that ended (`UiPage::ended`, set by `init`): their raw mode, pending reads,
    /// windows and terminals go, so a new process reusing the index starts clean.
    /// The client's waiting call, if `key` is the same request asked again: its result, or
    /// `Pending` still. Another request gives it up, and frees what it waited in.
    fn answer(&mut self, client: u64, key: [u64; 4]) -> Option<Response> {
        let i = self.jobs.iter().position(|j| j.client == client)?;
        if self.jobs[i].key == key {
            let r = self.jobs[i].result;
            if r.is_some() {
                self.jobs.remove(i);
            }
            return Some(r.unwrap_or(Response::err(Status::Pending)));
        }
        self.jobs.remove(i);
        self.forget_waiter(client);
        None
    }

    /// Whatever `client` waits in (a read, the mouse, the next request, a question) is free.
    fn forget_waiter(&mut self, client: u64) {
        let mine = |l: &Later| ipc::badge_client(l.0) == client;
        for t in self.ttys.iter_mut().flatten() {
            if t.reader.as_ref().is_some_and(|r| mine(&r.1)) {
                t.reader = None;
            }
        }
        if self.mouse_reader.as_ref().is_some_and(|r| mine(&r.1)) {
            self.mouse_reader = None;
        }
        if self.request_reader.as_ref().is_some_and(mine) {
            self.request_reader = None;
        }
        if let Some(d) = self.display.as_mut() {
            for w in &mut d.windows {
                if w.reader.as_ref().is_some_and(mine) {
                    w.reader = None;
                }
            }
            if d.greeter.asker.as_ref().is_some_and(|a| mine(&a.1)) {
                d.greeter.asker = None;
            }
        }
    }

    fn forget_ended(&mut self, ctx: &mut Ctx) {
        let mut changed = false;
        for (w, word) in self.page.ended.iter().enumerate() {
            let mut bits = word.swap(0, Ordering::AcqRel);
            while bits != 0 {
                let client = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                self.jobs.retain(|j| j.client != client as u64);
                self.client_ended(ctx, client);
                changed = true;
            }
        }
        if changed {
            self.focus_changed();
        }
    }

    fn client_ended(&mut self, ctx: &mut Ctx, client: usize) {
        self.set_raw(client, false);
        // Their reply caps died with them; responding only frees the slots.
        for t in self.ttys.iter_mut().flatten() {
            if let Some((badge, token, _, _)) = t.reader
                && ipc::badge_client(badge) as usize == client
            {
                finish(&mut self.jobs, token, Response::err(Status::Closed));
                t.reader = None;
            }
        }
        if let Some((badge, token)) = self.mouse_reader
            && ipc::badge_client(badge) as usize == client
        {
            finish(&mut self.jobs, token, Response::err(Status::Closed));
            self.mouse_reader = None;
        }
        if self.mouse_client == Some(client) {
            self.mouse_client = None;
            self.mice.clear();
        }
        // Its terminals close with it.
        for tty in 1..abi::TTYS {
            if self.ttys[tty].as_ref().is_some_and(|t| t.owner == client) {
                self.close_tty(ctx, tty);
                self.ttys[tty] = None;
            }
        }
        if let Some(d) = self.display.as_mut() {
            // Its surface memory is already gone: it must not be drawn again.
            while let Some(i) = d.windows.iter().position(|w| w.client == client) {
                if let Some(token) = d.remove(i).reader {
                    finish(&mut self.jobs, token, Response::err(Status::Closed));
                }
            }
            if let Some((badge, token)) = d.greeter.asker
                && ipc::badge_client(badge) as usize == client
            {
                finish(&mut self.jobs, token, Response::err(Status::Closed));
                d.greeter.asker = None;
            }
        }
        if self.session == Some(client) {
            self.leave_desktop(ctx);
        }
        if self.focus_client == Some(client) {
            self.focus_client = None;
        }
    }

    /// Terminal `tty`'s window was closed (or its opener ended): it no longer reads or writes.
    fn close_tty(&mut self, _ctx: &mut Ctx, tty: usize) {
        if let Some(t) = self.ttys[tty].as_mut() {
            t.open = false;
            if let Some((_, token, _, _)) = t.reader.take() {
                finish(&mut self.jobs, token, Response::err(Status::Closed));
            }
        }
        if let Some(d) = self.display.as_mut()
            && let Some(i) = d.windows.iter().position(|w| w.tty() == Some(tty))
        {
            d.remove(i);
        }
    }

    /// USB interrupt to the event in the reader's hands, for the first events.
    fn latency(&mut self, what: &'static str) {
        if let Some(t0) = self.key_t0.take() {
            self.metric(what, t0);
        }
    }

    /// Tells `init` which program's window has the focus (ADR-14), and draws the title bars
    /// and taskbar that show it.
    fn focus_changed(&mut self) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        let top = d.focused().map(|i| d.windows[i].client);
        if top != self.focus_client {
            self.focus_client = top;
            if let Some(c) = top {
                let _ = init().control(abi::init::FOCUS, c as u64);
            }
        }
    }

    /// The taskbar or its menu is in use: no program keeps the focus boost, so a focused
    /// program that spins cannot keep the session from starting what the user picks.
    fn unfocus(&mut self) {
        if self.focus_client.take().is_some() {
            let _ = init().control(abi::init::FOCUS, u64::MAX);
        }
    }

    fn window_index(&self, id: u32) -> Option<usize> {
        self.display
            .as_ref()?
            .windows
            .iter()
            .position(|w| w.id == id)
    }

    /// Puts window `i` on top (shown), redrawing it and the window it covered.
    fn raise(&mut self, i: usize) -> usize {
        let Some(d) = self.display.as_mut() else {
            return i;
        };
        let before = d.focused();
        let mut w = d.windows.remove(i);
        w.minimized = false;
        let frame = w.frame();
        d.windows.push(w);
        let top = d.windows.len() - 1;
        if let Some(b) = before.filter(|&b| b != i) {
            let b = if b > i { b - 1 } else { b };
            let f = d.windows[b].frame();
            d.compose(f);
        }
        d.compose(frame);
        d.compose(d.taskbar());
        self.focus_changed();
        top
    }

    fn push_event(&mut self, _ctx: &mut Ctx, i: usize, ev: u64) {
        let Some(w) = self.display.as_mut().and_then(|d| d.windows.get_mut(i)) else {
            return;
        };
        match w.reader.take() {
            Some(token) => finish(&mut self.jobs, token, Response::ok(ev)),
            None => {
                if w.events.len() == 64 {
                    w.events.pop_front();
                }
                w.events.push_back(ev);
            }
        }
    }

    fn push_request(&mut self, _ctx: &mut Ctx, req: u64) {
        match self.request_reader.take() {
            Some(token) => finish(&mut self.jobs, token, Response::ok(req)),
            None => self.requests.push_back(req),
        }
    }

    /// `ui::SURFACE` from `client`: memory from `init` (charged to the client), then the
    /// window goes on top with the focus. Its old surface is replaced (a resize).
    fn new_surface(&mut self, _ctx: &mut Ctx, badge: u64, arg: u64, title_len: usize) -> Response {
        let client = ipc::badge_client(badge) as usize;
        let field = |i: u32| (arg >> (16 * i)) as u16;
        let (w, h) = (field(0) as i32, field(1) as i32);
        let len = w as usize * h as usize * 4;
        if w == 0 || h == 0 || abi::surface_offset(len) + len > abi::SURFACE_MAX {
            return Response::err(Status::TooLarge);
        }
        let title = shm_text(badge, title_len);
        let next_id = self.next_id;
        let Some(d) = self.display.as_mut() else {
            return Response::err(Status::NotFound);
        };
        let old = d
            .windows
            .iter()
            .position(|w| w.client == client && w.tty().is_none());
        // The old surface's memory goes now (init frees it): it must not be drawn again.
        let old = old.map(|i| d.windows.remove(i));
        if let Some(o) = &old {
            d.compose(o.frame());
        }
        if let Err(e) = init().call(Op::Control, abi::init::SURFACE, client as u64, len as u64) {
            if let Some(token) = old.and_then(|o| o.reader) {
                finish(&mut self.jobs, token, Response::err(Status::Closed));
            }
            d.compose(d.taskbar());
            return Response::err(match e {
                libos::Error::NoMemory => Status::NoMemory,
                _ => Status::TooLarge,
            });
        }
        let (x, y) = (field(2), field(3));
        let rect = match (&old, x == abi::ui::AUTO) {
            (Some(o), true) => Rect::new(o.rect.x, o.rect.y, w, h),
            (None, true) => d.place(w, h),
            _ => Rect::new(x as i32, y as i32, w, h),
        };
        let window = match old {
            Some(mut o) => {
                o.rect = rect;
                o.title = if title.is_empty() { o.title } else { title };
                o
            }
            None => {
                self.next_id += 1;
                Window {
                    id: next_id,
                    client,
                    title,
                    rect,
                    content: Content::Surface,
                    minimized: false,
                    events: VecDeque::new(),
                    reader: None,
                    ticks: false,
                    closing: None,
                    stuck: false,
                    shown: false,
                }
            }
        };
        // The window that had the focus loses it: its title bar is drawn again.
        if let Some(f) = d.focused().map(|i| d.windows[i].frame()) {
            d.windows.push(window);
            d.compose(f);
        } else {
            d.windows.push(window);
        }
        let i = d.windows.len() - 1;
        self.raise(i);
        Response::ok(0)
    }

    /// Requests on a surface handle: `read` (the next event), `control` `DAMAGE` / `TICKS`,
    /// `close`.
    fn surface_request(&mut self, _ctx: &mut Ctx, badge: u64, req: &Request) -> Reply {
        let client = ipc::badge_client(badge) as usize;
        let Some(d) = self.display.as_mut() else {
            return Reply::Now(Response::err(Status::BadHandle));
        };
        let Some(i) = d
            .windows
            .iter()
            .position(|w| w.client == client && w.tty().is_none())
        else {
            return Reply::Now(Response::err(Status::BadHandle));
        };
        match req.op {
            Op::Read => {
                let w = &mut d.windows[i];
                if let Some(ev) = w.events.pop_front() {
                    return Reply::Now(Response::ok(ev));
                }
                if w.reader.is_some() {
                    return Reply::Now(Response::err(Status::WouldBlock));
                }
                let token = later(&mut self.jobs, self.asking, badge);
                w.reader = Some(token);
                Reply::Now(Response::err(Status::Pending))
            }
            Op::Control if req.handle == abi::ui::DAMAGE => {
                let a = req.offset;
                let field = |i: u32| (a >> (16 * i)) as u16 as i32;
                let w = &mut d.windows[i];
                let s = w.rect;
                let first = !w.shown;
                w.shown = true;
                if !w.minimized {
                    let r = Rect::new(s.x + field(0), s.y + field(1), field(2), field(3));
                    d.compose(r.intersect(s));
                }
                if first {
                    self.opened();
                }
                Reply::Now(Response::ok(0))
            }
            Op::Control if req.handle == abi::ui::TICKS => {
                d.windows[i].ticks = req.offset != 0;
                self.arm();
                Reply::Now(Response::ok(0))
            }
            Op::Close => {
                if let Some(token) = d.remove(i).reader {
                    finish(&mut self.jobs, token, Response::err(Status::Closed));
                }
                let _ = init().call(Op::Control, abi::init::SURFACE, client as u64, 0);
                self.focus_changed();
                Reply::Now(Response::ok(0))
            }
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    /// `ui::PTY_OPEN`: a terminal with no window; the caller is its master.
    fn open_pty(&mut self, badge: u64, uid: u64) -> Response {
        let (client, me) = (ipc::badge_client(badge) as usize, ipc::badge_uid(badge));
        if uid != me && me != 0 {
            return Response::err(Status::NotPermitted);
        }
        let Some(tty) = (1..abi::TTYS).find(|&t| self.ttys[t].is_none()) else {
            return Response::err(Status::TooLarge);
        };
        let mut t = Tty::new(client, uid);
        t.pty = Some(Pty::default());
        self.ttys[tty] = Some(t);
        Response::ok(tty as u64)
    }

    /// The master side of a pseudo-terminal: only its owner may use it.
    fn pty_request(
        &mut self,
        ctx: &mut Ctx,
        badge: u64,
        code: u64,
        tty: usize,
        len: usize,
    ) -> Response {
        let client = ipc::badge_client(badge) as usize;
        let owned = self
            .ttys
            .get(tty)
            .and_then(Option::as_ref)
            .is_some_and(|t| t.owner == client && t.pty.is_some());
        if !owned {
            return Response::err(Status::BadHandle);
        }
        match code {
            abi::ui::PTY_WRITE => {
                let n = len.min(abi::SHM_UI_SIZE);
                let typed = server::shm(badge)[..n].to_vec();
                for b in typed {
                    self.input(tty, b);
                }
                self.deliver_all(ctx);
                self.refresh(ctx);
                Response::ok(n as u64)
            }
            abi::ui::PTY_READ => {
                let p = self.ttys[tty].as_mut().unwrap().pty.as_mut().unwrap();
                if p.out.is_empty() {
                    return Response::err(Status::WouldBlock);
                }
                let n = p.out.len().min(len).min(abi::SHM_UI_SIZE);
                for (o, b) in server::shm(badge)[..n].iter_mut().zip(p.out.drain(..n)) {
                    *o = b;
                }
                Response::ok(n as u64)
            }
            abi::ui::PTY_ARM => {
                let p = self.ttys[tty].as_mut().unwrap().pty.as_mut().unwrap();
                let ready = if p.out.is_empty() { 0 } else { abi::poll::READ };
                p.armed = ready == 0;
                Response::ok(ready)
            }
            _ => {
                self.close_tty(ctx, tty);
                self.ttys[tty] = None;
                Response::ok(0)
            }
        }
    }

    /// `ui::TTY_OPEN`: a Terminal window, and the terminal behind it.
    fn open_tty(&mut self, badge: u64, title_len: usize) -> Response {
        let (client, uid) = (ipc::badge_client(badge) as usize, ipc::badge_uid(badge));
        let title = shm_text(badge, title_len);
        let Some(tty) = (1..abi::TTYS).find(|&t| self.ttys[t].is_none()) else {
            return Response::err(Status::TooLarge);
        };
        let id = self.next_id;
        let Some(d) = self.display.as_mut() else {
            return Response::err(Status::NotFound);
        };
        self.next_id += 1;
        self.ttys[tty] = Some(Tty::new(client, uid));
        let (w, h) = (
            (TERM_COLS * CELL_W) as i32 + 8,
            (TERM_ROWS * CELL_H) as i32 + 4,
        );
        let rect = d.place(w, h);
        let before = d.focused().map(|i| d.windows[i].frame());
        d.windows.push(Window {
            id,
            client,
            title,
            rect,
            content: Content::Term {
                tty,
                term: Term::new(TERM_COLS, TERM_ROWS),
            },
            minimized: false,
            events: VecDeque::new(),
            reader: None,
            ticks: false,
            closing: None,
            stuck: false,
            shown: false,
        });
        if let Some(f) = before {
            d.compose(f);
        }
        let i = d.windows.len() - 1;
        self.raise(i);
        Response::ok(tty as u64)
    }

    /// `ui::DESKTOP` from a session leader: its user's name and menu, then the desktop.
    fn enter_desktop(&mut self, ctx: &mut Ctx, badge: u64, len: usize) -> Response {
        let client = ipc::badge_client(badge) as usize;
        if self.session.is_some_and(|s| s != client) {
            return Response::err(Status::Exists);
        }
        let text = String::from_utf8_lossy(&server::shm(badge)[..len.min(4096)]).into_owned();
        let Some(d) = self.display.as_mut() else {
            return Response::err(Status::NotFound);
        };
        let mut lines = text.lines();
        d.user = String::from(lines.next().unwrap_or("").trim());
        d.menu = lines
            .map(|l| String::from(l.trim()))
            .filter(|l| !l.is_empty())
            .collect();
        d.mode = Mode::Desktop;
        d.popup = Popup::None;
        d.greeter = Default::default();
        self.session = Some(client);
        self.next_minute = 0;
        self.timers_due(ctx);
        if let Some(d) = self.display.as_mut() {
            d.compose(d.screen());
        }
        Response::ok(0)
    }

    fn leave_desktop(&mut self, _ctx: &mut Ctx) {
        self.session = None;
        self.requests.clear();
        if let Some(token) = self.request_reader.take() {
            finish(&mut self.jobs, token, Response::err(Status::Closed));
        }
        if let Some(d) = self.display.as_mut()
            && d.mode == Mode::Desktop
        {
            // `login` asks for the next user at once.
            d.mode = Mode::Login;
            d.popup = Popup::None;
            d.greeter = Default::default();
            d.compose(d.screen());
        }
    }

    /// `ui::ASK` from `login`: the login screen asks for one field.
    fn ask(&mut self, ctx: &mut Ctx, badge: u64, secret: bool, len: usize) -> Reply {
        if ipc::badge_uid(badge) != 0 {
            return Reply::Now(Response::err(Status::NotPermitted));
        }
        let text = shm_text(badge, len);
        let Some(d) = self.display.as_mut() else {
            return Reply::Now(Response::err(Status::NotFound));
        };
        if d.greeter.asker.is_some() {
            return Reply::Now(Response::err(Status::WouldBlock));
        }
        let token = later(&mut self.jobs, self.asking, badge);
        let (label, message) = text.split_once('\n').unwrap_or((&text, ""));
        let g = &mut d.greeter;
        (g.label, g.message, g.secret) = (label.into(), message.into(), secret);
        g.text.clear();
        if !secret {
            g.user.clear();
        }
        g.asker = Some((badge, token));
        self.esc = false;
        if d.mode != Mode::Desktop {
            d.mode = Mode::Login;
        }
        d.compose(d.screen());
        // What was typed before the question (a fast typist, or a test) answers it.
        if let Some(t) = self.ttys[0].as_mut() {
            let early = core::mem::take(&mut t.input);
            t.lines = 0;
            for b in early {
                self.greeter_key(ctx, b);
            }
        }
        Reply::Now(Response::err(Status::Pending))
    }

    /// A typed byte on the login screen. Names are echoed to the serial port, so a serial
    /// console logs in as before; secrets are not.
    fn greeter_key(&mut self, _ctx: &mut Ctx, b: u8) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        let g = &mut d.greeter;
        if self.esc {
            self.esc = !(b.is_ascii_alphabetic() || b == b'~');
            return;
        }
        match b {
            0x1b => self.esc = true,
            b'\r' | b'\n' => {
                if let Some((badge, token)) = g.asker.take() {
                    let n = g.text.len().min(abi::SHM_UI_SIZE);
                    server::shm(badge)[..n].copy_from_slice(&g.text.as_bytes()[..n]);
                    finish(&mut self.jobs, token, Response::ok(n as u64));
                    if !g.secret {
                        g.user = core::mem::take(&mut g.text);
                    }
                    g.text.clear();
                    g.message.clear();
                    self.uart_put(b'\n');
                }
            }
            0x7f | 0x08 => {
                if g.text.pop().is_some() && !g.secret {
                    for c in [0x08, b' ', 0x08] {
                        self.uart.put(c);
                    }
                }
            }
            0x03 => g.text.clear(),
            0x20..=0x7e if g.text.len() < 64 => {
                g.text.push(b as char);
                if !g.secret {
                    self.uart.put(b);
                }
            }
            _ => {}
        }
        if let Some(d) = self.display.as_mut() {
            d.compose(d.login_panel());
        }
    }

    /// `ui::MODE`: a new screen size; on failure the old one is set again.
    fn set_mode(&mut self, arg: u64) -> Response {
        let (w, h) = ((arg & 0xffff) as usize, (arg >> 16 & 0xffff) as usize);
        let Some(d) = self.display.as_mut() else {
            return Response::err(Status::NotFound);
        };
        if w < abi::ui::MIN_WIDTH as usize
            || h < abi::ui::MIN_HEIGHT as usize
            || w * h * 4 + abi::PAGE > abi::FRAMEBUFFER_MAX
        {
            return Response::err(Status::TooLarge);
        }
        if (w, h) == (d.width, d.height) {
            return Response::ok(0);
        }
        let old = (d.width, d.height);
        match d.set_mode(w, h) {
            Ok(()) => Response::ok(0),
            Err(e) => {
                log_line(&format!("ui: {e}"));
                if let Err(e) = d.set_mode(old.0, old.1) {
                    log_line(&format!("ui: {e}; serial console only"));
                    self.display = None;
                }
                Response::err(Status::NoMemory)
            }
        }
    }

    /// A pointer event: the pointer moves on the screen, the desktop or the surface with the
    /// focus gets it, and `ui::MOUSE`.
    fn mouse(&mut self, ctx: &mut Ctx, m: usb_hid::Mouse, max: (u32, u32), t0: u64) {
        let (x, y) = scale(&m, max, self.screen_size());
        let (old, now) = (self.buttons, m.buttons);
        self.buttons = now;
        if let Some(d) = self.display.as_mut() {
            d.move_pointer(x, y);
            match d.mode {
                Mode::Desktop => self.desktop_pointer(ctx, x, y, old, now, m.wheel),
                Mode::Console => self.console_pointer(ctx, x, y, old, now, m.wheel),
                Mode::Login => {}
            }
            self.metric("usb_pointer_to_screen_us", t0);
        }
        let ev = pack(x, y, m.buttons, m.wheel);
        if let Some((_, token)) = self.mouse_reader.take() {
            finish(&mut self.jobs, token, Response::ok(ev));
            self.key_t0 = Some(t0);
            self.latency("usb_mouse_latency_us");
            return;
        }
        // Kept only for a program that reads them (not the desktop's clicks of before).
        if self.mouse_client.is_none() {
            return;
        }
        if self.mice.len() == 64 {
            self.mice.pop_front();
        }
        self.mice.push_back(ev);
    }

    /// earlier without a desktop: a press raises the surface under the pointer; the top
    /// surface gets every event.
    fn console_pointer(&mut self, ctx: &mut Ctx, x: i32, y: i32, old: u8, now: u8, wheel: i8) {
        let Some(d) = self.display.as_ref() else {
            return;
        };
        if now & !old != 0
            && let Some(i) = d.windows.iter().rposition(|w| w.rect.contains(x, y))
        {
            self.raise(i);
        }
        let Some(d) = self.display.as_ref() else {
            return;
        };
        if let Some(i) = d.focused() {
            let r = d.windows[i].rect;
            self.push_event(ctx, i, pack(x - r.x, y - r.y, now, wheel));
        }
    }

    fn desktop_pointer(&mut self, ctx: &mut Ctx, x: i32, y: i32, old: u8, now: u8, wheel: i8) {
        let pressed = now & !old;
        let released = old & !now;
        if let Some(drag) = self.drag {
            self.drag_to(ctx, drag, x, y, released & 1 != 0);
            return;
        }
        if pressed & 1 != 0 && self.desktop_press(ctx, x, y) {
            return;
        }
        let Some(d) = self.display.as_ref() else {
            return;
        };
        // The window under a press in its content keeps the pointer until release.
        if pressed != 0
            && self.capture.is_none()
            && let Some(i) = d.window_at(x, y)
            && d.windows[i].rect.contains(x, y)
            && d.windows[i].tty().is_none()
        {
            self.capture = Some(d.windows[i].id);
        }
        let target = match self.capture {
            Some(id) => self.window_index(id),
            None => d
                .focused()
                .filter(|&i| d.windows[i].rect.contains(x, y) && d.windows[i].tty().is_none()),
        };
        if let Some(i) = target {
            let r = self.display.as_ref().unwrap().windows[i].rect;
            self.push_event(
                ctx,
                i,
                EV_POINTER << 56 | pack(x - r.x, y - r.y, now, wheel),
            );
        }
        if now == 0 {
            self.capture = None;
        }
    }

    /// A left press on the desktop: taskbar, menus, title bars. Whether it was taken.
    fn desktop_press(&mut self, ctx: &mut Ctx, x: i32, y: i32) -> bool {
        let Some(d) = self.display.as_mut() else {
            return false;
        };
        if d.popup != Popup::None {
            let hit = d.popup_items().iter().position(|r| r.contains(x, y));
            let area = d.popup_rect();
            let popup = d.popup;
            d.popup = Popup::None;
            d.compose(area);
            d.compose(d.taskbar());
            if let Some(i) = hit {
                self.activate(ctx, popup, i);
            }
            return true;
        }
        if d.taskbar().contains(x, y) {
            self.unfocus();
            let d = self.display.as_mut().unwrap();
            if d.apps_button().contains(x, y) {
                d.popup = Popup::Apps(0);
            } else if d.power_button().contains(x, y) {
                d.popup = Popup::Power(0);
            } else if let Some((_, i)) =
                d.task_buttons().into_iter().find(|(r, _)| r.contains(x, y))
            {
                if d.windows[i].minimized || d.focused() != Some(i) {
                    self.raise(i);
                } else {
                    self.minimize(i);
                }
                return true;
            }
            d.compose(d.popup_rect());
            d.compose(d.taskbar());
            return true;
        }
        let Some(i) = d.window_at(x, y) else {
            return true;
        };
        let i = self.raise(i);
        let d = self.display.as_mut().unwrap();
        let w = &d.windows[i];
        let id = w.id;
        if w.close_button().contains(x, y) {
            self.close_window(ctx, i);
        } else if w.minimize_button().contains(x, y) {
            self.minimize(i);
        } else if w.grip().contains(x, y) {
            self.drag = Some(Drag::Resize { id });
        } else if w.in_title(x, y) {
            self.drag = Some(Drag::Move {
                id,
                dx: x - w.rect.x,
                dy: y - w.rect.y,
            });
        } else {
            return false;
        }
        true
    }

    fn drag_to(&mut self, ctx: &mut Ctx, drag: Drag, x: i32, y: i32, done: bool) {
        let id = match drag {
            Drag::Move { id, .. } | Drag::Resize { id } => id,
        };
        if done {
            self.drag = None;
        }
        let Some(i) = self.window_index(id) else {
            self.drag = None;
            return;
        };
        let d = self.display.as_mut().unwrap();
        let (sw, sh) = (d.width as i32, d.height as i32 - TASKBAR_H);
        let w = &mut d.windows[i];
        match drag {
            Drag::Move { dx, dy, .. } => {
                let t0 = usb::now_us();
                let before = w.frame();
                w.rect.x = (x - dx).clamp(80 - w.rect.w, sw - 80);
                w.rect.y = (y - dy).clamp(TITLE_H + 1, sh - 10);
                let after = w.frame();
                d.compose(before);
                d.compose(after);
                self.metric("window_move_us", t0);
            }
            Drag::Resize { .. } if done => {
                let (nw, nh) = ((x - w.rect.x).max(200), (y - w.rect.y).max(120));
                let before = w.frame();
                match &mut w.content {
                    Content::Term { term, .. } => {
                        let cols = ((nw - 8) as usize / CELL_W).max(20);
                        let rows = ((nh - 4) as usize / CELL_H).max(5);
                        term.resize(cols, rows);
                        w.rect.w = (cols * CELL_W) as i32 + 8;
                        w.rect.h = (rows * CELL_H) as i32 + 4;
                        let after = w.frame();
                        d.compose(before);
                        d.compose(after);
                    }
                    Content::Surface => {
                        let ev = EV_RESIZE << 56 | nw as u64 | (nh as u64) << 16;
                        self.push_event(ctx, i, ev);
                    }
                }
            }
            Drag::Resize { .. } => {}
        }
    }

    fn minimize(&mut self, i: usize) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        d.windows[i].minimized = true;
        let f = d.windows[i].frame();
        d.compose(f);
        if let Some(top) = d.focused() {
            let f = d.windows[top].frame();
            d.compose(f);
        }
        d.compose(d.taskbar());
        self.focus_changed();
    }

    /// The × of window `i`: a Terminal closes; a program is asked to (`EV_CLOSE`), and ended
    /// if it already ignored that for 3 s and the user insists.
    fn close_window(&mut self, ctx: &mut Ctx, i: usize) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        let w = &mut d.windows[i];
        if let Some(tty) = w.tty() {
            self.close_tty(ctx, tty);
            self.focus_changed();
            return;
        }
        if w.stuck {
            let _ = init().control(abi::init::END, w.client as u64);
            return;
        }
        if w.closing.is_none() {
            w.closing = Some(usb::now_us());
        }
        self.push_event(ctx, i, EV_CLOSE << 56);
        self.arm();
    }

    /// A menu entry chosen.
    fn activate(&mut self, ctx: &mut Ctx, popup: Popup, i: usize) {
        let req = match (popup, i) {
            (Popup::Apps(_), i) => {
                self.launch_t0 = Some(usb::now_us());
                abi::ui::REQ_LAUNCH | (i as u64) << 8
            }
            (Popup::Power(_), 0) => abi::ui::REQ_LOGOUT,
            (Popup::Power(_), 1) => abi::ui::REQ_REBOOT,
            // Power off as the power button does: fs writes its cache back, then off.
            (Popup::Power(_), _) => {
                let _ = init().control(abi::init::POWER_BUTTON, 0);
                return;
            }
            (Popup::None, _) => return,
        };
        self.push_request(ctx, req);
    }

    /// Bytes from the USB keyboard on the desktop: shortcuts, the open menu, else the window
    /// with the focus (a Terminal's terminal, or the program's `EV_KEY`s).
    fn desktop_keys(&mut self, ctx: &mut Ctx, bytes: &[u8]) {
        let Some(d) = self.display.as_mut() else {
            return;
        };
        match bytes {
            // Alt+Tab: the next window.
            b"\x1b\t" => {
                if d.windows.len() > 1 {
                    if let Some(f) = d.focused() {
                        let w = d.windows.remove(f);
                        d.windows.insert(0, w);
                    }
                    let last = d.windows.len() - 1;
                    d.windows[last].minimized = false;
                    d.compose(d.screen());
                    self.focus_changed();
                }
                return;
            }
            // Alt+F4: close the window with the focus.
            b"\x1b\x1bOS" => {
                if let Some(f) = d.focused() {
                    self.close_window(ctx, f);
                }
                return;
            }
            // Alt+M: the application menu.
            b"\x1bm" => {
                self.unfocus();
                let d = self.display.as_mut().unwrap();
                d.popup = match d.popup {
                    Popup::None => Popup::Apps(0),
                    _ => Popup::None,
                };
                let area = Rect::new(0, 0, 300, d.height as i32);
                d.compose(area);
                d.compose(d.taskbar());
                return;
            }
            _ => {}
        }
        if let Popup::Apps(sel) | Popup::Power(sel) = d.popup {
            let n = match d.popup {
                Popup::Apps(_) => d.menu.len(),
                _ => display::POWER_ITEMS.len(),
            };
            let area = d.popup_rect();
            let popup = d.popup;
            let set = |p: Popup, s: usize| match p {
                Popup::Apps(_) => Popup::Apps(s),
                Popup::Power(_) => Popup::Power(s),
                Popup::None => Popup::None,
            };
            match bytes {
                b"\x1b[A" => d.popup = set(popup, (sel + n - 1) % n.max(1)),
                b"\x1b[B" => d.popup = set(popup, (sel + 1) % n.max(1)),
                b"\r" => {
                    d.popup = Popup::None;
                    self.activate(ctx, popup, sel);
                }
                _ => d.popup = Popup::None,
            }
            let d = self.display.as_mut().unwrap();
            d.compose(area);
            d.compose(d.taskbar());
            return;
        }
        let Some(f) = d.focused() else {
            return;
        };
        match d.windows[f].tty() {
            Some(tty) => {
                for &b in bytes {
                    self.input(tty, b);
                }
                self.deliver(ctx, tty);
            }
            None => {
                for (k, &b) in bytes.iter().enumerate() {
                    let last = (k + 1 == bytes.len()) as u64;
                    self.push_event(ctx, f, EV_KEY << 56 | last << 8 | b as u64);
                }
            }
        }
    }

    /// Typed bytes: from the serial port (`usb` false) or the USB keyboard.
    fn keys(&mut self, ctx: &mut Ctx, bytes: &[u8], usb: bool) {
        let mode = self.display.as_ref().map(|d| d.mode);
        let asking = self
            .display
            .as_ref()
            .is_some_and(|d| d.greeter.asker.is_some());
        if mode == Some(Mode::Login) && asking {
            for &b in bytes {
                self.greeter_key(ctx, b);
            }
        } else if mode == Some(Mode::Desktop) && usb {
            self.desktop_keys(ctx, bytes);
        } else {
            for &b in bytes {
                self.input(0, b);
            }
        }
    }

    /// The taskbar clock, `EV_TICK`, and windows that did not close in time.
    fn timers_due(&mut self, ctx: &mut Ctx) {
        let now = usb::now_us();
        let Some(d) = self.display.as_mut() else {
            return;
        };
        if d.mode == Mode::Desktop && now >= self.next_minute {
            let secs = libos::wall_clock().unwrap_or(0);
            d.clock = format!("{:02}:{:02} UTC", secs / 3600 % 24, secs / 60 % 60);
            self.next_minute = now + (60 - secs % 60) * 1_000_000;
            d.compose(d.taskbar());
        }
        if now >= self.next_tick {
            self.next_tick = now + 1_000_000;
            let ticking: Vec<usize> = (0..d.windows.len())
                .filter(|&i| {
                    let w = &d.windows[i];
                    // One unread tick is enough.
                    w.ticks && !w.events.iter().any(|&e| e >> 56 == EV_TICK)
                })
                .collect();
            for i in ticking {
                self.push_event(ctx, i, EV_TICK << 56);
            }
        }
        let d = self.display.as_mut().unwrap();
        for i in 0..d.windows.len() {
            let w = &mut d.windows[i];
            if !w.stuck && w.closing.is_some_and(|t| now >= t + CLOSE_GRACE_US) {
                w.stuck = true;
                let f = w.frame();
                d.compose(f);
            }
        }
        self.arm();
    }

    /// Asks `devices` to wake `ui` for its next timer (`NOTIFY_TIMER`).
    fn arm(&mut self) {
        let Some(d) = self.display.as_ref() else {
            return;
        };
        let mut next = u64::MAX;
        if d.mode == Mode::Desktop {
            next = next.min(self.next_minute);
        }
        if d.windows.iter().any(|w| w.ticks) {
            next = next.min(self.next_tick);
        }
        for w in &d.windows {
            if let Some(t) = w.closing.filter(|_| !w.stuck) {
                next = next.min(t + CLOSE_GRACE_US);
            }
        }
        if next != u64::MAX {
            usb::alarm(next.saturating_sub(usb::now_us()).max(1000));
        }
    }

    /// Input from `usb` (ADR-49): typed bytes and pointer events, each with the
    /// time of the interrupt behind it.
    fn usb_input(&mut self, ctx: &mut Ctx) {
        let mut bytes = Vec::new();
        for e in usb::take() {
            match e {
                usb::Event::Keys(t0, b, n) => {
                    if bytes.is_empty() {
                        self.key_t0 = Some(t0);
                        self.screen_t0 = Some(t0);
                    }
                    bytes.extend_from_slice(&b[..n]);
                }
                usb::Event::Pointer(t0, m, max) => self.mouse(ctx, m, max, t0),
            }
        }
        if !bytes.is_empty() {
            self.keys(ctx, &bytes, true);
        }
    }

    /// Whether `badge` may use its terminal: the console, or an open Terminal of its user.
    fn may_use_tty(&self, badge: u64) -> bool {
        let tty = ipc::badge_tty(badge) as usize;
        let uid = ipc::badge_uid(badge);
        tty == 0
            || self
                .ttys
                .get(tty)
                .and_then(Option::as_ref)
                .is_some_and(|t| t.open && (t.uid == uid || uid == 0))
    }
}

impl Ui {
    fn request_inner(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let (offset, len) = (req.offset as usize, req.len as usize);
        // Reads and writes use the session region; controls carry values in `offset`.
        if matches!(req.op, Op::Read | Op::Write)
            && offset
                .checked_add(len)
                .is_none_or(|end| end > abi::SHM_UI_SIZE)
        {
            return Reply::Now(Response::err(Status::TooLarge));
        }
        if ipc::badge_handle(badge) == abi::ui::SURFACE_HANDLE {
            // A client that ended may still have a window here: drop those first.
            self.forget_ended(ctx);
            return self.surface_request(ctx, badge, &req);
        }
        let stdin = ipc::badge_handle(badge) == STDIN;
        let tty = ipc::badge_tty(badge) as usize;
        let client = ipc::badge_client(badge);
        let terminal_io = matches!(req.op, Op::Read | Op::Write) && req.handle == 0
            || req.op == Op::Control && matches!(req.handle, abi::ui::RAW | abi::ui::PENDING);
        if terminal_io && !self.may_use_tty(badge) {
            return Reply::Now(Response::err(Status::Closed));
        }
        match req.op {
            Op::Write if !stdin => {
                for &b in &server::shm(badge)[offset..offset + len] {
                    self.put(tty, b);
                }
                self.refresh(ctx);
                Reply::Now(Response::ok(len as u64))
            }
            // The clipboard: `write` on stdin adds to it.
            Op::Write => {
                let room = abi::ui::CLIPBOARD_MAX - self.clipboard.len();
                let n = len.min(room);
                self.clipboard
                    .extend_from_slice(&server::shm(badge)[offset..offset + n]);
                Reply::Now(Response::ok(n as u64))
            }
            Op::Read if stdin && req.handle & 0xffff == abi::ui::CLIPBOARD => {
                let from = ((req.handle >> 16) as usize).min(self.clipboard.len());
                let n = (self.clipboard.len() - from).min(len);
                server::shm(badge)[offset..offset + n]
                    .copy_from_slice(&self.clipboard[from..from + n]);
                Reply::Now(Response::ok(n as u64))
            }
            Op::Control if stdin && req.handle == abi::ui::CLIPBOARD => {
                self.clipboard.clear();
                Reply::Now(Response::ok(0))
            }
            Op::Control if stdin && req.handle == abi::ui::CLIPBOARD_LEN => {
                Reply::Now(Response::ok(self.clipboard.len() as u64))
            }
            Op::Control if stdin && req.handle == abi::ui::SURFACE => {
                self.forget_ended(ctx);
                Reply::Now(self.new_surface(ctx, badge, req.offset, len))
            }
            Op::Control if stdin && req.handle == abi::ui::PTY_OPEN => {
                self.forget_ended(ctx);
                Reply::Now(self.open_pty(badge, req.offset))
            }
            Op::Control
                if stdin
                    && matches!(
                        req.handle,
                        abi::ui::PTY_WRITE
                            | abi::ui::PTY_READ
                            | abi::ui::PTY_ARM
                            | abi::ui::PTY_CLOSE
                    ) =>
            {
                Reply::Now(self.pty_request(ctx, badge, req.handle, req.offset as usize, len))
            }
            Op::Control if stdin && req.handle == abi::ui::TTY_OPEN => {
                self.forget_ended(ctx);
                Reply::Now(self.open_tty(badge, len))
            }
            // Only the session `login` started may take the desktop (its badge says so).
            Op::Control
                if stdin && req.handle == abi::ui::DESKTOP && !ipc::badge_session(badge) =>
            {
                Reply::Now(Response::err(Status::NotPermitted))
            }
            Op::Control if stdin && req.handle == abi::ui::DESKTOP => {
                self.forget_ended(ctx);
                if len == 0 {
                    if self.session == Some(client as usize) {
                        self.leave_desktop(ctx);
                    }
                    return Reply::Now(Response::ok(0));
                }
                Reply::Now(self.enter_desktop(ctx, badge, len))
            }
            Op::Control if stdin && req.handle == abi::ui::NEXT_REQUEST => {
                if self.session != Some(client as usize) {
                    return Reply::Now(Response::err(Status::NotPermitted));
                }
                if let Some(r) = self.requests.pop_front() {
                    return Reply::Now(Response::ok(r));
                }
                let token = later(&mut self.jobs, self.asking, badge);
                self.request_reader = Some(token);
                Reply::Now(Response::err(Status::Pending))
            }
            Op::Control if stdin && req.handle == abi::ui::ASK => {
                self.ask(ctx, badge, req.offset & 1 != 0, len)
            }
            Op::Control if stdin && req.handle == abi::ui::SCREEN => match &self.display {
                Some(d) => Reply::Now(Response::ok((d.width | d.height << 16) as u64)),
                None => Reply::Now(Response::err(Status::NotFound)),
            },
            // The screen is everyone's: only root (`login`, from /etc/ui) sets its size.
            Op::Control if stdin && req.handle == abi::ui::MODE => {
                if ipc::badge_uid(badge) != 0 {
                    return Reply::Now(Response::err(Status::NotPermitted));
                }
                Reply::Now(self.set_mode(req.offset))
            }
            Op::Control if stdin && req.handle == abi::poll::ARM => {
                let ready = self.stdin_ready(tty, client) & (req.offset | abi::poll::HUP);
                if let Some(t) = self.ttys[tty].as_mut() {
                    t.armed = (ready == 0).then_some(client);
                }
                Reply::Now(Response::ok(ready))
            }
            Op::Control if stdin && req.handle == abi::ui::PENDING => {
                let raw = self.raw(client) && client == self.foreground(tty);
                let n = self.ttys[tty]
                    .as_ref()
                    .filter(|_| raw)
                    .map_or(0, |t| t.input.len());
                Reply::Now(Response::ok(n as u64))
            }
            Op::Control if stdin && req.handle == abi::ui::RAW => {
                self.set_raw(client as usize, req.offset != 0);
                // Bytes typed in the other mode are meaningless in this one.
                if let Some(t) = self.ttys[tty].as_mut() {
                    (t.input, t.lines) = (Vec::new(), 0);
                }
                Reply::Now(Response::ok(0))
            }
            Op::Control if stdin && req.handle == abi::ui::MOUSE => {
                if self.mouse_client != Some(client as usize) {
                    self.mouse_client = Some(client as usize);
                    self.mice.clear();
                }
                if let Some(ev) = self.mice.pop_front() {
                    return Reply::Now(Response::ok(ev));
                }
                if self.mouse_reader.is_some() {
                    return Reply::Now(Response::err(Status::WouldBlock));
                }
                let token = later(&mut self.jobs, self.asking, badge);
                self.mouse_reader = Some((badge, token));
                Reply::Now(Response::err(Status::Pending))
            }
            Op::Read if stdin => {
                let Some(t) = self.ttys[tty].as_mut() else {
                    return Reply::Now(Response::err(Status::Closed));
                };
                if t.reader.is_some() {
                    return Reply::Now(Response::err(Status::WouldBlock));
                }
                let token = later(&mut self.jobs, self.asking, badge);
                t.reader = Some((badge, token, offset, len));
                self.deliver(ctx, tty);
                Reply::Now(Response::err(Status::Pending))
            }
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }
}

impl Handler for Ui {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let (client, key) = (
            ipc::badge_client(badge),
            [req.op as u64, req.handle, req.offset, req.len],
        );
        if let Some(r) = self.answer(client, key) {
            return Reply::Now(r);
        }
        self.asking = key;
        let reply = self.request_inner(ctx, badge, req);
        // A waiting call may be done at once (a line typed ahead): its result now.
        if matches!(&reply, Reply::Now(r) if r.status == Status::Pending)
            && let Some(r) = self
                .answer(client, key)
                .filter(|r| r.status != Status::Pending)
        {
            return Reply::Now(r);
        }
        reply
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & abi::NOTIFY_TIMER != 0 {
            self.timers_due(ctx);
        }
        if bits & abi::NOTIFY_USB != 0 {
            self.usb_input(ctx);
        }
        if bits & NOTIFY_LOG != 0 {
            self.drain_log();
            self.forget_ended(ctx);
        }
        if bits & NOTIFY_IRQ != 0 {
            // Clear first: a byte arriving while the FIFO drains raises the interrupt again.
            self.uart.clear_rx_irq();
            let mut bytes = Vec::new();
            while let Some(b) = self.uart.get() {
                bytes.push(b);
            }
            self.keys(ctx, &bytes, false);
            irq_ack();
        }
        // A foreground may have changed: a waiting reader may now get its line.
        self.deliver_all(ctx);
        self.refresh(ctx);
    }
}

/// `seL4_IRQHandler_Ack` on the UART's IRQ handler cap (the kernel unmasks it again).
fn irq_ack() {
    // SAFETY: init maps the IPC buffer there; ui is single-threaded.
    let ipc = unsafe { &mut *(abi::IPC_BUFFER as *mut sys::seL4_IPCBuffer) };
    ipc.seL4_IRQHandler_Ack(abi::CAP_IRQ as sys::seL4_Word);
}

fn main(args: libos::Args) -> i64 {
    // SAFETY: init mapped the UART's registers at abi::UART and stopped using them.
    let uart = unsafe { Pl011::new(abi::UART) };
    // A VM may have no serial port (the release OVA): then the console is the screen alone, and
    // nothing is mapped at abi::UART ("no-uart" from init).
    if args.iter().any(|a| a == "no-uart") {
        Pl011::disable();
    } else {
        uart.probe();
    }
    // init passes "imsc-inverted" when the DTB says the UART's interrupt mask is inverted.
    uart.init(args.iter().any(|a| a == "imsc-inverted"));
    irq_ack();
    // SAFETY: init maps the shared UiPage at abi::UI_PAGE before starting ui.
    let page = unsafe { &*(abi::UI_PAGE as *const UiPage) };
    let mut ttys: Vec<Option<Tty>> = (0..abi::TTYS).map(|_| None).collect();
    ttys[0] = Some(Tty::new(usize::MAX, 0));
    let mut ui = Ui {
        uart,
        page,
        ttys,
        mice: VecDeque::new(),
        mouse_client: None,
        mouse_reader: None,
        jobs: Vec::new(),
        asking: [0; 4],
        key_t0: None,
        screen_t0: None,
        printed: Vec::new(),
        metrics: args.iter().any(|a| a == "metrics"),
        display: None,
        held: Vec::new(),
        buttons: 0,
        drag: None,
        capture: None,
        focus_client: None,
        next_id: 1,
        session: None,
        requests: VecDeque::new(),
        request_reader: None,
        clipboard: Vec::new(),
        launch_t0: None,
        next_minute: 0,
        next_tick: 0,
        esc: false,
    };
    // init passes "fw-cfg" when the DTB has the device ramfb is configured through.
    if args.iter().any(|a| a == "fw-cfg") {
        match Display::start(display::DEFAULT_WIDTH, display::DEFAULT_HEIGHT) {
            Ok(mut d) => {
                let (redraw_us, copy) = d.measure();
                log_line(&format!("ui: screen {} x {} (ramfb)", d.width, d.height));
                if ui.metrics {
                    log_line(&format!(
                        "METRIC screen_redraw_us={redraw_us}\r\nMETRIC screen_copy_mib_s={copy}"
                    ));
                }
                ui.display = Some(d);
            }
            Err(e) => log_line(&format!("ui: no screen ({e}); serial console only")),
        }
    }
    ui.drain_log();
    server::run_passive(&mut ui)
}
