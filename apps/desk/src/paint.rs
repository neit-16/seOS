//! a surface to draw on with the pointer. Left button draws, right button
//! clears; Ctrl+C or closing the window ends it.

use libos::gfx::{Event, Surface, screen_size};
use libos::{eprintln, println};

pub fn paint_demo() -> i64 {
    const W: u16 = 600;
    const H: u16 = 400;
    const PAPER: u32 = 0xf0f0e8;
    const INK: u32 = 0x1040c0;
    let (sw, sh) = match screen_size() {
        Ok(size) => size,
        Err(e) => {
            eprintln!("paint-demo: no screen ({e:?})");
            return 1;
        }
    };
    let mut s = match Surface::new(sw.saturating_sub(W) / 2, sh.saturating_sub(H) / 2, W, H) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("paint-demo: {e:?}");
            return 1;
        }
    };
    let clear = |s: &mut Surface| {
        s.rect(0, 0, W as i32, H as i32, PAPER);
        s.rect(0, 0, W as i32, 20, 0x303848);
        s.text(
            6,
            2,
            "paint-demo: left button draws, right button erases, Ctrl+C quits",
            0xffffff,
            None,
        );
        let _ = s.show();
    };
    clear(&mut s);
    println!("paint-demo: ready ({W} x {H})");
    let mut last: Option<(i32, i32)> = None;
    let mut points = 0;
    loop {
        let (x, y, buttons) = match s.event() {
            Ok(Event::Pointer { x, y, buttons, .. }) => (x as i32, y as i32, buttons),
            Ok(Event::Close) => return 0,
            Ok(_) => continue,
            Err(e) => {
                eprintln!("paint-demo: {e:?}");
                return 1;
            }
        };
        if buttons & 2 != 0 {
            clear(&mut s);
            println!("paint-demo: cleared");
        }
        if buttons & 1 == 0 {
            if last.take().is_some() {
                println!("paint-demo: stroke of {points} points");
                points = 0;
            }
            continue;
        }
        let (x0, y0) = last.unwrap_or((x, y));
        for d in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            s.line(x0 + d.0, y0 + d.1, x + d.0, y + d.1, INK);
        }
        // The segment's box, clipped to the surface.
        let (left, top) = (x0.min(x).max(0), y0.min(y).max(0));
        let (right, bottom) = ((x0.max(x) + 2).min(W as i32), (y0.max(y) + 2).min(H as i32));
        if left < right && top < bottom {
            let _ = s.damage(
                left as u16,
                top as u16,
                (right - left) as u16,
                (bottom - top) as u16,
            );
        }
        last = Some((x, y));
        points += 1;
    }
}
