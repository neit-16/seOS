//! `usbdisk`: USB mass storage sticks, raw blocks, for root. Bulk-only transport
//! with SCSI commands over USB pipes (`libos::usb`, ADR-49): list the sticks, copy a stick's
//! blocks to a file or a file onto a stick. No file system of the stick is read.

use alloc::string::String;
use alloc::vec;
use core::time::Duration;

use libos::fs::File;
use libos::{Error, println, usb};

use crate::{fail, usage};

const USAGE: &str = "usbdisk | usbdisk read <slot|-> <file> [first [count]] | usbdisk write <slot|-> <file> [first]";
const BLOCKS: u32 = (abi::usb::TRANSFER_MAX / 512) as u32;
const SECOND: Option<Duration> = Some(Duration::from_secs(1));
/// A data stage may take long on a slow stick.
const DATA: Option<Duration> = Some(Duration::from_secs(10));

pub fn run(args: &[&str]) -> i64 {
    if let Err(e) = usb::connect() {
        return fail("usbdisk", "usb", e);
    }
    let sticks = match usb::list() {
        Ok(d) => d,
        Err(e) => return fail("usbdisk", "usb", e),
    };
    let sticks = sticks.iter().filter(|d| d.class == (8, 6, 0x50));
    let num = |i: usize| args.get(i).and_then(|n| n.parse::<u64>().ok());
    match args {
        [] => {
            for d in sticks {
                let line = match Stick::open(d) {
                    Ok(mut s) => match (s.inquiry(), s.capacity()) {
                        (Ok(name), Ok((blocks, size))) => alloc::format!(
                            "{name}, {} MiB ({blocks} blocks of {size} B)",
                            (blocks * size as u64) >> 20
                        ),
                        (Err(e), _) | (_, Err(e)) => alloc::format!("not ready: {e:?}"),
                    },
                    Err(e) => alloc::format!("cannot use: {e:?}"),
                };
                println!(
                    "slot {}  {:04x}:{:04x}  {line}",
                    d.slot, d.vendor, d.product
                );
            }
            0
        }
        ["read" | "write", slot, file, ..] => {
            // `-`: the one stick there is.
            let mut found = sticks
                .clone()
                .filter(|d| *slot == "-" || slot.parse() == Ok(d.slot));
            let (Some(d), None) = (found.next(), found.next()) else {
                eprintln_no_stick(slot);
                return 1;
            };
            let mut s = match Stick::open(d) {
                Ok(s) => s,
                Err(e) => return fail("usbdisk", "stick", e),
            };
            let r = if args[0] == "read" {
                s.read_to(file, num(3).unwrap_or(0), num(4))
            } else {
                s.write_from(file, num(3).unwrap_or(0))
            };
            match r {
                Ok(()) => 0,
                Err(e) => fail("usbdisk", file, e),
            }
        }
        _ => usage(USAGE),
    }
}

fn eprintln_no_stick(slot: &str) {
    libos::eprintln!("usbdisk: no mass storage stick in slot {slot} (usbdisk lists them)");
}

/// One stick: its bulk endpoints, the next command tag.
struct Stick {
    slot: u8,
    bulk_in: u8,
    bulk_out: u8,
    tag: u32,
}

impl Stick {
    fn open(d: &usb::Device) -> libos::Result<Stick> {
        let ep = |input: bool| {
            d.endpoints[..d.endpoint_count]
                .iter()
                .find(|e| e.1 & 3 == 2 && (e.0 & 0x80 != 0) == input)
                .map(|e| e.0)
                .ok_or(Error::NotFound)
        };
        let mut s = Stick {
            slot: d.slot,
            bulk_in: ep(true)?,
            bulk_out: ep(false)?,
            tag: 1,
        };
        // Get Max LUN (bulk-only transport §3.2): LUN 0 is used. A stall means one LUN.
        let mut luns = [0u8];
        if usb::control(s.slot, [0xa1, 0xfe, 0, 0, 0, 0, 1, 0], &mut luns).is_err() {
            s.reset()?;
        }
        Ok(s)
    }

    /// Reset recovery (§5.3.4): Bulk-Only Mass Storage Reset, then both endpoints' halts.
    fn reset(&mut self) -> libos::Result<()> {
        usb::control(self.slot, [0x21, 0xff, 0, 0, 0, 0, 0, 0], &mut [])?;
        usb::clear_halt(self.slot, self.bulk_in)?;
        usb::clear_halt(self.slot, self.bulk_out)
    }

    /// One command: the command block (CBW), the data (`input`: read into `data`, else sent
    /// from it), the status (CSW). A stalled data stage is cleared and the status read anyway;
    /// any other failure resets the stick. Returns the status: 0 passed, 1 failed.
    fn command(&mut self, cb: &[u8], data: &mut [u8], input: bool) -> libos::Result<u8> {
        let tag = self.tag;
        self.tag = self.tag.wrapping_add(1);
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = if input { 0x80 } else { 0 };
        cbw[14] = cb.len() as u8;
        cbw[15..15 + cb.len()].copy_from_slice(cb);
        let result = self.exchange(&cbw, data, input);
        match result {
            Ok(csw) if &csw[..4] == b"USBS" && csw[4..8] == tag.to_le_bytes() && csw[12] < 2 => {
                Ok(csw[12])
            }
            Ok(_) | Err(_) => {
                let _ = self.reset();
                Err(result.err().unwrap_or(Error::BadRequest))
            }
        }
    }

    fn exchange(
        &mut self,
        cbw: &[u8; 31],
        data: &mut [u8],
        input: bool,
    ) -> libos::Result<[u8; 13]> {
        usb::send(self.slot, self.bulk_out, cbw, SECOND)?;
        if !data.is_empty() {
            let r = if input {
                usb::receive(self.slot, self.bulk_in, data, DATA)
            } else {
                usb::send(self.slot, self.bulk_out, data, DATA)
            };
            match r {
                Err(Error::Stalled) => {
                    let ep = if input { self.bulk_in } else { self.bulk_out };
                    usb::clear_halt(self.slot, ep)?;
                }
                r => {
                    r?;
                }
            }
        }
        let mut csw = [0u8; 13];
        let n = match usb::receive(self.slot, self.bulk_in, &mut csw, SECOND) {
            // Once more after a stall (§6.7.2).
            Err(Error::Stalled) => {
                usb::clear_halt(self.slot, self.bulk_in)?;
                usb::receive(self.slot, self.bulk_in, &mut csw, SECOND)?
            }
            r => r?,
        };
        if n != 13 {
            return Err(Error::BadRequest);
        }
        Ok(csw)
    }

    /// A command; after a failed one (a stick reports a reset or a new medium first),
    /// REQUEST SENSE and once more.
    fn scsi(&mut self, cb: &[u8], data: &mut [u8], input: bool) -> libos::Result<()> {
        for _ in 0..3 {
            if self.command(cb, data, input)? == 0 {
                return Ok(());
            }
            let mut sense = [0u8; 18];
            self.command(&[0x03, 0, 0, 0, 18, 0], &mut sense, true)?;
        }
        Err(Error::Refused)
    }

    fn inquiry(&mut self) -> libos::Result<String> {
        let mut d = [0u8; 36];
        self.scsi(&[0x12, 0, 0, 0, 36, 0], &mut d, true)?;
        let text = |b: &[u8]| String::from(core::str::from_utf8(b).unwrap_or("?").trim_end());
        Ok(alloc::format!("{} {}", text(&d[8..16]), text(&d[16..32])))
    }

    /// Blocks and block size (READ CAPACITY(10)).
    fn capacity(&mut self) -> libos::Result<(u64, u32)> {
        let mut d = [0u8; 8];
        self.scsi(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut d, true)?;
        let last = u32::from_be_bytes(d[..4].try_into().unwrap());
        let size = u32::from_be_bytes(d[4..].try_into().unwrap());
        if size != 512 {
            return Err(Error::BadRequest);
        }
        Ok((last as u64 + 1, size))
    }

    /// READ(10) or WRITE(10) of `data` (whole blocks) at block `lba`.
    fn blocks(&mut self, lba: u64, data: &mut [u8], write: bool) -> libos::Result<()> {
        let n = (data.len() / 512) as u16;
        let lba = u32::try_from(lba)
            .map_err(|_| Error::TooLarge)?
            .to_be_bytes();
        let n = n.to_be_bytes();
        let op = if write { 0x2a } else { 0x28 };
        let cb = [op, 0, lba[0], lba[1], lba[2], lba[3], 0, n[0], n[1], 0];
        self.scsi(&cb, data, !write)
    }

    /// Blocks `first..first + count` (to the end: none given) into a new file.
    fn read_to(&mut self, path: &str, first: u64, count: Option<u64>) -> libos::Result<()> {
        let (blocks, _) = self.capacity()?;
        let end = count.map_or(blocks, |c| (first + c).min(blocks));
        let mut f = File::create(path)?;
        let mut buf = vec![0u8; abi::usb::TRANSFER_MAX];
        let start = libos::now();
        let mut at = first;
        while at < end {
            let n = (end - at).min(BLOCKS as u64) as usize;
            let chunk = &mut buf[..n * 512];
            self.blocks(at, chunk, false)?;
            f.write_all(chunk)?;
            at += n as u64;
        }
        f.sync_all()?;
        report("read", (end.saturating_sub(first)) * 512, start);
        Ok(())
    }

    /// The file onto the stick from block `first` (its last block padded with zeros).
    fn write_from(&mut self, path: &str, first: u64) -> libos::Result<()> {
        let (blocks, _) = self.capacity()?;
        let mut f = File::open(path)?;
        let mut buf = vec![0u8; abi::usb::TRANSFER_MAX];
        let start = libos::now();
        let (mut at, mut bytes) = (first, 0u64);
        loop {
            let mut got = 0;
            while got < buf.len() {
                match f.read(&mut buf[got..])? {
                    0 => break,
                    n => got += n,
                }
            }
            if got == 0 {
                break;
            }
            let len = got.div_ceil(512) * 512;
            buf[got..len].fill(0);
            if at + (len / 512) as u64 > blocks {
                return Err(Error::NoSpace);
            }
            self.blocks(at, &mut buf[..len], true)?;
            at += (len / 512) as u64;
            bytes += got as u64;
            if got < buf.len() {
                break;
            }
        }
        // SYNCHRONIZE CACHE(10): what the stick holds in its cache, written.
        self.scsi(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut [], false)?;
        report("wrote", bytes, start);
        Ok(())
    }
}

fn report(what: &str, bytes: u64, start: Duration) {
    let us = (libos::now() - start).as_micros().max(1) as u64;
    println!(
        "usbdisk: {what} {bytes} bytes in {} ms ({} KB/s)",
        us / 1000,
        bytes * 1_000_000 / us / 1000
    );
}
