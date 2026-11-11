# The seOS shell

After the machine starts you see:

```
Welcome to seOS. Type 'help' for the list of commands.
> 
```

Type a command and press Enter. `help` lists everything below.

## Editing the line

| Key | Does |
|---|---|
| Left / Right, Home / End | Move the cursor |
| Backspace, Delete | Delete before / under the cursor |
| Up / Down | Previous / next command (the last 100 are kept) |
| Tab | Complete a command name; pressed with several matches, lists them |
| Ctrl+L | Clear the screen |
| Ctrl+C | Cancel the line; while a program runs, stop that program |

Words are separated by spaces. Quote a word to keep spaces in it: `echo "a  b"`. A backslash keeps the next character as is: `echo a\ b`. `$?` is replaced by the exit code of the last command.

## Built-in commands

| Command | Does |
|---|---|
| `help` | List the commands and programs |
| `echo <words>` | Print its arguments |
| `clear` | Clear the screen |
| `history` | Show the last 100 commands |
| `ps` | List processes: PID, state (`running`, `waiting`, `server`), memory, name |
| `kill <pid>` | End a process |
| `uptime` | Time since the machine started |
| `date` | Date and time (UTC) |
| `free` | Memory: total, used, free (KiB) |
| `shutdown` | Power the machine off (VirtualBox: the VM goes to *Powered Off*; QEMU exits) |
| `reboot` | Restart the machine |
| `exit [code]` | Leave the shell; a new one starts at once |

## Programs

Type a program's name and its arguments, e.g. `counter 5`. The shell waits until the program ends, then shows the prompt again. While it runs, the program gets what you type and runs at the higher "focus" priority. Ctrl+C stops it; `$?` is then 130.

Programs in this version: `hello`, `counter [n]`, `spin`, `crash`, `greet`, `typing`, `parent`, plus test programs (`help` lists them all).

Exit codes in `$?`: the program's own code; 127 when the command does not exist (`command not found: xyz`); 130 when the program was stopped by Ctrl+C or crashed.

## Power button

VirtualBox's *Machine → ACPI Shutdown* (on ARM VMs, a power button wired to a GPIO pin) and QEMU's `system_powerdown` power the machine off like `shutdown`.

## If something goes wrong

- A program that crashes is removed (`init` prints the fault) and the shell carries on.
- If the shell itself ends or crashes, a new one starts within a few milliseconds.
