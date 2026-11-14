//! The virtio-net card as a smoltcp `Device`: frames go through the virtqueues of
//! `virtio-drivers`, 64 descriptors each way.

use core::cell::{Cell, RefCell};

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use virtio_net::Hal;
use virtio_net::virtio_drivers::device::net::{RxBuffer, VirtIONet};

pub const QUEUE: usize = 64;
/// Receive buffer: a full Ethernet frame plus the virtio header, one bounce slot.
pub const BUF_LEN: usize = virtio_net::SLOT;

pub type Card = VirtIONet<Hal, virtio_net::Transport, QUEUE>;

pub struct Nic {
    pub card: RefCell<Card>,
    pub rx: Cell<u64>,
    pub tx: Cell<u64>,
}

impl Device for Nic {
    type RxToken<'a> = Rx<'a>;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _now: Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        let buf = self.card.get_mut().receive().ok()?;
        self.rx.set(self.rx.get() + 1);
        Some((Rx { nic: self, buf }, Tx { nic: self }))
    }

    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_>> {
        self.card.get_mut().can_send().then_some(Tx { nic: self })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

pub struct Rx<'a> {
    nic: &'a Nic,
    buf: RxBuffer,
}

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        let r = f(self.buf.packet());
        // The buffer goes back to the device's receive queue.
        let _ = self.nic.card.borrow_mut().recycle_rx_buffer(self.buf);
        r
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
        if card.send(buf).is_ok() {
            self.nic.tx.set(self.nic.tx.get() + 1);
        }
        r
    }
}
