//! Process manager: starts programs from the ELF images built into `init`, serves
//! their requests (`abi`), handles their faults, and frees everything a process held when it
//! ends. Every object of a process is charged to its own allocator owner, so `free_owner` is the
//! whole cleanup: no per-cap bookkeeping, no RAII.

extern crate alloc;

use abi::PAGE;
use alloc::vec::Vec;
use resource::{Allocator, Error as ResError, Owner, Slot};
use sel4::init_thread::slot::{ASID_POOL, TCB, VSPACE};
use sel4::{CapRights, FrameObjectType, ObjectBlueprint, TranslationTableObjectType};

use crate::kernel::{Sel4, abs, cap, code};
use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

pub type Pid = u32;

/// The multi-call binary of sample programs (ADR-11); the program name picks the command.
static DEMO: &[u8] = include_bytes!(env!("DEMO_ELF"));
const PROGRAMS: &[&str] = &[
    "hello",
    "exit",
    "counter",
    "spin",
    "crash",
    "wx",
    "hog",
    "keep",
    "peek",
    "pause",
    "ipc-server",
    "ipc-client",
];

/// Owners 0 and 1 are `ROOT` and `TEST`; each process gets one of the rest.
const FIRST_OWNER: usize = 2;
const MAX_PROCESSES: usize = resource::MAX_OWNERS - FIRST_OWNER;
/// RAM pool of each process.
pub const PROCESS_LIMIT: u64 = 16 << 20;
/// RAM that processes can never take: kept for the system servers.
pub const SYSTEM_RESERVE: u64 = 8 << 20;
/// Where `init` maps a frame for a moment to fill it.
const SCRATCH: usize = 0x60_0000_0000;

/// Fixed priorities (ADR-14). `init` runs at 255.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Focus = 60,
    Background = 50,
}

#[derive(Debug)]
#[allow(dead_code)] // fields are read through Debug, in logs
pub enum SpawnError {
    NoSuchProgram,
    /// No free process slot or hardware ASID (at most 255 address spaces, ADR-17).
    TooManyProcesses,
    BadElf(elf::Error),
    /// A page would be both writable and executable (W^X).
    WriteExecute,
    TooManyArgs,
    Resource(ResError),
}

impl From<ResError> for SpawnError {
    fn from(e: ResError) -> Self {
        SpawnError::Resource(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i64),
    /// Killed by `init` after a fault.
    Fault,
}

struct Process {
    pid: Pid,
    name: [u8; 16],
    tcb: Slot,
    vspace: Slot,
    /// Top of the heap (`abi::GROW`).
    brk: usize,
}

impl Process {
    fn name(&self) -> &str {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.name[..len]).unwrap_or("?")
    }
}

pub struct Processes {
    ep: Slot,
    procs: [Option<Process>; MAX_PROCESSES],
    next_pid: Pid,
}

fn owner_of(index: usize) -> Owner {
    (FIRST_OWNER + index) as Owner
}

impl Processes {
    pub fn new() -> Self {
        let ep = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Endpoint)).expect("init endpoint");
        Processes {
            ep,
            procs: [const { None }; MAX_PROCESSES],
            next_pid: 1,
        }
    }

    pub fn alive(&self) -> usize {
        self.procs.iter().flatten().count()
    }

    /// Starts program `name` with `args` (after the name); `handles` are copied into its CNode
    /// from `abi::CAP_HANDLES` on. The only way to create a process (ADR-11).
    pub fn spawn(
        &mut self,
        name: &str,
        args: &[&str],
        handles: &[Slot],
        priority: Priority,
    ) -> Result<Pid, SpawnError> {
        if !PROGRAMS.contains(&name) {
            return Err(SpawnError::NoSuchProgram);
        }
        if handles.len() > abi::MAX_HANDLES || name.len() > 16 {
            return Err(SpawnError::TooManyArgs);
        }
        let index = self
            .procs
            .iter()
            .position(Option::is_none)
            .ok_or(SpawnError::TooManyProcesses)?;
        let owner = owner_of(index);
        let pid = self.next_pid;
        res::with(|r| r.set_limit(owner, PROCESS_LIMIT));
        match build(owner, pid, self.ep, DEMO, name, args, handles, priority) {
            Ok((tcb, vspace)) => {
                self.next_pid += 1;
                let mut stored = [0; 16];
                stored[..name.len()].copy_from_slice(name.as_bytes());
                self.procs[index] = Some(Process {
                    pid,
                    name: stored,
                    tcb,
                    vspace,
                    brk: abi::HEAP_BASE,
                });
                Ok(pid)
            }
            Err(e) => {
                res::with(|r| r.free_owner(owner)).expect("free failed spawn");
                Err(e)
            }
        }
    }

    fn find(&self, pid: Pid) -> Option<usize> {
        self.procs
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.pid == pid))
    }

    /// Ends `pid` and frees everything it held. Unknown PIDs are ignored.
    pub fn kill(&mut self, pid: Pid) {
        if let Some(index) = self.find(pid) {
            // Deleting the TCB stops the thread; the VSpace takes its ASID back with it.
            res::with(|r| r.free_owner(owner_of(index))).expect("free process");
            self.procs[index] = None;
        }
    }

    pub fn kill_all(&mut self) {
        let pids: Vec<Pid> = self.procs.iter().flatten().map(|p| p.pid).collect();
        pids.into_iter().for_each(|p| self.kill(p));
    }

    /// Bytes of RAM charged to `pid`.
    pub fn ram(&self, pid: Pid) -> Option<u64> {
        let index = self.find(pid)?;
        Some(res::with(|r| r.owner(owner_of(index)).used))
    }

    pub fn set_priority(&self, pid: Pid, priority: Priority) -> bool {
        let Some(p) = self.find(pid).and_then(|i| self.procs[i].as_ref()) else {
            return false;
        };
        cap::<sel4::cap_type::Tcb>(p.tcb)
            .tcb_set_priority(TCB.cap(), priority as sel4::Word)
            .is_ok()
    }

    /// Serves messages until `pid` ends; other processes keep being served meanwhile.
    pub fn wait(&mut self, pid: Pid) -> Exit {
        loop {
            if let Some((who, exit)) = self.handle_next()
                && who == pid
            {
                return exit;
            }
        }
    }

    /// Receives and handles one message: a request or a fault. Returns the process that ended.
    pub fn handle_next(&mut self) -> Option<(Pid, Exit)> {
        let (info, badge) = cap::<sel4::cap_type::Endpoint>(self.ep).recv(());
        let pid = badge as Pid;
        let index = self.find(pid)?;
        let mr0 = sel4::with_ipc_buffer(|b| b.msg_regs()[0]);
        match info.label() {
            abi::EXIT => {
                self.kill(pid);
                Some((pid, Exit::Code(mr0 as i64)))
            }
            abi::GROW => {
                let start = self.grow(index, mr0 as usize);
                sel4::with_ipc_buffer_mut(|b| {
                    b.msg_regs_mut()[0] = start as sel4::Word;
                    sel4::reply(b, sel4::MessageInfo::new(0, 0, 0, 1));
                });
                None
            }
            abi::PAUSE => None,
            _ => {
                let fault = sel4::with_ipc_buffer(|b| sel4::Fault::new(b, &info));
                let name = self.procs[index].as_ref().map_or("?", |p| p.name());
                match fault {
                    sel4::Fault::VmFault(f) => log::warn!(
                        "pid {pid} ({name}): {} at {:#x}, pc {:#x}; killed",
                        if f.is_prefetch() {
                            "instruction fetch fault"
                        } else {
                            "data access fault"
                        },
                        f.addr(),
                        f.ip()
                    ),
                    other => log::warn!("pid {pid} ({name}): {other:?}; killed"),
                }
                self.kill(pid);
                Some((pid, Exit::Fault))
            }
        }
    }

    /// Maps `bytes` (rounded up to pages) of fresh RAM at the heap top; 0 if out of memory.
    fn grow(&mut self, index: usize, bytes: usize) -> usize {
        let owner = owner_of(index);
        let Some(p) = self.procs[index].as_mut() else {
            return 0;
        };
        let len = bytes.div_ceil(PAGE) * PAGE;
        if len == 0 || p.brk + len > abi::HEAP_BASE + (1 << 30) {
            return 0;
        }
        let vspace = cap(p.vspace);
        let start = p.brk;
        let mut frames = Vec::with_capacity(len / PAGE);
        for page in (start..start + len).step_by(PAGE) {
            match res::with(|r| map_new(r, owner, vspace, page, Rights::RW)) {
                Ok(frame) => frames.push(frame),
                Err(_) => {
                    // All or nothing: give back what this request already got.
                    res::with(|r| frames.iter().try_for_each(|&f| r.free(f))).expect("free");
                    return 0;
                }
            }
        }
        p.brk += len;
        start
    }
}

/// Allocates a frame for a process and maps it, refusing to eat into the system reserve.
fn map_new(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    vaddr: usize,
    rights: Rights,
) -> Result<Slot, ResError> {
    if r.ram_free() < SYSTEM_RESERVE + PAGE as u64 {
        return Err(ResError::OutOfMemory);
    }
    let frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
    vspace::map(r, owner, vspace, frame, vaddr, rights).inspect_err(|_| {
        let _ = r.free(frame);
    })?;
    Ok(frame)
}

/// Runs `fill` on a frame through a temporary mapping in `init`, then unmaps it.
fn fill_frame(
    r: &mut Allocator<Sel4>,
    frame: Slot,
    fill: impl FnOnce(&mut [u8]),
) -> Result<(), ResError> {
    vspace::map(r, ROOT, VSPACE.cap(), frame, SCRATCH, Rights::RW)?;
    // SAFETY: SCRATCH maps `frame` read-write right now, and nothing else uses SCRATCH.
    fill(unsafe { core::slice::from_raw_parts_mut(SCRATCH as *mut u8, PAGE) });
    cap::<sel4::cap_type::UnspecifiedPage>(frame)
        .frame_unmap()
        .map_err(crate::kernel::err)
}

fn rights(flags: u32) -> Result<Rights, SpawnError> {
    let (w, x) = (flags & elf::PF_W != 0, flags & elf::PF_X != 0);
    match (w, x) {
        (true, true) => Err(SpawnError::WriteExecute),
        (true, false) => Ok(Rights::RW),
        (false, true) => Ok(Rights::RX),
        (false, false) => Ok(Rights::R),
    }
}

/// Builds the process: address space, image, stack, IPC buffer, arguments, CNode and thread.
/// Everything is allocated to `owner`; on error the caller frees the owner.
#[allow(clippy::too_many_arguments)]
fn build(
    owner: Owner,
    pid: Pid,
    ep: Slot,
    image: &[u8],
    name: &str,
    args: &[&str],
    handles: &[Slot],
    priority: Priority,
) -> Result<(Slot, Slot), SpawnError> {
    let elf = elf::Elf::parse(image).map_err(SpawnError::BadElf)?;
    let segments: Vec<elf::Segment> = elf
        .segments()
        .collect::<Result<_, _>>()
        .map_err(SpawnError::BadElf)?;
    // Pages of the image with the union of the flags of the segments that touch them.
    let mut pages: Vec<(usize, u32)> = Vec::new();
    for s in &segments {
        for page in (s.vaddr / PAGE * PAGE..s.vaddr + s.mem_size).step_by(PAGE) {
            match pages.iter_mut().find(|(v, _)| *v == page) {
                Some((_, f)) => *f |= s.flags,
                None => pages.push((page, s.flags)),
            }
        }
    }

    let mut argbuf = [0u8; PAGE];
    let mut len = 0;
    for a in core::iter::once(name).chain(args.iter().copied()) {
        let end = len + a.len() + 1;
        if end > PAGE {
            return Err(SpawnError::TooManyArgs);
        }
        argbuf[len..end - 1].copy_from_slice(a.as_bytes());
        len = end;
    }

    res::with(|r| -> Result<(Slot, Slot), SpawnError> {
        let vspace_slot = r.alloc(owner, TranslationTableObjectType::VSpace.blueprint())?;
        let vspace = cap::<sel4::cap_type::VSpace>(vspace_slot);
        ASID_POOL
            .cap()
            .asid_pool_assign(vspace)
            .map_err(|e| match e {
                sel4::Error::DeleteFirst => SpawnError::TooManyProcesses,
                e => SpawnError::Resource(ResError::Kernel(code(e))),
            })?;

        for &(page, flags) in &pages {
            let frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
            fill_frame(r, frame, |dst| {
                for s in &segments {
                    // The part of this segment's file data that falls into this page.
                    let from = s.vaddr.max(page);
                    let to = (s.vaddr + s.data.len()).min(page + PAGE);
                    if from < to {
                        dst[from - page..to - page]
                            .copy_from_slice(&s.data[from - s.vaddr..to - s.vaddr]);
                    }
                }
            })?;
            vspace::map(r, owner, vspace, frame, page, rights(flags)?)?;
        }
        for page in (abi::STACK_TOP - abi::STACK_SIZE..abi::STACK_TOP).step_by(PAGE) {
            map_new(r, owner, vspace, page, Rights::RW)?;
        }
        let ipc = map_new(r, owner, vspace, abi::IPC_BUFFER, Rights::RW)?;
        let arg_frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
        fill_frame(r, arg_frame, |dst| dst.copy_from_slice(&argbuf))?;
        vspace::map(r, owner, vspace, arg_frame, abi::ARGS, Rights::R)?;

        let cnode_slot = r.alloc(
            owner,
            ObjectBlueprint::CNode {
                size_bits: abi::CNODE_BITS,
            },
        )?;
        let cnode = cap::<sel4::cap_type::CNode>(cnode_slot);
        let at =
            |slot: usize| cnode.absolute_cptr_from_bits_with_depth(slot as u64, abi::CNODE_BITS);
        let kernel = |e| SpawnError::Resource(ResError::Kernel(code(e)));
        // Write to send, GrantReply to call; also good enough for fault messages.
        let rights = CapRights::new(true, false, false, true);
        at(abi::CAP_INIT)
            .mint(&abs(ep), rights, pid as sel4::Word)
            .map_err(kernel)?;
        for (i, &h) in handles.iter().enumerate() {
            at(abi::CAP_HANDLES + i)
                .copy(&abs(h), CapRights::all())
                .map_err(kernel)?;
        }

        let tcb_slot = r.alloc(owner, ObjectBlueprint::Tcb)?;
        let tcb = cap::<sel4::cap_type::Tcb>(tcb_slot);
        tcb.tcb_configure(
            sel4::CPtr::from_bits(abi::CAP_INIT as u64),
            cnode,
            sel4::CNodeCapData::new(0, sel4::WORD_SIZE - abi::CNODE_BITS),
            vspace,
            abi::IPC_BUFFER as sel4::Word,
            cap(ipc),
        )
        .map_err(kernel)?;
        tcb.tcb_set_priority(TCB.cap(), priority as sel4::Word)
            .map_err(kernel)?;
        let mut ctx = sel4::UserContext::default();
        *ctx.pc_mut() = elf.entry as sel4::Word;
        *ctx.sp_mut() = abi::STACK_TOP as sel4::Word;
        *ctx.c_param_mut(0) = len as sel4::Word;
        tcb.tcb_write_all_registers(true, &mut ctx)
            .map_err(kernel)?;
        Ok((tcb_slot, vspace_slot))
    })
}
