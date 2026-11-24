# ADR-41: Symbolic and hard links, followed only inside what a module is given

**Status:** Accepted.

## Context
ADR-40 offered all of WASI Preview 1 but links: `path_symlink` and `path_link` answered `ENOTSUP`. 7 of the 72 official tests failed for it, and software that makes links (archive tools, package layouts, lock files made with `link()`) could not run.

ADR-37 kept links out because a symbolic link is the classic way out of a sandbox: a link `out -> /etc` in a directory given would lead a module to `/etc`. Two more things turned up while looking at the code:
- `ext2` read a symbolic link's inode as `Kind::Other`, and `fs` opened and read it as a file. A short link keeps its target in the inode's block pointers, so reading it read whatever disk blocks those bytes numbered, and removing it would have freed them.
- `/tmp`'s RAM file system gave every node one name and one parent: it could not hold a hard link.

## Decision

### `fs` keeps links and follows none
- `ext2` and `/tmp` store symbolic links (`Kind::Symlink`; in ext2 as Linux does: a target under 60 bytes in the inode, a longer one, up to 4,095 bytes, in a block) and hard links (a link count per inode; `/tmp`'s directories hold names, not nodes).
- Data is read and written in regular files only: a symbolic link's inode is never taken for block numbers (`ext2::file_only`, `RamFs::file`), and freeing a short one frees no block.
- **No program's path follows a link**, a root daemon's included: a path through one is the new status `Loop`; opening one is `Loop` unless asked for the link itself (`open::LINK`, metadata and times only, never with `WRITE`). `STAT_PATH`, `UNLINK`, `RENAME` and `LINK` act on the link itself. So no link anyone makes can send another program somewhere else, `/tmp` races included.
- New requests: `SYMLINK` (as creating a file: write and search on the directory), `LINK`, `READLINK`.
- **Hard links:** never a directory, never between `/` and `/tmp`; only the file's owner or root, or a user who may read and write a plain file (no setuid or setgid bit), may name a file again: Linux's `protected_hardlinks`. Otherwise bob could keep root's file past its removal, or hold a name for a setuid program.

### `/bin/wasm` follows links, inside a directory given
- `sandbox::follow` (host tested, no I/O) walks a path one name at a time and asks for each whether it is a link. A target is taken from its link's directory; neither it nor `..` may lead above the directory descriptor the path starts from (as cap-std); an absolute target is refused (`ENOTCAPABLE`); more than 40 links on one path is `ELOOP`. The last name is followed only when the module asks (`LOOKUPFLAGS_SYMLINK_FOLLOW`).
- The result is a path of real directories below the directory given, which `fs` walks without following anything. If someone swaps a directory on it for a link meanwhile, `fs` answers `Loop`: the race can fail a call, never lead out.
- Most paths hold no link and no `..`: one `STAT_PATH` of the whole path tells (`Loop` means a link on the way), and only then does `/bin/wasm` walk it name by name.
- `path_symlink` refuses an absolute target when the link is made (as wasmtime does); a relative target is kept as written, and following it out fails later. `path_link` with `LOOKUPFLAGS_SYMLINK_FOLLOW` is `EINVAL`, as wasmtime answers.

### The proof
- `wasi-testsuite`: the 7 exceptions pass and the list is empty; the 2 tests that skipped dangling links now run them. The 9 link tests run again in a directory of `/tmp`.
- `escape.wasm`: a relative link pointing out, a link followed by `..`, an absolute link (refused when made), the disk's `box/out -> /etc`, a hard link out of the box: all blocked with their exact errno.
- Host tests: `ext2` (links made by `mke2fs -d` read back; made here, checked by `e2fsck`, every block given back) and `sandbox::follow` (20,000 random link layouts: the result always lies below the directory descriptor).

## Rejected alternatives
- **Approving the 7 exceptions** (ADR-40's proposal): the maintainer wanted them fixed.
- **`fs` follows links for everyone**, with a "beneath" mode for `/bin/wasm` (Linux's `openat2(RESOLVE_BENEATH)`): one request per path, but every native program, daemons included, would then follow links: `/tmp` symlink races, and a link in a user's directory leading a root program elsewhere. `fs` would also have to carry each module's root in every request.
- **Only hard links** (they lead nowhere new): would leave 6 of the 7 tests failing.

## Consequences
- Software built for `wasm32-wasip1` that makes or reads links runs unchanged.
- Native seOS programs see links (`ls -l` marks them `l`) but none follows them: `cd` to one says it is not a directory, and a path through one fails with "a symbolic link (not followed)".
- A WebAssembly path with `..` or a link costs one `STAT_PATH` per name (two for a link). A plain path costs one more `STAT_PATH` than before.
- `FileStat` carries the link count (`links`, in what was padding), so `nlink` is right.
