//! WASI Preview 2 for components on `/bin/aot` (ADR-43). `wasmtime-wasi` needs std
//! and tokio, so the interfaces are written here, against the vendored WIT (`wit/`), on the same
//! state as Preview 1 (`Wasi`: arguments, environment, limits, files).
//!
//! The world (`wit/world.wit`) grows interface by interface; a component that imports one not
//! offered yet fails to link, with Wasmtime's message naming it.

use alloc::string::String;
use alloc::vec::Vec;

use wasmtime::StoreContextMut;
use wasmtime::component::{
    ComponentNamedList, HasSelf, Lift, Linker, LinkerInstance, Lower, Resource, ResourceTable,
    bindgen,
};

use crate::engine;
use crate::wasi::{self as p1, Wasi};

bindgen!({
    path: "wit",
    world: "seos:wasi/p2",
    imports: { default: trappable },
    trappable_error_type: {
        "wasi:io/streams.stream-error" => StreamError,
        "wasi:filesystem/types.error-code" => crate::p2_fs::FsError,
    },
    with: {
        "wasi:io/error.error": IoError,
        "wasi:io/poll.pollable": Pollable,
        "wasi:io/streams.input-stream": Input,
        "wasi:io/streams.output-stream": Output,
        "wasi:cli/terminal-input.terminal-input": Terminal,
        "wasi:cli/terminal-output.terminal-output": Terminal,
        "wasi:filesystem/types.descriptor": crate::p2_fs::Descriptor,
        "wasi:filesystem/types.directory-entry-stream": crate::p2_fs::DirEntries,
    },
});

use wasi::cli::terminal_input::TerminalInput;
use wasi::cli::terminal_output::TerminalOutput;
use wasi::clocks::monotonic_clock::{Duration, Instant};
use wasi::clocks::wall_clock::Datetime;

/// A component's state: Preview 1's, and the table of its resources (streams, pollables).
pub struct State {
    pub wasi: Wasi,
    pub table: ResourceTable,
}

/// `wasi:io/error.error`: what went wrong, for `to-debug-string`.
pub struct IoError(pub String, pub Option<wasi::filesystem::types::ErrorCode>);
/// `wasi:io/poll.pollable`: ready now, or at an instant of the monotonic clock.
pub enum Pollable {
    Ready,
    At(u64),
}
/// `wasi:io/streams.input-stream`: stdin, or a file descriptor (`p2_fs`) from `pos`.
pub enum Input {
    Stdin,
    File { fd: u32, pos: u64 },
}
/// `wasi:io/streams.output-stream`: stdout (1) or stderr (2), or a file descriptor at `pos`, or
/// at its end (`None`).
pub enum Output {
    Stdio(usize),
    File { fd: u32, pos: Option<u64> },
}
/// A terminal: stdin, stdout or stderr on the console or a pty.
pub struct Terminal;

/// `stream-error`, or a trap.
pub enum StreamError {
    Closed,
    Failed(String),
    /// A file's: Preview 1's errno, which `filesystem-error-code` tells.
    File(i32),
    Trap(wasmtime::Error),
}

impl From<wasmtime::Error> for StreamError {
    fn from(e: wasmtime::Error) -> StreamError {
        StreamError::Trap(e)
    }
}

impl From<wasmtime::component::ResourceTableError> for StreamError {
    fn from(e: wasmtime::component::ResourceTableError) -> StreamError {
        StreamError::Trap(wasmtime::Error::new(e))
    }
}

/// Bytes a stream hands over at once.
const CHUNK: u64 = 64 << 10;

fn now_ns() -> u64 {
    libos::now().as_nanos() as u64
}

/// Waits until the monotonic clock reads `at`.
fn sleep_until(at: u64) {
    let now = now_ns();
    if at > now {
        let _ = libos::sleep(core::time::Duration::from_nanos(at - now));
    }
}

/// Every interface of the world on `linker`; `fuel` is the CPU limit's burst.
pub fn define(linker: &mut Linker<State>, fuel: u64) -> wasmtime::Result<()> {
    P2::add_to_linker::<State, HasSelf<State>>(linker, |s| s)?;
    // Preview 1's `refuel`: input or output starts a new burst. The functions `bindgen!` made see
    // the state only, and fuel is the store's, so those that wait or move data are defined again.
    linker.allow_shadowing(true);
    use wasi::io::streams::{HostInputStream as I, HostOutputStream as O};
    let mut io = linker.instance("wasi:io/streams@0.2.12")?;
    refuel(&mut io, "[method]input-stream.read", fuel, |s, (r, n)| {
        let out = I::read(s, r, n);
        Ok((s.lower(out)?,))
    })?;
    refuel(
        &mut io,
        "[method]input-stream.blocking-read",
        fuel,
        |s, (r, n)| {
            let out = I::blocking_read(s, r, n);
            Ok((s.lower(out)?,))
        },
    )?;
    refuel(&mut io, "[method]output-stream.write", fuel, |s, (w, d)| {
        let out = O::write(s, w, d);
        Ok((s.lower(out)?,))
    })?;
    refuel(
        &mut io,
        "[method]output-stream.blocking-write-and-flush",
        fuel,
        |s, (w, d)| {
            let out = O::blocking_write_and_flush(s, w, d);
            Ok((s.lower(out)?,))
        },
    )?;
    refuel(
        &mut io,
        "[method]output-stream.blocking-splice",
        fuel,
        |s, (w, r, n)| {
            let out = O::blocking_splice(s, w, r, n);
            Ok((s.lower(out)?,))
        },
    )?;
    let mut poll = linker.instance("wasi:io/poll@0.2.12")?;
    refuel(&mut poll, "poll", fuel, |s, (list,)| {
        Ok((wasi::io::poll::Host::poll(s, list)?,))
    })?;
    refuel(&mut poll, "[method]pollable.block", fuel, |s, (p,)| {
        wasi::io::poll::HostPollable::block(s, p)
    })?;
    Ok(())
}

/// Defines `name` in `instance` as `f`, which then gives the component a new burst of fuel. `R`
/// is the function's list of results: `(T,)`, or `()` for none.
fn refuel<P, R>(
    instance: &mut LinkerInstance<'_, State>,
    name: &str,
    fuel: u64,
    f: fn(&mut State, P) -> wasmtime::Result<R>,
) -> wasmtime::Result<()>
where
    P: ComponentNamedList + Lift + 'static,
    R: ComponentNamedList + Lower + 'static,
{
    instance.func_wrap(name, move |mut c: StoreContextMut<'_, State>, params: P| {
        let r = f(c.data_mut(), params)?;
        c.set_fuel(fuel)?;
        Ok(r)
    })
}

impl State {
    /// A stream's result as the component sees it (`stream-error`), or a trap.
    fn lower<T>(
        &mut self,
        r: Result<T, StreamError>,
    ) -> wasmtime::Result<Result<T, wasi::io::streams::StreamError>> {
        match r {
            Ok(v) => Ok(Ok(v)),
            Err(e) => Ok(Err(wasi::io::streams::Host::convert_stream_error(self, e)?)),
        }
    }
}

impl wasi::io::error::Host for State {}

impl wasi::io::error::HostError for State {
    fn to_debug_string(&mut self, e: Resource<IoError>) -> wasmtime::Result<String> {
        Ok(self.table.get(&e)?.0.clone())
    }
    fn drop(&mut self, e: Resource<IoError>) -> wasmtime::Result<()> {
        self.table.delete(e)?;
        Ok(())
    }
}

impl wasi::io::poll::Host for State {
    fn poll(&mut self, list: Vec<Resource<Pollable>>) -> wasmtime::Result<Vec<u32>> {
        if list.is_empty() {
            return Err(wasmtime::format_err!("poll: an empty list"));
        }
        let mut first = u64::MAX;
        for p in &list {
            first = first.min(match self.table.get(p)? {
                Pollable::Ready => 0,
                Pollable::At(t) => *t,
            });
        }
        sleep_until(first);
        let now = now_ns();
        let mut ready = Vec::new();
        for (i, p) in list.iter().enumerate() {
            if matches!(self.table.get(p)?, Pollable::Ready)
                || matches!(self.table.get(p)?, Pollable::At(t) if *t <= now)
            {
                ready.push(i as u32);
            }
        }
        Ok(ready)
    }
}

impl wasi::io::poll::HostPollable for State {
    fn ready(&mut self, p: Resource<Pollable>) -> wasmtime::Result<bool> {
        Ok(match self.table.get(&p)? {
            Pollable::Ready => true,
            Pollable::At(t) => *t <= now_ns(),
        })
    }
    fn block(&mut self, p: Resource<Pollable>) -> wasmtime::Result<()> {
        if let Pollable::At(t) = self.table.get(&p)? {
            sleep_until(*t);
        }
        Ok(())
    }
    fn drop(&mut self, p: Resource<Pollable>) -> wasmtime::Result<()> {
        self.table.delete(p)?;
        Ok(())
    }
}

impl wasi::io::streams::Host for State {
    fn convert_stream_error(
        &mut self,
        e: StreamError,
    ) -> wasmtime::Result<wasi::io::streams::StreamError> {
        match e {
            StreamError::Closed => Ok(wasi::io::streams::StreamError::Closed),
            StreamError::Failed(why) => Ok(wasi::io::streams::StreamError::LastOperationFailed(
                self.table.push(IoError(why, None))?,
            )),
            StreamError::File(errno) => {
                let code = match crate::p2_fs::code(errno) {
                    crate::p2_fs::FsError::Code(c) => Some(c),
                    crate::p2_fs::FsError::Trap(_) => None,
                };
                let e = IoError(alloc::format!("errno {errno}"), code);
                Ok(wasi::io::streams::StreamError::LastOperationFailed(
                    self.table.push(e)?,
                ))
            }
            StreamError::Trap(e) => Err(e),
        }
    }
}

impl State {
    fn read(&mut self, s: &Resource<Input>, len: u64) -> Result<Vec<u8>, StreamError> {
        match self.table.get(s)? {
            Input::Stdin => {
                let mut buf = alloc::vec![0u8; len.min(CHUNK) as usize];
                let n = libos::stdio::read_stdin(&mut buf)
                    .map_err(|e| StreamError::Failed(alloc::format!("{e:?}")))?;
                if n == 0 && !buf.is_empty() {
                    return Err(StreamError::Closed);
                }
                buf.truncate(n);
                Ok(buf)
            }
            &Input::File { fd, pos } => {
                let data = self
                    .file_read(fd, pos, len.min(CHUNK))
                    .map_err(StreamError::File)?;
                if data.is_empty() && len > 0 {
                    return Err(StreamError::Closed);
                }
                if let Input::File { pos, .. } = self.table.get_mut(s)? {
                    *pos += data.len() as u64;
                }
                Ok(data)
            }
        }
    }

    fn write(&mut self, s: &Resource<Output>, data: &[u8]) -> Result<(), StreamError> {
        match self.table.get(s)? {
            Output::Stdio(n) => libos::stdio::write_fd(*n, data)
                .map_err(|e| StreamError::Failed(alloc::format!("{e:?}")))?,
            &Output::File { fd, pos } => {
                self.file_write(fd, pos, data).map_err(StreamError::File)?;
                if let Output::File { pos: Some(p), .. } = self.table.get_mut(s)? {
                    *p += data.len() as u64;
                }
            }
        }
        Ok(())
    }
}

impl wasi::io::streams::HostInputStream for State {
    fn read(&mut self, s: Resource<Input>, len: u64) -> Result<Vec<u8>, StreamError> {
        State::read(self, &s, len)
    }
    fn blocking_read(&mut self, s: Resource<Input>, len: u64) -> Result<Vec<u8>, StreamError> {
        State::read(self, &s, len)
    }
    fn skip(&mut self, s: Resource<Input>, len: u64) -> Result<u64, StreamError> {
        Ok(State::read(self, &s, len)?.len() as u64)
    }
    fn blocking_skip(&mut self, s: Resource<Input>, len: u64) -> Result<u64, StreamError> {
        Ok(State::read(self, &s, len)?.len() as u64)
    }
    fn subscribe(&mut self, _s: Resource<Input>) -> wasmtime::Result<Resource<Pollable>> {
        // shortcut: stdin is reported ready and `read` blocks; a real poll comes with sockets.
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn drop(&mut self, s: Resource<Input>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl wasi::io::streams::HostOutputStream for State {
    fn check_write(&mut self, _s: Resource<Output>) -> Result<u64, StreamError> {
        Ok(CHUNK)
    }
    fn write(&mut self, s: Resource<Output>, data: Vec<u8>) -> Result<(), StreamError> {
        State::write(self, &s, &data)
    }
    fn blocking_write_and_flush(
        &mut self,
        s: Resource<Output>,
        data: Vec<u8>,
    ) -> Result<(), StreamError> {
        State::write(self, &s, &data)
    }
    fn flush(&mut self, _s: Resource<Output>) -> Result<(), StreamError> {
        Ok(())
    }
    fn blocking_flush(&mut self, _s: Resource<Output>) -> Result<(), StreamError> {
        Ok(())
    }
    fn subscribe(&mut self, _s: Resource<Output>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn write_zeroes(&mut self, s: Resource<Output>, len: u64) -> Result<(), StreamError> {
        State::write(self, &s, &alloc::vec![0; len.min(CHUNK) as usize])
    }
    fn blocking_write_zeroes_and_flush(
        &mut self,
        s: Resource<Output>,
        len: u64,
    ) -> Result<(), StreamError> {
        State::write(self, &s, &alloc::vec![0; len.min(CHUNK) as usize])
    }
    fn splice(
        &mut self,
        s: Resource<Output>,
        src: Resource<Input>,
        len: u64,
    ) -> Result<u64, StreamError> {
        let data = State::read(self, &src, len)?;
        State::write(self, &s, &data)?;
        Ok(data.len() as u64)
    }
    fn blocking_splice(
        &mut self,
        s: Resource<Output>,
        src: Resource<Input>,
        len: u64,
    ) -> Result<u64, StreamError> {
        let data = State::read(self, &src, len)?;
        State::write(self, &s, &data)?;
        Ok(data.len() as u64)
    }
    fn drop(&mut self, s: Resource<Output>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl wasi::cli::environment::Host for State {
    fn get_environment(&mut self) -> wasmtime::Result<Vec<(String, String)>> {
        Ok(self
            .wasi
            .env
            .iter()
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => (String::from(k), String::from(v)),
                None => (kv.clone(), String::new()),
            })
            .collect())
    }
    fn get_arguments(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(self.wasi.args.clone())
    }
    fn initial_cwd(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(None)
    }
}

impl wasi::cli::exit::Host for State {
    fn exit(&mut self, status: Result<(), ()>) -> wasmtime::Result<()> {
        Err(engine::exit(if status.is_ok() { 0 } else { 1 }))
    }
    fn exit_with_code(&mut self, code: u8) -> wasmtime::Result<()> {
        Err(engine::exit(code as i32))
    }
}

impl wasi::cli::stdin::Host for State {
    fn get_stdin(&mut self) -> wasmtime::Result<Resource<Input>> {
        Ok(self.table.push(Input::Stdin)?)
    }
}

impl wasi::cli::stdout::Host for State {
    fn get_stdout(&mut self) -> wasmtime::Result<Resource<Output>> {
        Ok(self.table.push(Output::Stdio(1))?)
    }
}

impl wasi::cli::stderr::Host for State {
    fn get_stderr(&mut self) -> wasmtime::Result<Resource<Output>> {
        Ok(self.table.push(Output::Stdio(2))?)
    }
}

impl wasi::cli::terminal_input::Host for State {}
impl wasi::cli::terminal_input::HostTerminalInput for State {
    fn drop(&mut self, t: Resource<TerminalInput>) -> wasmtime::Result<()> {
        self.table.delete(t)?;
        Ok(())
    }
}
impl wasi::cli::terminal_output::Host for State {}
impl wasi::cli::terminal_output::HostTerminalOutput for State {
    fn drop(&mut self, t: Resource<TerminalOutput>) -> wasmtime::Result<()> {
        self.table.delete(t)?;
        Ok(())
    }
}

/// A terminal for stdio `n` when it is the console or a pty (not a file or pipe).
fn terminal(table: &mut ResourceTable, n: usize) -> wasmtime::Result<Option<Resource<Terminal>>> {
    Ok(match libos::stdio::fd(n) {
        libos::stdio::Fd::Console => Some(table.push(Terminal)?),
        libos::stdio::Fd::Fs(_) => None,
    })
}

impl wasi::cli::terminal_stdin::Host for State {
    fn get_terminal_stdin(&mut self) -> wasmtime::Result<Option<Resource<TerminalInput>>> {
        terminal(&mut self.table, 0)
    }
}
impl wasi::cli::terminal_stdout::Host for State {
    fn get_terminal_stdout(&mut self) -> wasmtime::Result<Option<Resource<TerminalOutput>>> {
        terminal(&mut self.table, 1)
    }
}
impl wasi::cli::terminal_stderr::Host for State {
    fn get_terminal_stderr(&mut self) -> wasmtime::Result<Option<Resource<TerminalOutput>>> {
        terminal(&mut self.table, 2)
    }
}

impl wasi::clocks::monotonic_clock::Host for State {
    fn now(&mut self) -> wasmtime::Result<Instant> {
        Ok(now_ns())
    }
    fn resolution(&mut self) -> wasmtime::Result<Duration> {
        Ok(1)
    }
    fn subscribe_instant(&mut self, when: Instant) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::At(when))?)
    }
    fn subscribe_duration(&mut self, d: Duration) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::At(now_ns().saturating_add(d)))?)
    }
}

impl wasi::clocks::wall_clock::Host for State {
    fn now(&mut self) -> wasmtime::Result<Datetime> {
        let ns = p1::realtime_ns(&mut self.wasi);
        Ok(Datetime {
            seconds: ns / 1_000_000_000,
            nanoseconds: (ns % 1_000_000_000) as u32,
        })
    }
    fn resolution(&mut self) -> wasmtime::Result<Datetime> {
        Ok(Datetime {
            seconds: 0,
            nanoseconds: 1,
        })
    }
}

fn random_bytes(len: u64) -> wasmtime::Result<Vec<u8>> {
    if len > 1 << 20 {
        return Err(wasmtime::format_err!("get-random-bytes: {len} bytes asked"));
    }
    let mut data = alloc::vec![0u8; len as usize];
    libos::random(&mut data).map_err(|e| wasmtime::format_err!("random: {e:?}"))?;
    Ok(data)
}

impl wasi::random::random::Host for State {
    fn get_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        random_bytes(len)
    }
    fn get_random_u64(&mut self) -> wasmtime::Result<u64> {
        Ok(u64::from_le_bytes(random_bytes(8)?.try_into().unwrap()))
    }
}

impl wasi::random::insecure::Host for State {
    fn get_insecure_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        random_bytes(len)
    }
    fn get_insecure_random_u64(&mut self) -> wasmtime::Result<u64> {
        Ok(u64::from_le_bytes(random_bytes(8)?.try_into().unwrap()))
    }
}

impl wasi::random::insecure_seed::Host for State {
    fn insecure_seed(&mut self) -> wasmtime::Result<(u64, u64)> {
        let b = random_bytes(16)?;
        Ok((
            u64::from_le_bytes(b[..8].try_into().unwrap()),
            u64::from_le_bytes(b[8..].try_into().unwrap()),
        ))
    }
}
