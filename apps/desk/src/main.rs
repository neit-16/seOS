//! Graphical programs, one multi-call binary (ADR-11): the program name picks the
//! command. Apart from `demo`, so text programs do not carry the font and widgets.
#![no_std]
#![no_main]

extern crate alloc;

mod app;
mod editor;
mod files;
mod paint;
mod session;
mod sysinfo;

use alloc::format;
use alloc::string::String;
use libos::eprintln;
use widgets::{Canvas, Input, LINE, Rect, button, label, theme};

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    let arg = args.get(1);
    let name = args.get(0).unwrap_or("");
    match name.rsplit('/').next().unwrap_or(name) {
        "session" => session::session(arg.and_then(|p| p.parse().ok())),
        "terminal" => {
            let line: alloc::vec::Vec<&str> = args.iter().skip(1).collect();
            session::terminal(&line.join(" "))
        }
        "files" => app::run(
            &mut files::Files::new(arg.unwrap_or(libos::cwd())),
            760,
            480,
        ),
        "editor" => app::run(&mut editor::Editor::new(arg), 760, 520),
        "sysinfo" => app::run(&mut sysinfo::SysInfo::new(), 720, 540),
        "paint-demo" => paint::paint_demo(),
        "hello-window" => app::run(&mut Hello { clicks: 0 }, 320, 140),
        // A window that never reads its events: for trying force quit.
        "hang" => match libos::gfx::Surface::window("Hang", 300, 120) {
            Ok(_s) => loop {
                core::hint::spin_loop();
            },
            Err(_) => 1,
        },
        name => {
            eprintln!("desk: unknown program {name}");
            127
        }
    }
}

/// The smallest window program (`docs/app-dev/gui.md`).
struct Hello {
    clicks: u32,
}

impl app::App for Hello {
    fn title(&self) -> String {
        "Hello".into()
    }

    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool {
        c.fill(c.bounds(), theme::WINDOW);
        if button(c, i, Rect::new(20, 60, 120, LINE), "Click me") {
            self.clicks += 1;
        }
        label(
            c,
            Rect::new(20, 20, 280, LINE),
            &format!("Clicked {} times", self.clicks),
        );
        true
    }
}
