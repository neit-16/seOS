# Commands in /bin/core

All these commands are one program, `/bin/core`; `/bin/ls` and the others are small files that point to it. Every command accepts `--help` (one line about it), exits with 0 when it succeeded and another number when it failed, and reads its input as a stream: it works on files of any size in little memory (except `sort`, which holds its input, at most 4 MiB). Without file arguments, the text commands read their input (`cat file | grep x`).

| Command | Does |
|---|---|
| `cat [file]...` | Print files |
| `chmod <octal> <path>...` | Change permissions (owner or root), see `accounts.md` |
| `chown <user>[:<group>] <path>...` | Change owner and group (root only) |
| `cp <from> <to>` | Copy a file (into `<to>` if it is a directory); a new copy keeps the source's permissions |
| `date [-s seconds]` | Date and time (UTC) and where it came from (`ntp`, `rtc`, `set by hand`); root sets it with `-s` |
| `df` | Disk size, used and free space |
| `echo <words>` | Print its arguments |
| `edit <file>` | Edit a text file (see `editor.md`) |
| `env` | Print the environment |
| `false`, `true` | Exit with 1 / 0 |
| `fetch [-v] [-I] [-X method] [-d data] [-H header] [--cacert ca.pem] [-o file [-C -]] <url>` | HTTP and HTTPS like `curl`, its own program `/bin/fetch` (see `network.md`) |
| `find [dir] [-name pattern]` | Paths under `dir` whose name matches (`*` and `?` wildcards) |
| `free` | Memory: total, used, free (KiB) |
| `grep [-i] [-n] <text> [file]...` | Lines containing `text` (`-i`: ignore ASCII case, `-n`: line numbers). Exit 1 when nothing matched |
| `head [-n N] [file]...`, `tail [-n N] [file]...` | First / last N lines (10 by default) |
| `nc [-l] [-u] [-v] [-w seconds] [host] port` | TCP/UDP client or server (see `network.md`) |
| `ss [-t] [-u] [-l] [-a]` | Open sockets |
| `dig [@server] name [type]` | DNS question to a server (see `network.md`) |
| `fw list\|reload\|allow …\|deny …` | The firewall, root only (see `network.md`) |
| `sftp-server` | SFTP on stdin and stdout; `sshd` starts it for `scp` and `sftp` (see `network.md`) |
| `ssh-keygen -t ed25519 [-f file] [-C comment] -N ''`, `ssh-keygen -l -f file.pub` | A new SSH key, or a key's fingerprint (its own program, sharing `/bin/sshd`) |
| `traceroute [-6] [-I] [-m hops] host` | Routers on the way to a host |
| `capture [-c N] [-t s] [-w file.pcap] [filter]` | Packet capture, root only |
| `netperf -s \| -c host [-u]` | Network speed |
| `httpd [--tls] [port] [dir]` | Web server for a directory, HTTP or HTTPS; its own program `/bin/httpd` (see `network.md`) |
| `id` | Your user id, group id and groups |
| `ifconfig` | Network address, gateway, DNS (see `network.md`) |
| `kill <pid>\|<name>` | End a process, or every process of that name (your own; root: any) |
| `logs` | The system log (root and `admin`), see `services.md` |
| `ls [-l] [path]...` | List directories (`-l`: permissions, owner, group, size, date); directories end with `/` |
| `lspci` | PCI devices |
| `mkdir <dir>...` | Create directories |
| `mv <from> <to>` | Move or rename (into `<to>` if it is a directory; not between `/tmp` and the disk) |
| `ping [-4] [-6] [-c N] [-s bytes] [-t ttl] <host>` | ICMP echo with round-trip times; Ctrl+C prints the statistics |
| `ps` | Processes: PID, state (`running`, `waiting`, `server`), memory, name |
| `reboot`, `shutdown` | Restart / power off the machine (cached files are written first); root only |
| `rm [-r] <path>...` | Remove files; `-r` also directories and their contents |
| `sleep <N>` | Wait N seconds |
| `sort [file]...` | Sort lines (byte order) |
| `svc list`, `svc restart <name>` | System services; restarting is for root (`services.md`) |
| `sync` | Write cached file data to the disk now |
| `touch <file>...` | Create empty files |
| `uniq [file]...` | Drop repeated adjacent lines |
| `uptime` | Time since the machine started |
| `usbdisk` | USB sticks (root): `usbdisk` lists them; `usbdisk read <slot\|-> <file> [first [count]]` copies blocks (all by default) into a file; `usbdisk write <slot\|-> <file> [first]` copies a file onto the stick from block `first`. `-`: the only stick. Raw blocks: a stick's files are not read |
| `wc [-l] [-w] [-c] [file]...` | Count lines, words, bytes |
| `which <name>...` | Where a command is (searches `PATH`) |
| `whoami` | Your user name |

Regular expressions are not supported in this version: `grep` and `find` match plain text and wildcards.
