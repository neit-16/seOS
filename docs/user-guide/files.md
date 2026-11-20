# Files

Your files are kept on the virtual disk and are still there after `shutdown` or `reboot`. The prompt shows where you are: `/docs> ` means the current directory is `/docs`.

## Commands

| Command | Does |
|---|---|
| `ls [-l] [path]` | List a directory (`-l`: kind, size, date). Directories end with `/` |
| `cd [path]` | Change directory (`cd` alone: back to `/`; `cd ..`: up one) |
| `pwd` | Print the current directory |
| `cat <file>...` | Print files |
| `echo <words> > <file>` | Write a line to a file (replacing it); `>>` adds at the end |
| `touch <file>...` | Create empty files |
| `mkdir <dir>...` | Create directories |
| `rm <file>...`, `rm -r <dir>` | Remove files; `-r` removes a directory and everything in it |
| `mv <from> <to>` | Move or rename (into `<to>` when it is a directory) |
| `cp <from> <to>` | Copy a file |
| `df` | Disk size, used and free space |
| `sync` | Write everything cached to the disk now (done anyway within a second) |

Paths can be absolute (`/docs/note.txt`) or relative to the current directory (`note.txt`, `../other`).

Example:

```
/> mkdir docs
/> cd docs
/docs> echo "xin chao" > note.txt
/docs> ls -l
-          9  2026-11-12 13:27  note.txt
/docs> cat note.txt
xin chao
```

## Where things are

- `/` is the disk. `/etc/fs` holds the file system's settings (`cache_kib=`: memory for the disk cache; `tmp_kib=`: the most `/tmp` holds, 2048 by default, at most 16384, and `fs`'s memory budget in `/etc/services` must hold it).
- `/tmp` is in memory: fast, at most 512 KiB, emptied at every start. Files cannot be moved between `/tmp` and the disk with `mv`; use `cp` then `rm`.

## Messages

`no such file or directory`, `already exists`, `not a directory`, `is a directory` (use `rm -r`), `directory not empty`, `disk full`.

## Reading the disk on the computer

The disk is a standard disk image: an EFI partition and an ext2 partition (see `docs/adr/0021-files-ext2-and-disk-layout.md`). macOS cannot mount ext2; with e2fsprogs (`brew install e2fsprogs`) you can read it, for example after a QEMU run:

```
cargo xtask disk            # a fresh, empty disk (target/qemu/disk.img); `run` keeps the current one
debugfs -R "ls -l /" target/qemu/disk.img?offset=68157440
```

(`68157440` is where the ext2 partition starts: 65 MiB, after the 64 MiB EFI partition.)
