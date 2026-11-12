# The editor

`edit <file>` opens the file full screen (a new file if it does not exist). Type to insert; the status line at the bottom shows the file, the cursor's line and column, `[modified]` when there are unsaved changes, and the keys.

| Key | Does |
|---|---|
| Arrows, Home, End | Move the cursor |
| Page Up, Page Down | Move a screen up / down |
| Enter, Backspace, Delete | New line, delete before / under the cursor |
| Tab | Four spaces |
| Ctrl+S | Save |
| Ctrl+Q | Quit (with unsaved changes: press it twice, or save first) |
| Ctrl+F | Find: type the text, Enter jumps to the next match (Enter alone repeats the last search), Ctrl+C cancels |

Files up to 4 MiB can be edited; the whole file is in memory. Text is UTF-8: Vietnamese and other accented letters show correctly when the terminal uses UTF-8 (each character takes one column; wide CJK characters will misalign).

The editor asks the terminal for its size; if the terminal does not answer, it assumes 80 × 24. It needs the console: `edit` does not work with `<`, `>` or in a pipeline.

Some terminals use Ctrl+S / Ctrl+Q for flow control; if Ctrl+S freezes the screen, turn flow control off in the terminal (`stty -ixon` on macOS and Linux).
