//! Graphics: a surface on the screen, simple drawing, events. The surface's pixels
//! are memory shared with `ui` (charged to this program); drawing changes them, `damage` shows
//! them. Colours are XRGB8888 (`0xRRGGBB`). on the desktop a surface is a window;
//! also Terminal windows, the clipboard, the login screen's questions and the session's
//! requests.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{Error, Handle, Result};

/// Puts `text` at the start of the console session region; its length.
fn put_text(text: &str) -> u64 {
    let shm = crate::stdio::ui_shm();
    let n = text.len().min(shm.len());
    shm[..n].copy_from_slice(&text.as_bytes()[..n]);
    n as u64
}

fn ui() -> Handle {
    Handle::from_slot(abi::CAP_STDIN)
}

fn handle() -> Handle {
    Handle::from_slot(abi::CAP_SURFACE)
}

/// The screen size in pixels; `Error::NotFound` without a screen (serial console only).
pub fn screen_size() -> Result<(u16, u16)> {
    let v = ui().control(abi::ui::SCREEN, 0)?;
    Ok((v as u16, (v >> 16) as u16))
}

/// Sets the screen size (`login` does, from `/etc/ui`); root only (`Error::NotPermitted`).
pub fn set_mode(width: u16, height: u16) -> Result<()> {
    ui().control(abi::ui::MODE, width as u64 | (height as u64) << 16)
        .map(drop)
}

/// What happened to a surface (`Surface::event`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Position relative to the surface's top left (outside it while a button is held),
    /// buttons (bit 0 left, 1 right, 2 middle), wheel steps.
    Pointer {
        x: i16,
        y: i16,
        buttons: u8,
        wheel: i8,
    },
    /// A byte typed while the window has the focus (keys as terminal bytes: arrows are
    /// `ESC [ A`…, Enter is `\r`, Backspace 0x7f, Ctrl+S 0x13); `last`: the last byte of one
    /// key press (tells Esc from the start of a sequence).
    Key { byte: u8, last: bool },
    /// The user resized the window: call `resize` (or ignore it).
    Resize(u16, u16),
    /// The user closed the window: end the program (after asking to save, say).
    Close,
    /// Once a second, after `ticks(true)`.
    Tick,
}

/// The program's surface; dropping it takes it off the screen.
pub struct Surface {
    width: usize,
    height: usize,
}

impl Surface {
    /// A `width × height` surface at (`x`, `y`) on the screen, on top with the focus. A
    /// program has one: this replaces the previous one.
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Result<Surface> {
        Self::make(x, y, width, height, "")
    }

    /// A window on the desktop, placed by `ui`, with a title.
    pub fn window(title: &str, width: u16, height: u16) -> Result<Surface> {
        Self::make(abi::ui::AUTO, abi::ui::AUTO, width, height, title)
    }

    fn make(x: u16, y: u16, width: u16, height: u16, title: &str) -> Result<Surface> {
        let arg = width as u64 | (height as u64) << 16 | (x as u64) << 32 | (y as u64) << 48;
        let len = put_text(title);
        ui().call(ipc::Op::Control, abi::ui::SURFACE, arg, len)?;
        Ok(Surface {
            width: width as usize,
            height: height as usize,
        })
    }

    /// A new size (after `Event::Resize`): the pixels start blank, the window keeps its place.
    pub fn resize(&mut self, title: &str, width: u16, height: u16) -> Result<()> {
        *self = Self::make(abi::ui::AUTO, abi::ui::AUTO, width, height, title)?;
        Ok(())
    }

    /// `Event::Tick` once a second (`true`), or not.
    pub fn ticks(&self, on: bool) -> Result<()> {
        handle().control(abi::ui::TICKS, on as u64).map(drop)
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// The pixels, row after row.
    pub fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: ui had init map width × height pixels at SURFACE before `new` returned; the
        // program is single-threaded and `&mut self` keeps this the only reference.
        unsafe {
            let len = self.width * self.height;
            let at = abi::SURFACE + abi::surface_offset(len * 4);
            core::slice::from_raw_parts_mut(at as *mut u32, len)
        }
    }

    /// Shows the pixels changed in the rectangle; returns once the screen shows them.
    pub fn damage(&self, x: u16, y: u16, width: u16, height: u16) -> Result<()> {
        let arg = x as u64 | (y as u64) << 16 | (width as u64) << 32 | (height as u64) << 48;
        handle().control(abi::ui::DAMAGE, arg).map(drop)
    }

    /// Shows the whole surface.
    pub fn show(&self) -> Result<()> {
        self.damage(0, 0, self.width as u16, self.height as u16)
    }

    /// Waits for the next event for this surface.
    pub fn event(&self) -> Result<Event> {
        let v = handle().call(ipc::Op::Read, 0, 0, 0)?;
        Ok(match v >> 56 {
            abi::ui::EV_KEY => Event::Key {
                byte: v as u8,
                last: v & 1 << 8 != 0,
            },
            abi::ui::EV_RESIZE => Event::Resize(v as u16, (v >> 16) as u16),
            abi::ui::EV_CLOSE => Event::Close,
            abi::ui::EV_TICK => Event::Tick,
            _ => Event::Pointer {
                x: v as i16,
                y: (v >> 16) as i16,
                buttons: (v >> 32) as u8,
                wheel: (v >> 40) as u8 as i8,
            },
        })
    }

    pub fn pixel(&mut self, x: i32, y: i32, colour: u32) {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            let w = self.width;
            self.pixels()[y as usize * w + x as usize] = colour;
        }
    }

    /// Fills a rectangle (clipped to the surface).
    pub fn rect(&mut self, x: i32, y: i32, width: i32, height: i32, colour: u32) {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = (x + width).clamp(0, self.width as i32) as usize;
        let y1 = (y + height).clamp(0, self.height as i32) as usize;
        let w = self.width;
        for row in y0..y1 {
            if x0 < x1 {
                self.pixels()[row * w + x0..row * w + x1].fill(colour);
            }
        }
    }

    /// A one-pixel line (Bresenham).
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, colour: u32) {
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let (mut x, mut y, mut err) = (x0, y0, dx + dy);
        loop {
            self.pixel(x, y, colour);
            if x == x1 && y == y1 {
                return;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Copies an image of `width` pixels a row.
    pub fn image(&mut self, x: i32, y: i32, width: usize, pixels: &[u32]) {
        for (row, line) in pixels.chunks(width.max(1)).enumerate() {
            for (col, &p) in line.iter().enumerate() {
                self.pixel(x + col as i32, y + row as i32, p);
            }
        }
    }

    /// Text in the console font (8 × 16 a character); `bg` `None` leaves the background.
    pub fn text(&mut self, x: i32, y: i32, text: &str, fg: u32, bg: Option<u32>) {
        let mut cx = x;
        for c in text.chars() {
            if font::is_combining(c) {
                cx -= font::WIDTH as i32;
            }
            for (gy, bits) in font::glyph(c).iter().enumerate() {
                for gx in 0..font::WIDTH {
                    let on = bits & (0x80 >> gx) != 0;
                    if let Some(colour) = if on {
                        Some(fg)
                    } else {
                        bg.filter(|_| !font::is_combining(c))
                    } {
                        self.pixel(cx + gx as i32, y + gy as i32, colour);
                    }
                }
            }
            cx += font::WIDTH as i32;
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = handle().call(ipc::Op::Close, 0, 0, 0);
    }
}

/// Opens a Terminal window; its terminal, for `Command::tty`. The window closes
/// when this program ends.
pub fn open_terminal(title: &str) -> Result<u32> {
    let len = put_text(title);
    ui().call(ipc::Op::Control, abi::ui::TTY_OPEN, 0, len)
        .map(|t| t as u32)
}

/// Shows the desktop for this session: the user's name and the application menu.
pub fn desktop(user: &str, menu: &[&str]) -> Result<()> {
    let mut text = String::from(user);
    for m in menu {
        text.push('\n');
        text.push_str(m);
    }
    let len = put_text(&text);
    ui().call(ipc::Op::Control, abi::ui::DESKTOP, 0, len.max(1))
        .map(drop)
}

/// What the user asked of the desktop (`next_request`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Start menu entry `i`.
    Launch(usize),
    Logout,
    Shutdown,
    Reboot,
}

/// Waits for the next thing the user asks of the desktop (session leader only).
pub fn next_request() -> Result<Request> {
    let v = ui().control(abi::ui::NEXT_REQUEST, 0)?;
    Ok(match v & 0xff {
        abi::ui::REQ_LAUNCH => Request::Launch((v >> 8) as usize),
        abi::ui::REQ_SHUTDOWN => Request::Shutdown,
        abi::ui::REQ_REBOOT => Request::Reboot,
        _ => Request::Logout,
    })
}

/// The login screen asks for one field (root only: `login`); `message` is shown above it.
pub fn ask(label: &str, message: &str, secret: bool) -> Result<String> {
    let mut text = String::from(label);
    text.push('\n');
    text.push_str(message);
    let len = put_text(&text);
    let n = ui().call(ipc::Op::Control, abi::ui::ASK, secret as u64, len)? as usize;
    let shm = crate::stdio::ui_shm();
    String::from_utf8(shm[..n.min(shm.len())].to_vec()).map_err(|_| Error::BadRequest)
}

/// Puts `data` (at most 64 KiB) on the clipboard, shared by all programs.
pub fn copy(data: &[u8]) -> Result<()> {
    ui().control(abi::ui::CLIPBOARD, 0)?;
    for chunk in data[..data.len().min(abi::ui::CLIPBOARD_MAX)].chunks(abi::SHM_UI_SIZE) {
        crate::stdio::ui_shm()[..chunk.len()].copy_from_slice(chunk);
        ui().write(0, chunk.len())?;
    }
    Ok(())
}

/// What the clipboard holds.
pub fn paste() -> Result<Vec<u8>> {
    let len = ui().control(abi::ui::CLIPBOARD_LEN, 0)? as usize;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let word = abi::ui::CLIPBOARD | (out.len() as u64) << 16;
        let n = ui().call(ipc::Op::Read, word, 0, abi::SHM_UI_SIZE as u64)? as usize;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&crate::stdio::ui_shm()[..n]);
    }
    Ok(out)
}
