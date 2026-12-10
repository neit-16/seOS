//! System Info: version, uptime, CPU, RAM, network, and the processes with a button
//! to end one (like a task manager). Refreshed every second.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use widgets::{Canvas, Input, ListView, Size, button, column, label, row, theme};

use crate::app::App;

pub struct SysInfo {
    procs: Vec<abi::ProcInfo>,
    rows: Vec<String>,
    list: ListView,
    status: String,
}

use libos::abi;

fn ip(a: u32) -> String {
    let b = a.to_be_bytes();
    format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
}

impl SysInfo {
    pub fn new() -> SysInfo {
        let mut s = SysInfo {
            procs: Vec::new(),
            rows: Vec::new(),
            list: ListView::default(),
            status: String::new(),
        };
        s.tick();
        s
    }
}

impl App for SysInfo {
    fn title(&self) -> String {
        "System Info".into()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self) {
        let mut buf = [abi::ProcInfo::default(); 128];
        let n = libos::sys::ps(&mut buf).unwrap_or(0);
        self.procs = buf[..n].to_vec();
        // Oldest first: the programs just started are at the end.
        self.procs.sort_by_key(|p| p.pid);
        self.rows = self
            .procs
            .iter()
            .map(|p| {
                let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
                let name = core::str::from_utf8(&p.name[..len]).unwrap_or("?");
                let state = match p.state {
                    abi::state::WAITING => "waiting",
                    abi::state::SERVER => "service",
                    _ => "running",
                };
                format!(
                    "{:>6}  {:<16} {:>8} KiB  {:<8} uid {}",
                    p.pid,
                    name,
                    p.ram / 1024,
                    state,
                    p.uid
                )
            })
            .collect();
    }

    fn draw(&mut self, c: &mut Canvas, i: &Input) -> bool {
        c.fill(c.bounds(), theme::WINDOW);
        let parts = column(
            c.bounds().inset(12),
            6,
            &[
                Size::Px(20),
                Size::Px(20),
                Size::Px(20),
                Size::Px(20),
                Size::Px(20),
                Size::Px(24),
                Size::Fill,
                Size::Px(30),
            ],
        );
        let up = libos::now().as_secs();
        let mem = libos::sys::meminfo().unwrap_or_default();
        let used = mem.total.saturating_sub(mem.free);
        label(
            c,
            parts[0],
            // The release's version (xtask's `VERSION`), not this crate's.
            &format!(
                "seOS {} · seL4 · aarch64",
                option_env!("SEOS_VERSION").unwrap_or("dev")
            ),
        );
        label(
            c,
            parts[1],
            &format!("Uptime: {}:{:02}:{:02}", up / 3600, up / 60 % 60, up % 60),
        );
        label(c, parts[2], "CPU: 1 ARMv8 core (64-bit)");
        label(
            c,
            parts[3],
            &format!(
                "RAM: {:.1} MB used of {} MB",
                used as f64 / 1_000_000.0,
                mem.total / 1_000_000
            ),
        );
        let net = match libos::sys::net_info() {
            Ok(n) if n.ip != 0 => format!(
                "Network: {}/{} via {}, {} packets in, {} out",
                ip(n.ip),
                n.prefix,
                ip(n.gateway),
                n.rx_packets,
                n.tx_packets
            ),
            Ok(_) => "Network: no address yet".into(),
            Err(_) => "Network: none".into(),
        };
        label(c, parts[4], &net);
        c.text_in(
            parts[5],
            "   PID  Name                   RAM  State",
            theme::MUTED,
        );
        self.list.show(c, i, parts[6], &self.rows, true);
        let bottom = row(parts[7], 12, &[Size::Fill, Size::Px(160)]);
        c.text_in(bottom[0], &self.status, theme::MUTED);
        if button(c, i, bottom[1], "End process")
            && let Some(p) = self.procs.get(self.list.selected)
        {
            let pid = p.pid;
            self.status = match libos::sys::kill(pid) {
                Ok(()) => format!("Ended process {pid}"),
                Err(e) => format!("Cannot end {pid}: {e:?}"),
            };
            self.tick();
        }
        true
    }
}
