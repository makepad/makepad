//! CDC ACM and vendor serial bridges over backpressured TTY queues.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod desc;
pub mod bridge;
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{
    fence, AtomicBool, AtomicU8, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
};
use desc::AcmDescriptor;
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::SetupPacket,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StopBits {
    One,
    OnePointFive,
    Two,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Parity {
    None,
    Odd,
    Even,
    Mark,
    Space,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCoding {
    pub rate: u32,
    pub stop: StopBits,
    pub parity: Parity,
    pub bits: u8,
}
impl LineCoding {
    pub fn to_wire(self) -> [u8; 7] {
        let [a, b, c, d] = self.rate.to_le_bytes();
        [a, b, c, d, self.stop as u8, self.parity as u8, self.bits]
    }
    pub fn from_wire(raw: [u8; 7]) -> Option<Self> {
        let [a, b, c, d, stop, parity, bits] = raw;
        let stop = match stop {
            0 => StopBits::One,
            1 => StopBits::OnePointFive,
            2 => StopBits::Two,
            _ => return None,
        };
        let parity = match parity {
            0 => Parity::None,
            1 => Parity::Odd,
            2 => Parity::Even,
            3 => Parity::Mark,
            4 => Parity::Space,
            _ => return None,
        };
        if !matches!(bits, 5..=8 | 16) {
            return None;
        }
        Some(Self { rate: u32::from_le_bytes([a, b, c, d]), stop, parity, bits })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SerialState(pub u16);
impl SerialState {
    pub const DCD: u16 = 1;
    pub const DSR: u16 = 2;
    pub const BREAK: u16 = 4;
    pub const RING: u16 = 8;
    pub const FRAMING: u16 = 16;
    pub const PARITY: u16 = 32;
    pub const OVERRUN: u16 = 64;
    pub fn parse(interface: u8, raw: &[u8]) -> Option<Self> {
        match raw {
            [0xa1, 0x20, 0, 0, i, 0, 2, 0, lo, hi] if *i == interface => Some(Self(u16::from_le_bytes([*lo, *hi]))),
            _ => None,
        }
    }
}

pub const TTY_CAPACITY: usize = 8192;
// Each direction has exactly one writer and reader, enforced by the two non-Clone handles.
// Release publishes the copied bytes; acquire prevents recycling a slot before it is read.
struct Ring {
    bytes: Box<[AtomicU8]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}
impl Ring {
    fn new() -> Self {
        Self {
            bytes: (0..TTY_CAPACITY).map(|_| AtomicU8::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }
    fn room(&self) -> usize {
        TTY_CAPACITY - self.tail.load(Relaxed).wrapping_sub(self.head.load(Acquire))
    }
    fn write(&self, data: &[u8]) -> usize {
        let n = self.room().min(data.len());
        let tail = self.tail.load(Relaxed);
        for (i, &b) in data[..n].iter().enumerate() {
            self.bytes[tail.wrapping_add(i) % TTY_CAPACITY].store(b, Relaxed);
        }
        self.tail.store(tail.wrapping_add(n), Release);
        n
    }
    fn available(&self) -> usize {
        self.tail.load(Acquire).wrapping_sub(self.head.load(Relaxed))
    }
    fn peek(&self, dst: &mut [u8]) -> usize {
        let n = self.available().min(dst.len());
        let head = self.head.load(Relaxed);
        for (i, b) in dst[..n].iter_mut().enumerate() {
            *b = self.bytes[head.wrapping_add(i) % TTY_CAPACITY].load(Relaxed);
        }
        n
    }
    fn consume(&self, n: usize) {
        self.head.store(self.head.load(Relaxed).wrapping_add(n), Release);
    }
}
struct Queues {
    rx: Option<Ring>,
    /// The driver left the IN endpoint alone for want of room: the reader is to wake it.
    rx_blocked: AtomicBool,
    tx: Ring,
    connected: AtomicBool,
    configured: AtomicBool,
}
impl Queues {
    fn new(rx: Option<Ring>, configured: bool) -> Arc<Self> {
        Arc::new(Self {
            rx, rx_blocked: AtomicBool::new(false), tx: Ring::new(), connected: AtomicBool::new(true), configured: AtomicBool::new(configured),
        })
    }
}
pub struct TtyPort(Arc<Queues>);
impl TtyPort {
    pub fn write_ready(&self) -> bool {
        self.0.connected.load(Acquire) && self.0.configured.load(Acquire) && self.0.tx.room() != 0
    }

    /// Returns the prefix accepted. Keep the remaining bytes until TX has space again.
    pub fn write(&mut self, bytes: &[u8]) -> Result<usize, UsbError> {
        if !self.0.connected.load(Acquire) {
            return Err(UsbError::Disconnected);
        }
        if !self.0.configured.load(Acquire) {
            return Err(UsbError::PermissionDenied);
        }
        Ok(self.0.tx.write(bytes))
    }
    /// True once after a read made room the driver waits for: the caller has it poll again.
    pub fn take_unblocked(&mut self) -> bool {
        fence(SeqCst);
        self.0.rx_blocked.load(Relaxed) && self.0.rx_blocked.swap(false, Relaxed)
    }
    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, UsbError> {
        let Some(rx) = &self.0.rx else {
            return Err(if self.0.connected.load(Acquire) { UsbError::PermissionDenied } else { UsbError::Disconnected });
        };
        let n = rx.peek(dst);
        rx.consume(n);
        if n == 0 && !self.0.connected.load(Acquire) {
            return Err(UsbError::Disconnected);
        }
        Ok(n)
    }
}

pub struct UsbCdcAcmDriver {
    desc: AcmDescriptor,
    queues: Arc<Queues>,
    rx: Vec<u8>,
    tx: Vec<u8>,
    zlp: bool,
    /// No read stays armed on the data and the notification endpoint: each poll is a timed one.
    rx_timed: bool,
    notify_timed: bool,
    notify: Vec<u8>,
    fragment: [u8; 10],
    filled: usize,
    skip: usize,
}

pub fn driver_probe(cap: &mut dyn UsbDeviceCap, control: u8) -> Result<(UsbCdcAcmDriver, TtyPort), UsbError> {
    let d = desc::parse(cap.config_desc(), control).ok_or(UsbError::InvalidArg)?;
    if d.data_alt == 0 {
        if let Some(ep) = d.notification {
            cap.configure_endpoints(&[ep, d.bulk_in, d.bulk_out])?;
        } else {
            cap.configure_endpoints(&[d.bulk_in, d.bulk_out])?;
        }
    } else {
        if let Some(ep) = d.notification {
            cap.configure_endpoints(&[ep])?;
        }
        cap.set_interface(d.data, d.data_alt)?;
    }
    let queues = Queues::new(Some(Ring::new()), true);
    let port = TtyPort(queues.clone());
    Ok((
        UsbCdcAcmDriver {
            desc: d,
            queues,
            rx: vec![0; usize::from(d.bulk_in.0.max_packet_size())],
            tx: vec![0; usize::from(d.bulk_out.0.max_packet_size())],
            notify: vec![0; d.notification.map_or(0, |(ep, _)| usize::from(ep.max_packet_size()))],
            zlp: false,
            rx_timed: true,
            notify_timed: d.notification.is_some(),
            fragment: [0; 10],
            filled: 0,
            skip: 0,
        },
        port,
    ))
}
impl Drop for UsbCdcAcmDriver {
    fn drop(&mut self) {
        self.disconnect();
    }
}
impl UsbCdcAcmDriver {
    pub fn descriptor(&self) -> &AcmDescriptor {
        &self.desc
    }
    pub fn disconnect(&self) {
        self.queues.connected.store(false, Release);
    }
    fn connected(&self, cap: &dyn UsbDeviceCap) -> Result<(), UsbError> {
        if !cap.is_connected() {
            self.disconnect();
        }
        if self.queues.connected.load(Acquire) {
            Ok(())
        } else {
            Err(UsbError::Disconnected)
        }
    }
    fn result<T>(&self, r: Result<T, UsbError>) -> Result<T, UsbError> {
        if matches!(r, Err(UsbError::Disconnected)) {
            self.disconnect();
        }
        r
    }
    fn control(
        &self,
        cap: &mut dyn UsbDeviceCap,
        setup: SetupPacket,
        data: &mut [u8],
        ms: u32,
    ) -> Result<(), UsbError> {
        self.connected(cap)?;
        if self.result(cap.control_transfer(setup, data, ms))? != data.len() {
            return Err(UsbError::Io);
        }
        Ok(())
    }
    pub fn set_line_coding(&self, cap: &mut dyn UsbDeviceCap, line: LineCoding, ms: u32) -> Result<(), UsbError> {
        let mut bytes = line.to_wire();
        if LineCoding::from_wire(bytes).is_none() {
            return Err(UsbError::InvalidArg);
        }
        self.control(cap, SetupPacket::class_interface_out(0x20, 0, self.desc.control.into(), 7), &mut bytes, ms)
    }
    pub fn line_coding(&self, cap: &mut dyn UsbDeviceCap, ms: u32) -> Result<LineCoding, UsbError> {
        let mut bytes = [0; 7];
        self.control(cap, SetupPacket::class_interface_in(0x21, 0, self.desc.control.into(), 7), &mut bytes, ms)?;
        LineCoding::from_wire(bytes).ok_or(UsbError::Io)
    }
    pub fn set_control_line_state(
        &self,
        cap: &mut dyn UsbDeviceCap,
        dtr: bool,
        rts: bool,
        ms: u32,
    ) -> Result<(), UsbError> {
        self.control(
            cap,
            SetupPacket::class_interface_out(0x22, u16::from(dtr) | (u16::from(rts) << 1), self.desc.control.into(), 0),
            &mut [],
            ms,
        )
    }
    pub fn send_break(&self, cap: &mut dyn UsbDeviceCap, duration_ms: u16, ms: u32) -> Result<(), UsbError> {
        self.control(cap, SetupPacket::class_interface_out(0x23, duration_ms, self.desc.control.into(), 0), &mut [], ms)
    }

    /// The driver needs its polls on a timer: an input's reads are timed ones, or output
    /// waits. Otherwise a read stays armed on each input, and a poll has nothing to do until
    /// one completes or the port is written to.
    pub fn needs_polling(&self) -> bool {
        self.rx_timed || self.notify_timed || self.zlp || self.queues.tx.available() != 0
    }

    /// Leave the IN endpoint untouched until a whole incoming packet will fit: the reader that
    /// makes room says so (`TtyPort::take_unblocked`). `ms` is for a host that cannot keep a
    /// read armed.
    pub fn poll_rx(&mut self, cap: &mut dyn UsbDeviceCap, ms: u32) -> Result<usize, UsbError> {
        self.connected(cap)?;
        let rx = self.queues.rx.as_ref().ok_or(UsbError::PermissionDenied)?;
        if rx.room() < self.rx.len() {
            self.queues.rx_blocked.store(true, Relaxed);
            // Either the reader sees the flag, or its read is seen here.
            fence(SeqCst);
            if rx.room() < self.rx.len() {
                return Ok(0);
            }
            self.queues.rx_blocked.store(false, Relaxed);
        }
        let ep = self.desc.bulk_in.0.address;
        let polled = cap.poll_interrupt_in(ep, &mut self.rx);
        self.rx_timed = matches!(polled, Err(UsbError::PermissionDenied | UsbError::InvalidArg));
        let n = if self.rx_timed {
            let result = cap.bulk_in(ep, &mut self.rx, ms);
            self.result(result)?
        } else {
            let Some(n) = self.result(polled)? else { return Ok(0) };
            n
        };
        let bytes = self.rx.get(..n).ok_or(UsbError::Overflow)?;
        Ok(rx.write(bytes))
    }
    /// At most one data packet plus its terminating ZLP. Failed sends retain pending bytes/ZLP.
    pub fn poll_tx(&mut self, cap: &mut dyn UsbDeviceCap, ms: u32) -> Result<usize, UsbError> {
        self.connected(cap)?;
        let ep = self.desc.bulk_out.0.address;
        let mut sent = 0;
        if !self.zlp {
            let count = self.queues.tx.peek(&mut self.tx);
            if count == 0 {
                return Ok(0);
            }
            sent = self.result(cap.bulk_out(ep, &self.tx[..count], ms))?;
            if sent > count {
                return Err(UsbError::Overflow);
            }
            self.queues.tx.consume(sent);
            self.zlp = sent == self.tx.len() && self.queues.tx.available() == 0;
        }
        if self.zlp {
            if self.result(cap.bulk_out(ep, &[], ms))? != 0 {
                return Err(UsbError::Io);
            }
            self.zlp = false;
        }
        Ok(sent)
    }
    /// Notifications can span interrupt transactions (notably on eight-byte endpoints).
    pub fn poll_notifications(
        &mut self,
        cap: &mut dyn UsbDeviceCap,
        ms: u32,
        mut emit: impl FnMut(SerialState),
    ) -> Result<(), UsbError> {
        self.connected(cap)?;
        let ep = self.desc.notification.ok_or(UsbError::InvalidArg)?.0;
        let polled = cap.poll_interrupt_in(ep.address, &mut self.notify);
        self.notify_timed = matches!(polled, Err(UsbError::PermissionDenied | UsbError::InvalidArg));
        let n = if self.notify_timed {
            let result = cap.interrupt_in(ep.address, &mut self.notify, ms);
            self.result(result)?
        } else {
            let Some(n) = self.result(polled)? else { return Ok(()) };
            n
        };
        for &b in self.notify.get(..n).ok_or(UsbError::Overflow)? {
            if self.skip != 0 {
                self.skip -= 1;
                continue;
            }
            self.fragment[self.filled] = b;
            self.filled += 1;
            if self.filled == 8 {
                let payload = u16::from_le_bytes([self.fragment[6], self.fragment[7]]);
                if self.fragment[..8] != [0xa1, 0x20, 0, 0, self.desc.control, 0, 2, 0] {
                    self.skip = usize::from(payload);
                    self.filled = 0;
                }
            } else if self.filled == 10 {
                if let Some(state) = SerialState::parse(self.desc.control, &self.fragment) {
                    emit(state);
                }
                self.filled = 0;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::usb::{DeviceDesc, EndpointDesc, SsEpCompanionDesc, UsbSpeed};

    struct Device {
        cfg: Vec<u8>,
        wire: [u8; 7],
        controls: Vec<SetupPacket>,
        packets: Vec<Vec<u8>>,
        rx: Vec<u8>,
        irq: Vec<u8>,
        short: Option<usize>,
        fail_zlp: bool,
        connected: bool,
    }
    impl UsbDeviceCap for Device {
        fn device_desc(&self) -> DeviceDesc {
            unreachable!()
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::High
        }
        fn config_desc(&self) -> &[u8] {
            &self.cfg
        }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            assert_eq!(eps.iter().map(|e| e.0.address).collect::<Vec<_>>(), [0x83, 0x81, 2]);
            Ok(())
        }
        fn control_transfer(&mut self, s: SetupPacket, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            self.controls.push(s);
            assert_eq!(s.index, 3);
            assert_eq!(d.len(), usize::from(s.length));
            match (s.request_type, s.request) {
                (0x21, 0x20) => self.wire.copy_from_slice(d),
                (0xa1, 0x21) => d.copy_from_slice(&self.wire),
                (0x21, 0x22 | 0x23) => assert!(d.is_empty()),
                _ => unreachable!(),
            }
            Ok(d.len())
        }
        fn bulk_in(&mut self, ep: u8, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x81);
            d[..self.rx.len()].copy_from_slice(&self.rx);
            Ok(self.rx.len())
        }
        fn bulk_out(&mut self, ep: u8, d: &[u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 2);
            if d.is_empty() && core::mem::take(&mut self.fail_zlp) {
                return Err(UsbError::Timeout);
            }
            let n = self.short.take().unwrap_or(d.len());
            self.packets.push(d[..n].to_vec());
            Ok(n)
        }
        fn interrupt_in(&mut self, ep: u8, d: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x83);
            d[..self.irq.len()].copy_from_slice(&self.irq);
            Ok(self.irq.len())
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            unreachable!()
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
    }

    #[test]
    fn cdc_acm_line_coding_dtr_rts_zlp_and_serial_state_notifications() {
        let m = makepad_os_core::driver::parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_cdc_acm")
            .unwrap();
        assert!(m.is_usb_driver() && !m.allow_unsafe);
        for size in [64u16, 512] {
            let [lo, hi] = size.to_le_bytes();
            let n = usize::from(size);
            #[rustfmt::skip]
            let mut cfg=vec![9,2,0,0,4,1,0,128,50, 9,4,1,0,2,10,0,0,0, 7,5,0x84,2,lo,hi,0,7,5,4,2,lo,hi,0,
                8,0x0b,3,3,2,2,1,0,9,4,3,0,1,2,2,1,0,5,0x24,0,0x10,1,4,0x24,2,6,5,0x24,6,3,5,
                7,5,0x83,3,8,0,8,9,4,5,0,2,10,0,0,0,7,5,0x81,2,lo,hi,0,7,5,2,2,lo,hi,0];
            cfg[2] = cfg.len() as u8;
            let mut bad = cfg.clone();
            let idx = bad.windows(5).position(|w| w == [5, 0x24, 6, 3, 5]).unwrap();
            bad[idx + 4] = 1;
            assert!(desc::parse(&bad, 3).is_none());
            let mut cap = Device {
                cfg,
                wire: [0; 7],
                controls: vec![],
                packets: vec![],
                rx: vec![],
                irq: vec![],
                short: None,
                fail_zlp: false,
                connected: true,
            };
            let (mut driver, mut tty) = driver_probe(&mut cap, 3).unwrap();
            assert_eq!(driver.desc.data, 5);
            for (line, wire) in [
                (
                    LineCoding { rate: 115200, stop: StopBits::One, parity: Parity::None, bits: 8 },
                    [0, 0xc2, 1, 0, 0, 0, 8],
                ),
                (
                    LineCoding { rate: 921600, stop: StopBits::Two, parity: Parity::Even, bits: 8 },
                    [0, 0x10, 14, 0, 2, 2, 8],
                ),
            ] {
                driver.set_line_coding(&mut cap, line, 30).unwrap();
                assert_eq!(cap.wire, wire);
                assert_eq!(driver.line_coding(&mut cap, 30).unwrap(), line);
            }
            driver.set_control_line_state(&mut cap, true, true, 30).unwrap();
            driver.send_break(&mut cap, 60, 30).unwrap();
            assert!(cap.controls.contains(&SetupPacket::new(0x21, 0x22, 3, 3, 0)));
            assert!(cap.controls.contains(&SetupPacket::new(0x21, 0x23, 60, 3, 0)));

            let data = (0..n).map(|i| i as u8).collect::<Vec<_>>();
            assert_eq!(tty.write(&data), Ok(n));
            cap.fail_zlp = true;
            assert_eq!(driver.poll_tx(&mut cap, 30), Err(UsbError::Timeout));
            tty.write(b"next").unwrap();
            assert_eq!(driver.poll_tx(&mut cap, 30), Ok(0));
            cap.short = Some(2);
            assert_eq!(driver.poll_tx(&mut cap, 30), Ok(2));
            assert_eq!(driver.poll_tx(&mut cap, 30), Ok(2));
            assert_eq!(cap.packets, [data.clone(), vec![], b"ne".to_vec(), b"xt".to_vec()]);

            cap.rx = data.clone();
            for _ in 0..TTY_CAPACITY / n {
                assert_eq!(driver.poll_rx(&mut cap, 30), Ok(n));
            }
            assert_eq!(driver.poll_rx(&mut cap, 30), Ok(0), "backpressure before USB read");
            let mut read = vec![0; n + 1];
            assert_eq!(tty.read(&mut read), Ok(n + 1));
            assert_eq!(&read[..n], data);
            assert_eq!(driver.poll_rx(&mut cap, 30), Ok(n), "receive across ring wrap");

            let mut states = vec![];
            for fragment in [&[0xa1, 0x20, 0, 0, 3, 0, 2, 0][..], &[0x4b, 0]] {
                cap.irq = fragment.to_vec();
                driver.poll_notifications(&mut cap, 30, |s| states.push(s)).unwrap();
            }
            assert_eq!(
                states,
                [SerialState(SerialState::DCD | SerialState::DSR | SerialState::RING | SerialState::OVERRUN)]
            );
            assert_eq!(SerialState::parse(3, &[0xa1, 0x20, 0, 0, 5, 0, 2, 0, 1, 0]), None);
            cap.connected = false;
            assert_eq!(driver.poll_rx(&mut cap, 30), Err(UsbError::Disconnected));
            assert_eq!(tty.write(b"x"), Err(UsbError::Disconnected));
        }
    }
}
