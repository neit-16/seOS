# Accounts, passwords and permissions

## Logging in

After the machine starts you see:

```
seOS login:
```

Type your user name, then your password (it is not shown). A wrong name or password gets `Login incorrect`, without saying which was wrong; after 5 failures in a row the prompt waits 30 seconds. Once logged in, the shell starts in your home directory (`/home/<name>`, `/root` for root). `exit` or `logout` brings back the login screen.

## Demo accounts

The image comes with three accounts. **Their passwords are their names, and each must choose a new password at its first login.** Do this before the machine is used for anything real.

| User | Password at first login | uid | Groups | Home |
|---|---|---|---|---|
| `root` | `root` | 0 | `root` | `/root` |
| `alice` | `alice` | 1000 | `users`, `admin` (may use `sudo`) | `/home/alice` |
| `bob` | `bob` | 1001 | `users` | `/home/bob` |

A new password must have at least 4 characters and differ from the old one; you type it twice.

## Commands

| Command | Does |
|---|---|
| `whoami` | Your user name |
| `id` | Your uid, gid and groups |
| `passwd` | Change your password (root: `passwd <user>` sets anyone's) |
| `sudo <command> [arguments]` | Run a command as root; for members of `admin`, after typing your own password. Others: `sudo: <name> is not allowed to run commands as root` |
| `useradd <name>` | Root only: create an account (next free uid, group `users`, home `/home/<name>`); you choose its first password |
| `userdel <name>` | Root only: remove an account (its home directory stays) |
| `chmod <octal> <path>...` | Change permissions (owner or root): `chmod 600 secret.txt` |
| `chown <user>[:<group>] <path>...` | Change owner (root only) |
| `ls -l` | Shows permissions, owner and group |

## Permissions

Every file and directory has an owner, a group and `rwx` bits for the owner, the group and everybody else, as on other Unix-like systems. `ls -l` shows them: `-rw------- alice users secret.txt` is readable and writable by `alice` only.

- Reading a file needs `r`, changing it `w`; running a program needs `x`.
- Entering a directory (or using a path through it) needs `x`; listing it needs `r`; creating or removing files in it needs `w` and `x`.
- In `/tmp` (mode `1777`) everybody may create files, but only the owner removes them.
- New files are `rw-r--r--` (644), new directories `rwxr-xr-x` (755), owned by you.
- `root` may do everything except run a file with no `x` bit at all.

Refused operations print `permission denied`. The checks are made by the file server itself, so a program cannot get around them.

## Account files

`/etc/users` holds the accounts with their password hashes (Argon2id, salted); only root can read it. `/etc/names` (user names and ids) and `/etc/groups` (`name:gid:members`) are readable by everyone. Use the commands above rather than editing these files.

## System log

`logs` shows the system log (`/var/log/system.log`, readable by root and the `admin` group): service restarts, crashes, logins, failed logins and `sudo` use. See `services.md`.
