//! seOS's boot slot chooser (earlier spike, ADR-62; the slots' state: earlier, ADR-64): a
//! UEFI application at `\EFI\BOOT\BOOTAA64.EFI`. On the disk with seOS's boot slots it reads
//! the slots' state (`slots`), picks a slot (one on trial takes a try), writes the state back,
//! reads that slot (the seL4 elfloader's EFI image, with the kernel and `init`) and starts it
//! from memory (`LoadImage`, `StartImage`). An image the firmware refuses ends its trial: the
//! other slot starts. No dependency but `slots`: the few UEFI calls it needs are declared here.
#![no_std]
#![no_main]

use core::ffi::c_void;
use core::ptr;

type Handle = *mut c_void;
type Status = usize;
const SUCCESS: Status = 0;

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const BLOCK_IO: Guid = Guid(
    0x964e_5b21,
    0x6459,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

/// seOS's partition types, as GPT stores them (the first three fields little-endian; the same
/// as `abi::disk`): boot slots A and B (6f6c3e9e-2b8a-4b1d-9c55-5e05b0070a01, …0b01), the
/// slots' state (5e0557a7-6d6e-4c6b-9a3a-00000000 0501).
const SLOT_A: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0a, 0x01,
];
const SLOT_B: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0b, 0x01,
];
const STATE: [u8; 16] = [
    0xa7, 0x57, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x05, 0x01,
];

#[repr(C)]
struct TableHeader {
    signature: u64,
    revision: u32,
    size: u32,
    crc: u32,
    reserved: u32,
}

#[repr(C)]
struct TextOutput {
    reset: usize,
    output_string: extern "efiapi" fn(*mut TextOutput, *const u16) -> Status,
}

#[repr(C)]
struct SystemTable {
    hdr: TableHeader,
    vendor: *const u16,
    revision: u32,
    con_in_handle: Handle,
    con_in: *mut c_void,
    con_out_handle: Handle,
    con_out: *mut TextOutput,
    stderr_handle: Handle,
    stderr: *mut c_void,
    runtime: *mut c_void,
    boot: *const BootServices,
}

/// The boot services this needs, at their places in the table.
#[repr(C)]
struct BootServices {
    hdr: TableHeader,
    _before_pages: [usize; 2],
    allocate_pages: extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    _before_handle_protocol: [usize; 13],
    handle_protocol: extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    _before_load_image: [usize; 5],
    load_image:
        extern "efiapi" fn(u8, Handle, *mut c_void, *mut c_void, usize, *mut Handle) -> Status,
    start_image: extern "efiapi" fn(Handle, *mut usize, *mut *mut u16) -> Status,
    _before_locate_handle_buffer: [usize; 12],
    locate_handle_buffer:
        extern "efiapi" fn(u32, *const Guid, *mut c_void, *mut usize, *mut *mut Handle) -> Status,
}

#[repr(C)]
struct Media {
    media_id: u32,
    removable: u8,
    present: u8,
    logical_partition: u8,
    read_only: u8,
    write_caching: u8,
    block_size: u32,
    io_align: u32,
    last_block: u64,
}

#[repr(C)]
struct BlockIo {
    revision: u64,
    media: *const Media,
    reset: usize,
    read_blocks: extern "efiapi" fn(*mut BlockIo, u32, u64, usize, *mut c_void) -> Status,
    write_blocks: extern "efiapi" fn(*mut BlockIo, u32, u64, usize, *const c_void) -> Status,
    flush_blocks: extern "efiapi" fn(*mut BlockIo) -> Status,
}

/// A partition: first block, block count.
type Part = (u64, u64);

const ALLOCATE_ANY_PAGES: u32 = 0;
const LOADER_DATA: u32 = 2;
const BY_PROTOCOL: u32 = 2;

struct Efi {
    st: *const SystemTable,
}

impl Efi {
    fn boot(&self) -> &BootServices {
        // SAFETY: the firmware's system table, valid until ExitBootServices (the elfloader's).
        unsafe { &*(*self.st).boot }
    }

    /// Prints a line of ASCII `parts` on the firmware's console.
    fn say(&self, parts: &[&str]) {
        let mut buf = [0u16; 128];
        let mut n = 0;
        for b in parts.iter().flat_map(|p| p.bytes()).take(buf.len() - 3) {
            buf[n] = b as u16;
            n += 1;
        }
        buf[n] = b'\r' as u16;
        buf[n + 1] = b'\n' as u16;
        // SAFETY: the console the firmware gave; a NUL-terminated UCS-2 string.
        unsafe {
            let out = (*self.st).con_out;
            ((*out).output_string)(out, buf.as_ptr());
        }
    }

    /// `bytes` of fresh memory, page aligned (any block device's alignment).
    fn pages(&self, bytes: usize) -> Option<*mut u8> {
        let mut at = 0u64;
        let s = (self.boot().allocate_pages)(
            ALLOCATE_ANY_PAGES,
            LOADER_DATA,
            bytes.div_ceil(4096),
            &mut at,
        );
        (s == SUCCESS).then_some(at as *mut u8)
    }

    fn read(&self, io: *mut BlockIo, lba: u64, buf: *mut u8, bytes: usize) -> bool {
        // SAFETY: a block device the firmware gave; `buf` holds `bytes`.
        unsafe {
            ((*io).read_blocks)(io, (*(*io).media).media_id, lba, bytes, buf.cast()) == SUCCESS
        }
    }

    fn write(&self, io: *mut BlockIo, lba: u64, buf: *const u8, bytes: usize) -> bool {
        // SAFETY: as `read`.
        unsafe {
            ((*io).write_blocks)(io, (*(*io).media).media_id, lba, bytes, buf.cast()) == SUCCESS
                && ((*io).flush_blocks)(io) == SUCCESS
        }
    }

    /// Boot slots A and B and the slots' state on a whole disk `io`, if its GPT has slot A.
    fn partitions(&self, io: *mut BlockIo) -> Option<[Option<Part>; 3]> {
        // SAFETY: as `read`.
        let bs = unsafe { (*(*io).media).block_size } as usize;
        let head = self.pages(bs)?;
        if !self.read(io, 1, head, bs) {
            return None;
        }
        // SAFETY: `head` holds one block.
        let h = unsafe { core::slice::from_raw_parts(head, bs) };
        if &h[..8] != b"EFI PART" {
            return None;
        }
        let le64 = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let le32 = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let (entries, count, size) = (le64(h, 72), le32(h, 80) as usize, le32(h, 84) as usize);
        let bytes = (count * size).next_multiple_of(bs);
        let table = self.pages(bytes)?;
        if size < 128 || !self.read(io, entries, table, bytes) {
            return None;
        }
        // SAFETY: `table` holds the entries just read.
        let t = unsafe { core::slice::from_raw_parts(table, bytes) };
        let find = |kind: &[u8; 16]| {
            t.chunks(size)
                .take(count)
                .find(|e| e[..16] == *kind)
                .map(|e| {
                    let (first, last) = (le64(e, 32), le64(e, 40));
                    (first, last + 1 - first)
                })
        };
        find(&SLOT_A)?;
        Some([find(&SLOT_A), find(&SLOT_B), find(&STATE)])
    }

    /// The slots' state, if the disk has its partition (disks made do not).
    fn load(&self, io: *mut BlockIo, state: Part, bs: usize) -> Option<slots::State> {
        let bytes = 2 * slots::COPY;
        let buf = self.pages(bytes)?;
        if state.1 * (bs as u64) < bytes as u64 || !self.read(io, state.0, buf, bytes) {
            return None;
        }
        // SAFETY: `buf` holds the two copies just read.
        Some(slots::State::load(unsafe {
            core::slice::from_raw_parts(buf, bytes)
        }))
    }

    /// Writes `st`'s next copy; false if the disk refused.
    fn store(&self, io: *mut BlockIo, state: Part, bs: usize, st: &mut slots::State) -> bool {
        let (at, copy) = st.store();
        let Some(buf) = self.pages(copy.len()) else {
            return false;
        };
        // SAFETY: fresh pages of the copy's size.
        unsafe { ptr::copy_nonoverlapping(copy.as_ptr(), buf, copy.len()) };
        self.write(io, state.0 + (at / bs) as u64, buf, copy.len())
    }

    /// Reads `slot` and starts it; returns only if that failed (the firmware's status).
    fn start(&self, image: Handle, io: *mut BlockIo, slot: Part, bs: usize) -> Status {
        let bytes = (slot.1 * bs as u64) as usize;
        let Some(buf) = self.pages(bytes) else {
            return 1;
        };
        if !self.read(io, slot.0, buf, bytes) {
            return 1;
        }
        let mut child: Handle = ptr::null_mut();
        let s = (self.boot().load_image)(0, image, ptr::null_mut(), buf.cast(), bytes, &mut child);
        if s != SUCCESS {
            return s;
        }
        (self.boot().start_image)(child, ptr::null_mut(), ptr::null_mut())
    }
}

fn letter(slot: u8) -> &'static str {
    if slot == 0 { "A" } else { "B" }
}

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, st: *const SystemTable) -> Status {
    let efi = Efi { st };
    efi.say(&["seOS chooser: looking for the boot slots"]);
    let mut n = 0usize;
    let mut handles: *mut Handle = ptr::null_mut();
    if (efi.boot().locate_handle_buffer)(
        BY_PROTOCOL,
        &BLOCK_IO,
        ptr::null_mut(),
        &mut n,
        &mut handles,
    ) != SUCCESS
    {
        efi.say(&["seOS chooser: no block device"]);
        return 1;
    }
    for k in 0..n {
        // SAFETY: `n` handles from the firmware.
        let h = unsafe { *handles.add(k) };
        let mut io: *mut c_void = ptr::null_mut();
        if (efi.boot().handle_protocol)(h, &BLOCK_IO, &mut io) != SUCCESS {
            continue;
        }
        let io = io.cast::<BlockIo>();
        // SAFETY: a block device the firmware gave.
        let media = unsafe { &*(*io).media };
        if media.logical_partition != 0 || media.present == 0 {
            continue;
        }
        let Some([a, b, state]) = efi.partitions(io) else {
            continue;
        };
        let bs = media.block_size as usize;
        let boot = [a, b];
        // No state partition (a disk made): slot A, nothing written.
        let mut st = state.and_then(|p| efi.load(io, p, bs));
        let mut slot = match st.as_mut() {
            Some(s) => {
                let before = s.clone();
                let slot = s.choose();
                if *s != before && !efi.store(io, state.unwrap(), bs, s) {
                    efi.say(&["seOS chooser: cannot write the slots' state"]);
                }
                slot
            }
            None => 0,
        };
        loop {
            let tries = st.as_ref().filter(|s| s.on_trial()).map(|s| s.tries);
            match tries {
                Some(0) => efi.say(&[
                    "seOS chooser: starting slot ",
                    letter(slot),
                    " (on trial, its last try)",
                ]),
                Some(_) => efi.say(&["seOS chooser: starting slot ", letter(slot), " (on trial)"]),
                None => efi.say(&["seOS chooser: starting slot ", letter(slot)]),
            }
            let status = match boot[slot as usize] {
                Some(p) => efi.start(image, io, p, bs),
                None => 1,
            };
            // Back here: the slot's image was refused (or it returned).
            efi.say(&["seOS chooser: slot ", letter(slot), " did not start"]);
            let next = st.as_mut().and_then(|s| {
                let next = s.refused(slot)?;
                if !efi.store(io, state.unwrap(), bs, s) {
                    efi.say(&["seOS chooser: cannot write the slots' state"]);
                }
                Some(next)
            });
            match next {
                Some(n) if n != slot => slot = n,
                _ => return status,
            }
        }
    }
    efi.say(&["seOS chooser: no disk with boot slot A"]);
    1
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
