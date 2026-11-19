# The seOS shell

After the machine starts you log in (see `accounts.md`), then see:

```
Welcome to seOS. Type 'help' for the list of commands.
/home/alice> 
```

The shell runs as the user who logged in and starts in their home directory. The prompt shows the current directory. Type a command and press Enter. `help` lists everything.

## Editing the line

| Key | Does |
|---|---|
| Left / Right, Home / End | Move the cursor |
| Backspace, Delete | Delete before / under the cursor |
| Up / Down | Previous / next command (the last 100 are kept) |
| Tab | Complete a command name; pressed with several matches, lists them |
| Ctrl+L | Clear the screen |
| Ctrl+C | Cancel the line; while a program runs, stop that program |

Accented letters (Vietnamese included) can be typed when the terminal sends UTF-8.

## Words, quotes, variables

Words are separated by spaces. Quote a word to keep spaces in it: `echo "a  b"`; single quotes keep `$` as is: `echo '$HOME'`. A backslash keeps the next character as is. `#` starts a comment.

`$NAME` (or `${NAME}`) is replaced by the variable's value; `$?` by the exit code of the last command. `export NAME=value` sets a variable that programs started afterwards receive; `unset NAME` removes it; `export` alone lists them. `PATH` (default `/bin`) is where programs are looked up; `HOME` and `USER` are set at login.

## Joining commands

| Syntax | Does |
|---|---|
| `a \| b` | The output of `a` is the input of `b` (any number of commands) |
| `a > file`, `a >> file` | Output to a file (replace / add at the end) |
| `a < file` | Input from a file |
| `a 2> file` | Error messages to a file |
| `a ; b` | Run `a`, then `b` |
| `a && b` | Run `b` only if `a` succeeded (exit code 0) |
| `a &` | Run `a` in the background: the shell prints its pid and goes on; `a` does not get the keyboard. End it with `kill <pid>` |
| `a \|\| b` | Run `b` only if `a` failed |

Examples: `cat hello.txt | grep chao | wc -l`, `ls /bin | sort > apps.txt && cat apps.txt`, `false || echo fallback`, `httpd 8000 & fetch http://localhost:8000/`.

Running in the background (`&`), `if` and `for` are not supported in this version.

## Built-in commands

Only commands that change the shell itself are built in; they cannot be part of a `|` pipeline (their output can be redirected: `history > h.txt`).

| Command | Does |
|---|---|
| `help` | List the built-in commands and the programs in `/bin` |
| `cd [path]` | Change directory (`cd` alone: `/`) |
| `pwd` | Print the current directory |
| `export NAME=value`, `unset NAME` | Set or remove an environment variable |
| `history` | Show the last 100 commands |
| `clear` | Clear the screen |
| `time <command line>` | Run it, then print how long it took |
| `exit [code]`, `logout` | Leave the shell: back to the login screen |

## Programs

Everything else is a program in `/bin`: the commands of `/bin/core` (see `coreutils.md`: `ls`, `cat`, `grep`, `ps`, `shutdown`, …, and the editor `edit`, see `editor.md`) and the sample programs (`hello`, `counter [n]`, `spin`, `crash`, `greet`, `typing`, `parent`). A program elsewhere runs with its path: `./app`, `/home/sample`. Installing a program is copying it into `/bin` (as root: `sudo cp /home/sample /bin/hi`), then `hi`. A copy keeps the original's permissions; a file runs only if it has an execute bit (`chmod 755 file`).

The shell waits until a program ends, then shows the prompt again. While it runs, the program gets what you type and runs at the higher "focus" priority; Ctrl+C stops it (in a pipeline, the first program; the others end when their input closes).

Exit codes in `$?`: the program's own code; 127 when the command does not exist (`command not found: xyz`); 126 when the file is not a program (`not a valid program`) or has no execute permission (`permission denied`); 130 when the program was stopped by Ctrl+C or crashed.

## At start

The shell runs the commands in `/etc/shrc` (one per line) before the first prompt; by default it sets `EDITOR=edit`.

## Power button

VirtualBox's *Machine → ACPI Shutdown* (on ARM VMs, a power button wired to a GPIO pin) and QEMU's `system_powerdown` power the machine off like `shutdown`, after writing cached files to the disk.

## If something goes wrong

- A program that crashes is removed (`init` prints the fault) and the shell carries on.
- If the shell itself ends or crashes, the login screen comes back.
- If a system service crashes, it starts again on its own (`services.md`).

`shell -c 'command line'` runs one line and exits with its status (`sshd` uses it for `ssh host cmd`).

