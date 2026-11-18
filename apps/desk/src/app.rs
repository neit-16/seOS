//! The loop every desktop program runs: a window, its events turned into widget
//! input, the whole window drawn again after each one.

use alloc::string::String;
use libos::gfx::{Event, Surface};
use widgets::{Canvas, Input, KeyDecoder};

pub trait App {
    fn title(&self) -> String;
    /// Draws the window from the program's state; `false` ends the program.
    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool;
    /// The user closed the window: `true` ends the program now (the default); `false` if
    /// it asks first (unsaved changes).
    fn close(&mut self) -> bool {
        true
    }
    /// Once a second, for programs that `ticks`.
    fn tick(&mut self) {}
    fn ticks(&self) -> bool {
        false
    }
}

/// Runs `app` in a `w × h` window until it ends; the exit code.
pub fn run(app: &mut impl App, w: u16, h: u16) -> i64 {
    let mut s = match Surface::window(&app.title(), w, h) {
        Ok(s) => s,
        Err(e) => {
            libos::eprintln!("{}: no window ({e:?})", app.title());
            return 1;
        }
    };
    let _ = s.ticks(app.ticks());
    let mut keys = KeyDecoder::default();
    let mut input = Input {
        x: -1,
        y: -1,
        ..Input::default()
    };
    loop {
        let (w, h) = (s.width(), s.height());
        let alive = app.draw(&mut Canvas::new(s.pixels(), w, h), &input);
        if !alive {
            return 0;
        }
        let _ = s.show();
        input.pressed = 0;
        input.released = 0;
        input.wheel = 0;
        input.key = None;
        loop {
            let event = match s.event() {
                Ok(e) => e,
                Err(_) => return 1,
            };
            input.now_ms = libos::now().as_millis() as u64;
            match event {
                Event::Pointer {
                    x,
                    y,
                    buttons,
                    wheel,
                } => {
                    input.pressed = buttons & !input.buttons;
                    input.released = input.buttons & !buttons;
                    (input.x, input.y, input.buttons, input.wheel) =
                        (x as i32, y as i32, buttons, wheel);
                    // Plain motion changes nothing on screen.
                    if input.pressed == 0 && input.released == 0 && wheel == 0 && buttons == 0 {
                        continue;
                    }
                }
                Event::Key { byte, last } => match keys.feed(byte, last) {
                    Some(k) => input.key = Some(k),
                    None => continue,
                },
                Event::Resize(w, h) => {
                    if s.resize(&app.title(), w.min(1900), h.min(1000)).is_err() {
                        continue;
                    }
                }
                Event::Close => {
                    if app.close() {
                        return 0;
                    }
                }
                Event::Tick => app.tick(),
            }
            break;
        }
    }
}
