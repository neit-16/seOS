# ADR-64: The slots' state, applying an update, and going back

**Status:** Accepted.

## Context

- The A/B disk (ADR-62) has two boot slots and two system slots. Before this, the system always started and mounted slot A.
- A signed bundle (ADR-63) can be checked, but nothing wrote it anywhere.
- **A new system must prove itself before it replaces the old one.** If it does not start, hangs, or never brings its services up, the machine must go back on its own:
  - the watchdogs reset a hung machine, or one whose `init` panicked (ADR-60, ADR-61).
- **The chooser runs before seOS, and seOS runs after the chooser.** They share no memory, so whatever one tells the other goes through the disk.

## Decision

**The slots' state** (`crates/slots`, no dependency, host tested) lives on the raw `seos-state` partition. It records:
- the active slot (the one that boots);
- the slot on trial and its tries left;
- the slot the chooser started last;
- whether each slot holds a whole system;
- each slot's version.

**It is written as two copies, in turn** (bytes 0 and 4096), each with a sequence number and a CRC-32. The newest good copy wins, so a power cut while one copy is written leaves the other. A disk with no good copy is a fresh one: slot A.

**The chooser** (`boot/chooser`, UEFI, 6.6 KB):
1. reads the state;
2. picks a slot: the one on trial if it has tries left (it takes one); otherwise the active one (or the other, if the active one is not whole);
3. records which one it started, and writes the state back if anything changed;
4. starts that slot.

If the firmware refuses a slot's image, its trial ends (no tries left) and the other slot starts.

**`fs`:**
- mounts the system slot the chooser started (`State::running`);
- gives root raw reads and writes of the state and of **the slot not running** (`abi::fs::SLOT_READ` / `SLOT_WRITE`). The running slot can never be written.
- The writes go through the block cache's pages: the cache is written back first and forgotten after.
- A write of the state is a barrier: everything written before it, the slot included, is on the medium first.

**`update`** (coreutils, root):

| Command | What it does |
|---|---|
| `apply <bundle>` | See the steps below |
| `fetch <url>` | Downloads the bundle with `/bin/fetch` to `/var/update.upd`, then applies it (and removes it) |
| `rollback` | Puts the other slot, if whole, on trial the same way |
| `status` | Shows each slot: version, running, starts by default, on trial, trial failed, not whole |

`update apply <bundle>`:
1. checks the bundle (ADR-63);
2. marks the slot not running as not whole;
3. writes it:
   - the boot image, then every block of the system slot (zeros between the records);
   - hashing the bundle again on the way, in case the file changed since the check;
4. reads both parts back and checks them against the signed hashes;
5. puts the slot on trial with 2 tries, then restarts.

**`svcmgr` confirms a trial:**
- once it has run a minute with no service or daemon crash in the last minute, the running slot becomes the active one;
- if the trial is not confirmed 5 minutes after boot, `svcmgr` restarts the machine, and the chooser counts the try.

**The chooser goes back once the tries are spent.** A boot that fails in any of these ways costs one try:
- the firmware refuses the image;
- a hang or an `init` panic (a watchdog's reset);
- a power cut;
- no confirmation within 5 minutes.

## Rejected alternatives

| Alternative | Why not |
|---|---|
| The slot to boot as a UEFI variable (`BootNext`) | seOS cannot reach the firmware's variables after `ExitBootServices`; the chooser would still need the trial's count somewhere seOS writes |
| One copy of the state, written in place | A power cut in the middle of the write leaves no state; the chooser would fall back to A whatever ran |
| `update` writing the slots through files in `/dev` | `fs` has no device files; two control operations, root only, are smaller and say what they are |
| The new slot confirmed by `init` | `init` knows nothing of services' health (ADR-46); `svcmgr` does |
| Confirming as soon as the login prompt shows | A system that comes up and then loses a service in a crash loop would become the default |
| More tries (3 or more) | Each failed try is a boot that can take up to 5 minutes |

## Consequences

**Remote updates work end to end:** `scp` a bundle and `update apply` it, or `update fetch <url>`. Two failed tries bring the old system back with no one at the machine.

**`-kernel` boots** (QEMU's development path) do not go through the chooser. `fs` mounts the slot the chooser last started.

**A failed trial stays in the state** (`update status`: "its trial failed") until the next update or `rollback` writes the slot.

**Tests** (QEMU `uefi`, `vbox-test`), one boot sequence each:
- A to B;
- B to A;
- a refused boot image;
- a power cut while writing.

The chooser's and the state's rules are host tested (`slots`), including a torn copy and the sequence number's wrap.

**Not covered by the tests on purpose:** a trial that hangs until the watchdog resets it twice. Each try waits out the watchdog's 4.5 minutes during the boot. The watchdogs' reset is tested on its own (ADR-60, ADR-61), and what the chooser does after it is host tested.
