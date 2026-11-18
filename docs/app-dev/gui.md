# Writing a graphical program

Graphical programs draw into a window (a surface on `ui`, `libos::gfx`) with the widgets of `crates/widgets`, in immediate mode (ADR-26): on every event the program draws its whole window from its own state; a widget call draws it and says what the event did to it.

The desktop's programs live in `/bin/desk` (`apps/desk`), which has the event loop (`app::run`): it opens the window, turns `ui`'s events (pointer, keys, resize, close, ticks) into `widgets::Input`, calls `draw`, and shows the window.

## Hello window

```rust
struct Hello {
    clicks: u32,
}

impl app::App for Hello {
    fn title(&self) -> String {
        "Hello".into()
    }

    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool {
        c.fill(c.bounds(), theme::WINDOW);
        if button(c, i, Rect::new(20, 60, 120, LINE), "Bấm tôi") {
            self.clicks += 1;
        }
        label(c, Rect::new(20, 20, 280, LINE), &format!("Đã bấm {} lần", self.clicks));
        true // false ends the program
    }
}

// In main: app::run(&mut Hello { clicks: 0 }, 320, 140)
```

It is `hello-window` in `/bin/desk`. To add a program to the menu, add a line to `/etc/apps`: `name | command | icon`.

## Widgets

| Widget | Use |
|---|---|
| `label(c, rect, text)` | Text |
| `button(c, input, rect, text) -> bool` | True when this event clicked it |
| `TextInput::show(c, input, rect, focused) -> bool` | One line; true on Enter |
| `TextArea::show(c, input, rect, focused)` | Many lines: scrolling, selection with the mouse, `find`, `selected_text`, `insert` |
| `ListView::show(c, input, rect, items, focused) -> Option<usize>` | The row activated (double click, Enter) |
| `menu_bar(c, input, rect, entries) -> Option<usize>` | The entry clicked |
| `Dialog::message` / `confirm` / `input`, `show -> Option<DialogResult>` | Modal boxes |
| `FileDialog::show -> Option<FileDialogResult>` | Open / save: the program lists directories (`list`) |
| `row` / `column(rect, gap, sizes)` | Layout: `Size::Px(n)` and `Size::Fill` |

Colours are in `widgets::theme`. Keys arrive as `widgets::Key` (`KeyDecoder` turns terminal bytes into keys).

## From `libos::gfx`

- `Surface::window(title, w, h)` opens the window, `pixels()` gives its pixels and `show()` / `damage()` puts them on screen.
- `event()` waits for the next event; `ticks(true)` asks for one each second.
- Text: `copy` and `paste` use the clipboard (64 KiB, shared by all programs).
- `open_terminal(title)` opens a Terminal window; run a program in it with `Command::tty`.
