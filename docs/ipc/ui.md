# The `ui` protocol

`ui` is the console: the PL011 serial port, the USB keyboard and pointer (ADR-25; their input comes from `usb`, `docs/ipc/usb.md`), and the screen (`ramfb`) with its compositor. Every program has three handles to it, stdin, stdout and stderr (`CAP_STDIN` … `CAP_STDERR`, badge = process index and handle 0-2), and a 16 KiB session region at `SHM_UI`. Programs use `libos` (`read_stdin`, `print!`, `set_raw`, `stdio::read_mouse`) rather than this protocol.

## Output

`write` on stdout or stderr (offset, length in the session region) prints at once; lines of different programs never mix. `init`'s log lines come through a ring in the `UiPage` (`NOTIFY_LOG`).

With a screen, output goes to both the screen's terminal and the serial port. The terminal (`crates/term`) understands the ANSI subset the shell and `edit` use: UTF-8 (combining marks join the previous cell), colours (SGR 0, 1, 7, 22, 27, 30-37, 39, 40-47, 49, 90-97, 100-107), cursor movement (`A`-`D`, `H`, `f`, `G`, `d`), erase (`J`, `K`), save/restore (`ESC 7`/`8`, `CSI s`/`u`), cursor shown/hidden (`?25h`/`l`). It answers the cursor position report (`ESC [ 6n`) itself and keeps that query off the serial port, so a serial terminal does not answer too: `libos::terminal_size` gives the screen's size (240 × 67 at 1920 × 1080).

## Input

Bytes from the serial port and from USB keyboards go to the same place, so the shell and every program work with either. Only the foreground program (set by `init` in the `UiPage`) gets them.

- **Line mode** (the default): `ui` echoes and edits the line (Backspace), Ctrl+C asks `init` to end the foreground program, `read` waits for a whole line.
- **Raw mode** (`control` `RAW` with `offset` 1): every byte as typed, no echo, Ctrl+C included; `read` waits for at least one byte. `PENDING` says how many bytes wait, without blocking. Raw mode is kept per process in the `UiPage`, so it survives a restart of `ui`.

USB keys become the bytes a terminal sends (US layout): letters, digits and symbols with Shift and Caps Lock, Ctrl+letter (Ctrl+C = 0x03), Alt (ESC first), Enter `\r`, Backspace 0x7f, Tab, Esc, arrows `ESC [ A`…`D`, Home/End `ESC [ H`/`ESC [ F`, Insert, Delete, Page Up/Down `ESC [ 2~ 3~ 5~ 6~`, F1-F4 `ESC O P`…`S`, F5-F12 `ESC [ 15~`…`24~`. A held key repeats after 500 ms, 30 times a second.

- **`poll::ARM`** (`control` 32 on stdin, `offset` = events; ADR-30): `READ` when a line (in raw mode, a byte) waits for the caller and the caller is the terminal's foreground program; `WRITE` always; `HUP` once the terminal's window closed. If nothing, `ui` signals the caller's `CAP_READY` once when something is.
- **Ctrl+D** on an empty line in line mode gives a line holding the single byte 0x04: the end of input for programs that read the console (`nc`); the shell ignores it.

## Pointer events

`control` `MOUSE` on stdin answers the next pointer event, waiting for one: `x | y << 16 | buttons << 32 | wheel << 40` (wheel as `i8`; buttons bit 0 left, 1 right, 2 middle). Coordinates are pixels of the screen (1920 × 1080 by default; without a screen, as if it were 1920 × 1080). A USB tablet reports absolute positions, so the pointer follows the host's mouse without capture. `ui` keeps the last 64 events; one program at a time may wait.

## Speed

From the xHCI interrupt (the time `usb` stamps on each event) to the event in the reader's hands (budget 2 ms), `ui` prints `METRIC usb_key_latency_us` / `usb_mouse_latency_us` for the first events of a boot: 20-100 µs on QEMU + HVF, 30-70 µs on VirtualBox.

`usb_pointer_to_screen_us` (interrupt to the pointer drawn) and `usb_key_to_screen_us` (interrupt to the screen showing what the key changed, through the program's echo in raw mode). At start, `screen_redraw_us` (the whole screen drawn once) and `screen_copy_mib_s` (copying inside the framebuffer).

## The screen

`init` maps the `fw_cfg` device into `ui` when the DTB has one (`qemu,fw-cfg-mmio`). `ui` asks `init` for a physically contiguous framebuffer (`init::FRAMEBUFFER`, charged to `ui`) and writes its address and size to `etc/ramfb` through `fw_cfg`'s DMA interface (`drivers/fw-cfg`, `drivers/ramfb`); QEMU (`-device ramfb`) and VirtualBox (`QemuRamFB`) then show it. Without `fw_cfg` or `ramfb`, `ui` runs as a serial console only.

Drawing goes straight into the framebuffer, which is normal cacheable RAM the host reads. Layers, bottom to top: the console's character cells (8 × 16 Unifont glyphs, `crates/font`), programs' surfaces in z order, the pointer. Only changed rectangles are drawn; console scrolling moves pixels in the framebuffer when no surface covers the console. When nothing changes `ui` stays blocked: 0 % CPU.

Control codes on stdin:

| Code | Argument | Answer |
|---|---|---|
| `SCREEN` | | `width \| height << 16`; `NotFound` without a screen |
| `MODE` | `width \| height << 16` | Root only (`NotPermitted` otherwise; console badges carry the uid). A new screen size (at least 640 × 480; the framebuffer must fit `ui`'s memory). `login` sets it from `/etc/ui` |
| `SURFACE` | `width \| height << 16 \| x << 32 \| y << 48` | A surface: `width × height` XRGB8888 pixels at `abi::SURFACE`, charged to the program's own memory (`init::SURFACE`), with its handle in `CAP_SURFACE` (badge handle 3). It goes on top with the focus and replaces the program's previous surface |

On the surface handle:

- `control` `DAMAGE` with `x | y << 16 | width << 32 | height << 48` (surface coordinates): `ui` draws that part again and replies once the screen shows it.
- `read` replies with the next pointer event, waiting for one: as `MOUSE`, with x and y (`i16`) relative to the surface. Pointer events go to the surface with the focus; pressing a button over another surface gives it the focus and raises it. `ui` keeps the last 64 events.
- `close` takes the surface off the screen and frees its memory.

When a program ends, `init` frees its surface memory and marks it in `UiPage::ended`; `ui` drops the surface before drawing again (one CPU: `ui` is never in the middle of drawing when `init` frees it).

`libos::gfx` wraps all this: `Surface::new`, `pixels`, `damage`/`show`, `event`, and drawing (`pixel`, `rect`, `line`, `image`, `text`), plus `screen_size` and `set_mode`.

## The desktop (ADR-26)

**Terminals.** Every process has a terminal: 0 is the console, 1-15 are Terminal windows. Its console badges carry it (`ipc::badge_tty`), set by `init`: inherited from the parent, or chosen at spawn (`SpawnHeader::tty`, `Command::tty`). Each terminal has its own input, line discipline and foreground process (`UiPage::foreground[tty]`, set by `init`). `ui` refuses reads and writes on a Terminal's terminal from anyone but its user and root (`Closed`), and once its window is closed.

Control codes on stdin:

| Code | Argument | Answer |
|---|---|---|
| `TTY_OPEN` | title (`len` bytes of the session region) | A Terminal window; its terminal. The window closes when the caller ends |
| `DESKTOP` | user name, then menu entries, one a line (`len` bytes) | The desktop for this session; `len` 0 leaves it. One session at a time. Only the program `login` starts as the session (`Command::session`; its badge carries `ipc::BADGE_SESSION`, minted by `init`); others get `NotPermitted` |
| `NEXT_REQUEST` | | Session leader only: waits for what the user asks: `REQ_LAUNCH` \| entry << 8, `REQ_LOGOUT`, `REQ_REBOOT`, `REQ_SHUTDOWN` |
| `ASK` | label, newline, message (`len` bytes); `offset` bit 0: secret | Root only (`login`): the login screen asks one field; reply its length, the answer at the start of the session region. What was typed on the console before the question answers it; names are echoed to the serial port, secrets are not |
| `CLIPBOARD` | | Empties the clipboard; `write` on stdin adds to it (64 KiB at most); `read` on stdin with `CLIPBOARD \| position << 16` reads it |
| `CLIPBOARD_LEN` | | The clipboard's length |

`SURFACE` now also takes a title (`len` bytes), and `x` = `y` = `AUTO` lets `ui` place the window; calling it again with `AUTO` resizes the window in place.

**Events on the surface handle** (`read`): kind << 56 | data.

| Kind | Data |
|---|---|
| `EV_POINTER` | As `MOUSE`, relative to the window's content. Sent while a press that began in the content is held, else while over the focused window |
| `EV_KEY` | A byte typed while the window has the focus (bit 8: the last byte of a key press) |
| `EV_RESIZE` | width \| height << 16: the user resized the window; make the surface again at that size |
| `EV_CLOSE` | The user closed the window. After 3 s the title offers to end the program; the next × does (`init::END`) |
| `EV_TICK` | Once a second after `control TICKS 1` |

**Keyboard routing.** The serial port always feeds the console. The USB keyboard feeds:
- the login screen while it asks;
- on the desktop, the window with the focus;
- otherwise the console.

Alt+Tab, Alt+F4 and Alt+M (the menu) are the desktop's. `ui` tells `init` which program's window has the focus (`init::FOCUS`).

## Pseudo-terminals (ADR-33)

Controls on stdin:

| Code | Arguments | Reply |
|---|---|---|
| `PTY_OPEN` 15 | `offset` = the uid its programs run as (root may name any) | its terminal number, for `SpawnHeader::tty` |
| `PTY_WRITE` 16 | `offset` = terminal; the `len` bytes at the start of the session region | how many were typed (line discipline, Ctrl+C included) |
| `PTY_READ` 17 | `offset` = terminal, `len` = room | how many bytes programs printed, at the start of the session region; `WouldBlock` if none |
| `PTY_ARM` 18 | `offset` = terminal, `len` = events | `poll::READ` if output waits; else the caller's `CAP_READY` is signalled when some does |
| `PTY_CLOSE` 19 | `offset` = terminal | 0. Its programs' reads and writes fail with `Closed` |

Only the process that opened a pseudo-terminal may use its master (`BadHandle` otherwise). It closes when that process ends. Output waiting for the master is capped at `PTY_BUFFER` (256 KiB); older bytes are dropped.

