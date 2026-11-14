# Resource management in `init`. Code: `crates/resource` (algorithms, tested on the host) and `servers/init/src/{kernel,res,vspace,heap}.rs` (the seL4 side).

## Allocation model

- **Every object is the only child of an untyped piece of exactly its size.** To get that piece we take a free untyped and halve it repeatedly (buddy style) until the size matches.
- **Freeing = `revoke` of the parent piece.** This deletes the object and every cap derived from it, such as badged copies or copies in other processes. The parent then has no children, so seL4 resets its watermark and the piece can be reused at once. The 10,000-round create/destroy test shows no byte is lost.
- **Untyped classes:** separate free lists for RAM and for device memory, per power-of-two size. `alloc_device(paddr)` splits device untypeds until it gets exactly the frame containing `paddr`.
- **Pools per owner (`Owner`):**
  - Each object belongs to an owner: `ROOT`, `TEST`, and one per process (256 owners).
  - An owner has a byte limit; going over it returns `OutOfMemory` and never takes from another pool.
  - Device memory is not charged to the pool.
  - `free_owner` frees everything an owner holds, for use when a process exits.
- **Leak checks:** `ram_free()` and `slots_free()` must come back to the same values after any create/destroy cycle (untyped pieces split in a first round keep their slots).
- **No heap:** every list is a doubly linked list inside one `Meta` array, with one entry per slot of the root CNode.
  - This lets `init`'s heap get frames from this allocator without re-entering itself.
  - Rule: code inside `res::with(|r| ...)` **must not use the heap**. If it does, the `RefCell` panics at once instead of hanging silently.

### Known limitations

| Limitation | Effect | When to address |
|---|---|---|
| Buddy halves merge only when slots run short | Above a quarter of the CNode free, split pieces are kept for reuse (fast `spawn`); below, freed halves merge back (a revoke of their parent) and give their slots back | — |
| Root CNode fixed at 2^14 slots | About 16,000 caps in `init` at most; every frame takes one, so program heaps grow in 2 MiB pages where they can | Two-level CSpace if slots run short again (`METRIC init_slots_free` in test builds) |

## `init` CSpace layout

The root CNode has 2^14 = 16,384 slots (`KernelRootCNodeSizeBits` in `kernel/config.cmake`; must match `res::CNODE_SLOTS`).

| Slots | Contents |
|---|---|
| 0 … ~20 | seL4 initial caps (TCB, CNode, VSpace, IRQ control, ASID control, …) |
| `bootinfo.user_image_frames` range | Frames of the `init` image |
| `bootinfo.untyped` range | Root untypeds: managed by the allocator, split as needed |
| `bootinfo.empty` range | Free slots: handed out for objects, untyped pieces and IRQ handler caps |

## `init` VSpace layout

| Virtual address | Used for |
|---|---|
| `0x20_0000` | `init` image (code, data, `.bss`) loaded by seL4 |
| `0x10_0000_0000` (64 MiB reserved) | Heap: dlmalloc. Maps 256 KiB on first use, grows in 4 KiB pages, and returns frames when dlmalloc trims its free tail |
| `0x20_0000_0000`, `0x30_0000_0000`, `0x40_0000_0000` | Self-test only (RAM, and the PL031 RTC's registers; mapped, then freed) |

Missing page tables are created automatically: when `frame_map` reports a missing level, `vspace::map` maps a new `PT`, which the kernel puts at the highest missing level, and retries. They belong to the same owner as the frame, so they are freed together.

`Rights` has no read-write-execute variant, and pages without X are mapped `ExecuteNever`, so W^X is enforced by the CPU. `Rights::Device` maps MMIO registers uncached and never executable.

## `init` RAM (release build, after the self-test)

| Part | Size |
|---|---|
| Image (code + `.bss`, including the 512 KiB `Meta` array and the 64 KiB heap frame table) | ~ 708 KiB |
| Root CNode (16,384 × 32 B) | 512 KiB |
| Allocated (64 KiB heap + page tables) | 80 KiB |
| **Total (`init_ram_bytes`)** | **1.27 MiB** (budget 2 MiB; aarch64) |
