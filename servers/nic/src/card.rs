//! The virtio-net card through `virtio-drivers`' raw driver (moved from `net`): 64
//! descriptors each way, frames sent without waiting for the device.

use alloc::vec::Vec;

use virtio_net::Hal;
use virtio_net::virtio_drivers::device::net::VirtIONetRaw;
use virtio_net::virtio_drivers::transport::InterruptStatus;
use virtio_net::virtio_drivers::{Error as VirtioError, Result as VirtioResult};

pub const QUEUE: usize = 64;
/// Receive buffer: a full Ethernet frame plus the virtio header, one bounce slot.
pub const BUF_LEN: usize = virtio_net::SLOT;
/// The largest frame to send: what fits in a bounce slot after the virtio header.
pub const MAX_FRAME: usize = virtio_net::SLOT - 12;
/// The card: `virtio-drivers`' raw driver, with frames sent without waiting. /// `VirtIONet::send` waited for the device to finish each frame (about 45 µs on QEMU), so a
/// 6 KB socket write cost 220 µs and SFTP downloads stayed at 18 MB/s. A sent frame's buffer
/// is kept until the device gives it back; the bounce slots (`virtio_net::Hal`) hold the bytes.
pub struct Card {
    raw: VirtIONetRaw<Hal, virtio_net::Bus, QUEUE>,
    /// Receive buffers the device holds, by descriptor token.
    rx: [Option<Vec<u8>>; QUEUE],
    /// Frames being sent, by descriptor token.
    tx: [Option<Vec<u8>>; QUEUE],
}

/// A frame and where its packet is in it (after the virtio header).
pub struct Frame {
    buf: Vec<u8>,
    start: usize,
    len: usize,
}

impl Frame {
    pub fn packet(&self) -> &[u8] {
        &self.buf[self.start..self.start + self.len]
    }

    pub fn packet_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.start..self.start + self.len]
    }
}

impl Card {
    pub fn new(transport: virtio_net::Bus, buf_len: usize) -> VirtioResult<Card> {
        let mut card = Card {
            raw: VirtIONetRaw::new(transport)?,
            rx: [const { None }; QUEUE],
            tx: [const { None }; QUEUE],
        };
        for _ in 0..QUEUE {
            card.post(alloc::vec![0; buf_len])?;
        }
        Ok(card)
    }

    fn post(&mut self, mut buf: Vec<u8>) -> VirtioResult {
        // SAFETY: the buffer is kept in `rx` and not touched until `receive_complete`.
        let token = unsafe { self.raw.receive_begin(&mut buf)? };
        self.rx[token as usize] = Some(buf);
        Ok(())
    }

    pub fn ack_interrupt(&mut self) -> InterruptStatus {
        self.raw.ack_interrupt()
    }

    pub fn enable_interrupts(&mut self) {
        self.raw.enable_interrupts()
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.raw.mac_address()
    }

    pub fn receive(&mut self) -> VirtioResult<Frame> {
        let token = self.raw.poll_receive().ok_or(VirtioError::NotReady)?;
        let mut buf = self.rx[token as usize]
            .take()
            .ok_or(VirtioError::WrongToken)?;
        // SAFETY: the same buffer `receive_begin` got for this token.
        let (start, len) = unsafe { self.raw.receive_complete(token, &mut buf)? };
        Ok(Frame { buf, start, len })
    }

    pub fn recycle_rx_buffer(&mut self, frame: Frame) -> VirtioResult {
        self.post(frame.buf)
    }

    /// Takes back the buffers of frames the device has sent.
    fn reclaim(&mut self) {
        while let Some(token) = self.raw.poll_transmit() {
            let Some(buf) = self.tx[token as usize].take() else {
                break;
            };
            // SAFETY: the same buffer `transmit_begin` got for this token.
            let _ = unsafe { self.raw.transmit_complete(token, &buf) };
        }
    }

    /// Whether a frame can be sent. With the queue full, waits for the device to send one: the
    /// stack runs again only on the next request or interrupt.
    pub fn can_send(&mut self) -> bool {
        self.reclaim();
        if !self.raw.can_send() && self.tx.iter().any(Option::is_some) {
            // The frames in flight must be the device's to finish (ADR-51).
            virtio_net::sync();
            while self.raw.poll_transmit().is_none() {
                core::hint::spin_loop();
            }
            self.reclaim();
        }
        self.raw.can_send()
    }

    pub fn new_tx_buffer(&self, len: usize) -> Frame {
        // The header is 12 bytes (10 for legacy cards); `fill_buffer_header` says which.
        let mut buf = alloc::vec![0; len + 12];
        let start = self.raw.fill_buffer_header(&mut buf).unwrap_or(12);
        buf.truncate(start + len);
        Frame { buf, start, len }
    }

    pub fn send(&mut self, frame: Frame) -> VirtioResult {
        self.reclaim();
        // SAFETY: the buffer is kept in `tx` and not touched until `transmit_complete`.
        let token = unsafe { self.raw.transmit_begin(&frame.buf)? };
        self.tx[token as usize] = Some(frame.buf);
        Ok(())
    }
}
