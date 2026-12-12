//! seOS's boot slot chooser (earlier spike, the remote-update plan): a UEFI application at
//! `\EFI\BOOT\BOOTAA64.EFI`. It finds the GPT partition of seOS's boot slot A on a disk, reads
//! it (the seL4 elfloader's EFI image, with the kernel and `init`), and starts it from memory
//! (`LoadImage`, `StartImage`). No dependency: the few UEFI calls it needs are declared here.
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

/// seOS's boot slot A partition type, as GPT stores it (the first three fields little-endian):
/// 6f6c3e9e-2b8a-4b1d-9c55-5e05b0070a01.
const SLOT_A: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0a, 0x01,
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
    load_image: extern "efiapi" fn(u8, Handle, *mut c_void, *mut c_void, usize, *mut Handle) -> Status,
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
}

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

    /// Prints an ASCII line on the firmware's console.
    fn say(&self, text: &str) {
        let mut buf = [0u16; 128];
        let n = text.len().min(buf.len() - 3);
        for (d, b) in buf.iter_mut().zip(text.bytes().take(n)) {
            *d = b as u16;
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
        unsafe { ((*io).read_blocks)(io, (*(*io).media).media_id, lba, bytes, buf.cast()) == SUCCESS }
    }

    /// Slot A's first block and block count on a whole disk `io`, if its GPT has one.
    fn slot_a(&self, io: *mut BlockIo) -> Option<(u64, u64)> {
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
        t.chunks(size).take(count).find(|e| e[..16] == SLOT_A).map(|e| {
            let (first, last) = (le64(e, 32), le64(e, 40));
            (first, last + 1 - first)
        })
    }
}

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, st: *const SystemTable) -> Status {
    let efi = Efi { st };
    efi.say("seOS chooser: looking for boot slot A");
    let mut n = 0usize;
    let mut handles: *mut Handle = ptr::null_mut();
    if (efi.boot().locate_handle_buffer)(BY_PROTOCOL, &BLOCK_IO, ptr::null_mut(), &mut n, &mut handles)
        != SUCCESS
    {
        efi.say("seOS chooser: no block device");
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
        let Some((first, blocks)) = efi.slot_a(io) else {
            continue;
        };
        let bytes = (blocks * media.block_size as u64) as usize;
        let Some(buf) = efi.pages(bytes) else {
            efi.say("seOS chooser: no memory for the slot");
            return 1;
        };
        if !efi.read(io, first, buf, bytes) {
            efi.say("seOS chooser: cannot read slot A");
            return 1;
        }
        efi.say("seOS chooser: starting slot A");
        let mut child: Handle = ptr::null_mut();
        let s = (efi.boot().load_image)(0, image, ptr::null_mut(), buf.cast(), bytes, &mut child);
        if s != SUCCESS {
            efi.say("seOS chooser: the firmware refused slot A's image");
            return s;
        }
        return (efi.boot().start_image)(child, ptr::null_mut(), ptr::null_mut());
    }
    efi.say("seOS chooser: no disk with boot slot A");
    1
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
