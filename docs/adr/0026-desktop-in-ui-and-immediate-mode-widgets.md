# ADR-26: The desktop in `ui`, terminals for windows, immediate-mode widgets

**Status:** Accepted.

## Context
This adds the desktop: windows, a taskbar, a graphical login and four applications (Terminal, File Manager, Text Editor, System Info). ADR-3 keeps everything about the user's input and output in one process, `ui`. The plan asks for no new process, `crates/widgets` at most 4,000 lines, and a choice between immediate and retained widgets, preferring less code.

## Decision
- **Window manager, taskbar, menus and the login screen are drawn by `ui`** (`servers/ui/src/display.rs`). Three modes: the text console (boot), the login screen, the desktop. Windows are programs' surfaces with a frame `ui` draws: title bar, minimise and close buttons, a grip to resize. Moving a window draws only the old and new frames again.
- **A Terminal window is a terminal of its own inside `ui`** (`ui::TTY_OPEN`), not a program drawing a surface:
  - `ui` draws the cells of a `crates/term` grid and runs the same line discipline as on the console (echo, line editing, raw mode, Ctrl+C).
  - `init` gives every process a terminal number, inherited from its parent or chosen at spawn (`SpawnHeader::tty`), and puts it in the process's console badges. `init` keeps a foreground process per terminal.
  - `ui` lets only the terminal's user (or root) use it, so another user cannot read the keys typed there.
  - Shells and editors work unchanged, and a Terminal costs no surface memory.
- **Input:** the USB keyboard goes to the window with the focus: a Terminal's terminal, or the program's surface (`EV_KEY`). The serial port stays the console's (terminal 0), so the automated tests keep driving the console shell.
  - Pointer events go to the window under a press until release.
  - Alt+Tab, Alt+F4 and Alt+M are `ui`'s.
  - The window with the focus runs one priority step higher (`init::FOCUS`, ADR-14).
- **The session:** `login` starts the user's shell on the console, and `/bin/session`, which shows the desktop (`ui::DESKTOP`) and starts what the menu asks (`ui::NEXT_REQUEST`).
  - The menu is `/etc/apps`.
  - Logging out ends the shell; `login` then ends every process of that user.
  - The login screen only collects fields (`ui::ASK`, root only); `login` still checks the password.
- **Widgets are immediate mode** (`crates/widgets`, 1,270 lines with tests). On every event a program draws its whole window from its own state; each widget call draws and returns what the event did to it (a click, Enter, a chosen row). There is no widget tree, no callbacks and no frame loop: nothing is drawn without an event. The crate knows nothing of `ui`, so its logic is tested on the host. `apps/desk/src/app.rs` turns surface events into widget input.

## Consequences
- An application is a struct and a `draw` function; "hello window" is about 20 lines (`docs/app-dev/gui.md`).
- Drawing a whole 760 × 520 window on each event costs about 1 ms; `ui` then copies the window once. This is cheap enough, and it is the simplest correct redraw.
- A restarted `ui` loses its windows and terminals. Programs in them see `Closed` and end; the session shows the desktop again.

## Rejected alternatives
- **Retained widgets** (a tree of objects with callbacks and layout invalidation): more code and more state to keep in sync.
- **The terminal emulator as a program with a pseudo-terminal device:** it needs a pty service, its own line discipline and a surface per window. Doing it in `ui` reuses the console's code.
- **A window-manager process:** ADR-3, and one more IPC hop for every event.
