//! The console font: 8 × 16 bitmap glyphs from GNU Unifont 17.0.05, used under the
//! SIL Open Font License 1.1 (`OFL-1.1.txt`). `unifont.hex` keeps only the ranges the system
//! needs: ASCII, Latin-1, Latin Extended-A/B, combining marks, Vietnamese (Latin Extended
//! Additional), punctuation, currency, arrows, box drawing and shapes. Parsed at compile time.
#![no_std]

pub const WIDTH: usize = 8;
pub const HEIGHT: usize = 16;

const HEX: &[u8] = include_bytes!("../unifont.hex");
/// "XXXX:" + 32 hex digits + "\n".
const LINE: usize = 38;
const COUNT: usize = HEX.len() / LINE;
const _: () = assert!(
    COUNT * LINE == HEX.len(),
    "unifont.hex: one 8 x 16 glyph per line"
);

const fn hex(at: usize, digits: usize) -> u32 {
    let mut v = 0;
    let mut i = 0;
    while i < digits {
        let d = match HEX[at + i] {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'A'..=b'F' => b - b'A' + 10,
            _ => panic!("unifont.hex: bad digit"),
        };
        v = v << 4 | d as u32;
        i += 1;
    }
    v
}

static CODES: [u16; COUNT] = {
    let mut codes = [0; COUNT];
    let mut i = 0;
    while i < COUNT {
        codes[i] = hex(i * LINE, 4) as u16;
        assert!(i == 0 || codes[i] > codes[i - 1], "unifont.hex: not sorted");
        i += 1;
    }
    codes
};

static BITMAPS: [[u8; HEIGHT]; COUNT] = {
    let mut maps = [[0; HEIGHT]; COUNT];
    let mut i = 0;
    while i < COUNT {
        let mut row = 0;
        while row < HEIGHT {
            maps[i][row] = hex(i * LINE + 5 + 2 * row, 2) as u8;
            row += 1;
        }
        i += 1;
    }
    maps
};

/// The glyph of `c`, one byte per row, bit 7 leftmost; U+FFFD for characters not in the font.
pub fn glyph(c: char) -> &'static [u8; HEIGHT] {
    let find = |c: u32| CODES.binary_search(&u16::try_from(c).ok()?).ok();
    &BITMAPS[find(c as u32)
        .or_else(|| find(0xfffd))
        .expect("U+FFFD is in the font")]
}

/// Combining marks are drawn over the previous character's cell.
pub fn is_combining(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs() {
        assert_eq!(glyph(' '), &[0; 16]);
        assert_ne!(glyph('A'), glyph('B'));
        // Vietnamese and the fallback.
        assert_ne!(glyph('ệ'), glyph('\u{fffd}'));
        assert_ne!(glyph('ư'), glyph('\u{fffd}'));
        assert_eq!(glyph('漢'), glyph('\u{fffd}'));
        assert!(is_combining('\u{301}') && !is_combining('e'));
    }
}
