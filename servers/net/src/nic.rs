//! The virtio-net card as a smoltcp `Device`: frames go through the virtqueues of
//! `virtio-drivers`, 64 descriptors each way.
//!
//! Loopback: the interface also holds 127.0.0.1/8. Frames to our own MAC address,
//! and ARP requests for our own addresses, never reach the card: they come back as received
//! frames. So 127.0.0.1 and our own address reach this machine, with all of TCP's behaviour.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use virtio_net::Hal;
use virtio_net::virtio_drivers::device::net::{RxBuffer, VirtIONet};

pub const QUEUE: usize = 64;
/// Receive buffer: a full Ethernet frame plus the virtio header, one bounce slot.
pub const BUF_LEN: usize = virtio_net::SLOT;
/// Looped frames waiting to be received (about 190 KB at most).
const LOOPED: usize = 128;
const MTU: usize = 1514;

pub type Card = VirtIONet<Hal, virtio_net::Transport, QUEUE>;

pub struct Nic {
    pub card: RefCell<Card>,
    pub rx: Cell<u64>,
    pub tx: Cell<u64>,
    pub mac: [u8; 6],
    /// Our IPv4 address (0: none yet), besides 127.0.0.0/8.
    pub ip: Cell<u32>,
    looped: RefCell<VecDeque<Vec<u8>>>,
}

impl Nic {
    pub fn new(card: Card, mac: [u8; 6]) -> Nic {
        Nic {
            card: RefCell::new(card),
            rx: Cell::new(0),
            tx: Cell::new(0),
            mac,
            ip: Cell::new(0),
            looped: RefCell::new(VecDeque::new()),
        }
    }

    /// Looped frames are waiting: the stack must run again (no interrupt will come).
    pub fn has_looped(&self) -> bool {
        !self.looped.borrow().is_empty()
    }

    /// This frame stays on this machine.
    fn is_local(&self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        if frame[..6] == self.mac {
            return true;
        }
        // ARP (0x0806) for one of our addresses: the target address at bytes 38..42.
        if frame[12..14] == [0x08, 0x06] && frame.len() >= 42 {
            let target = u32::from_be_bytes(frame[38..42].try_into().unwrap());
            return target >> 24 == 127 || (target != 0 && target == self.ip.get());
        }
        false
    }
}

impl Device for Nic {
    type RxToken<'a> = Rx<'a>;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _now: Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        if let Some(frame) = self.looped.get_mut().pop_front() {
            return Some((Rx::Looped(frame), Tx { nic: self }));
        }
        let buf = self.card.get_mut().receive().ok()?;
        self.rx.set(self.rx.get() + 1);
        Some((Rx::Card { nic: self, buf }, Tx { nic: self }))
    }

    /// Only while the card has room: a frame for the card is never dropped here (smoltcp
    /// keeps it until then). Looped frames wait for the card's room too (rarely short).
    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_>> {
        self.card.get_mut().can_send().then_some(Tx { nic: self })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = MTU;
        caps
    }
}

pub enum Rx<'a> {
    Card { nic: &'a Nic, buf: RxBuffer },
    Looped(Vec<u8>),
}

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        match self {
            Rx::Card { nic, buf } => {
                let r = f(buf.packet());
                // The buffer goes back to the device's receive queue.
                let _ = nic.card.borrow_mut().recycle_rx_buffer(buf);
                r
            }
            Rx::Looped(frame) => f(&frame),
        }
    }
}

pub struct Tx<'a> {
    nic: &'a Nic,
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut card = self.nic.card.borrow_mut();
        let mut buf = card.new_tx_buffer(len);
        let r = f(buf.packet_mut());
        if self.nic.is_local(buf.packet()) {
            let mut looped = self.nic.looped.borrow_mut();
            if looped.len() < LOOPED {
                looped.push_back(buf.packet().to_vec());
            }
        } else if card.send(buf).is_ok() {
            self.nic.tx.set(self.nic.tx.get() + 1);
        }
        r
    }
}
