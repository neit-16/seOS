# ADR-22: Programs from the disk, standard streams, pipes

**Status:** Accepted.

## Context
Programs move out of the boot image into `/bin` on the disk, and processes need standard streams that can be the console, a file or a pipe. Two rules constrain the design: `init` never calls a server (no IPC cycle can deadlock, ADR-19), and file handles are numbers in `fs`'s per-client table, identified by the badge (ADR-21), so a process cannot use another's handle numbers.

## Decision
- **The caller loads the program.** `libos::Command::spawn` finds the file through `PATH` (or a path with `/`), follows a `#!` stub one level (ADR-11), asks `init` for an `EXEC` buffer (`EXEC_BUFFER`: fresh frames at `abi::EXEC` in the caller, at most 4 MiB), reads the ELF into it through `fs`, then calls `SPAWN`. `init` maps the buffer read-only into its own address space, builds the process from it exactly as from an embedded image, and frees the buffer, so the caller's memory does not grow.
- **The boot image embeds only `ui`, `devices`, `fs`** (and, in test builds, the sample programs the self-tests run before any disk access). The shell comes from the disk: `fs`, once it has mounted `/`, reads `/bin/shell` into its own `EXEC` buffer and sends it to `init` (`SHELL_IMAGE`). `init` keeps that copy (about 95 KB) to start the shell again when it ends.
- **The `ARGS` page has three sections**, separated by a string holding only byte `0x1e`: the arguments, the environment (`KEY=VALUE`), the settings (`cwd=`, `stdin=`, `stdout=`, `stderr=`). `init` copies the strings as they are; `libos` reads them before `main`.
- **Standard streams are a table in `libos`**: fd 0, 1, 2 each the console (`ui`, the earlier caps) or a handle to `fs`. A parent passes one of its `fs` handles to a child with a **token**: `fs::SHARE` gives a single-use token for the handle, the child's `libos` redeems it at start (`REDEEM`) for a handle of its own to the same open file or pipe end. A token holds the object open until it is redeemed, dropped (`DROP_TOKEN`, after a failed spawn) or its issuer ends.
- **Pipes are handles in `fs`** (no new server): a 16 KiB buffer; a reader of an empty pipe and a writer of a full one get deferred replies; reading after every writer closed returns 0 (end of file); writing after every reader closed returns `Closed`. When a process ends, `init` tells `fs` (ADR-21) and its ends close.
- **The shell** parses with `crates/cmdline` (host-tested): `|`, `>`, `>>`, `<`, `2>`, `;`, `&&`, `||`, quotes, `$VAR`. Each `;`/`&&`/`||` part is expanded when it runs, so `export A=1; echo $A` sees the export. Commands that change the shell (`cd`, `export`, `unset`, `exit`, `history`, `clear`, `help`, `pwd`, `time`) are built in; everything else is a program, so it works in pipelines. The first command of a pipeline gets the console's input and Ctrl+C; the others end when their pipe closes.

## Rejected alternatives
- **`init` reading files**: `init` would call `fs`, and `fs` calls `init` (heap, PCI, DMA): a deadlock waiting to happen.
- **A loader process** started by `init` for each program: one more process per spawn, slower, and the same caller-supplies-the-image question.
- **Passing caps for handles**: programs would manage free cap slots, and `fs` could not revoke a handle in a dead process (ADR-21).
- **A pipe server**: one more process and IPC hop; `fs` already has handles, sessions and the ended-client notices.

## Consequences
- Any program can start any image it can read (no permission check on execution yet): earlier must check execute rights where the image is read.
- The ELF is read in 64 KiB requests through the session region rather than one large read into the `EXEC` buffer; `ls` still prints its first line 0.37 ms after the spawn starts (budget 10 ms).
- Lines typed ahead while a program runs go to that program's line buffer if it is in line mode; `ui` now keeps its line count right when a raw reader takes such bytes (it panicked before).
- `init` keeps the shell image in its heap (+95 KB of `init` RAM once the shell runs).

## Effect on simplicity, resources and speed
`/bin/core` 92 KB (budget 512 KB), `/bin` 276 KB (budget 2 MB). Enter to the first line of `ls` 0.37 ms; `cat` 10 MiB `| grep x | wc -l` 70 ms (budget 1 s). No new process, no kernel change.
