//! Write-only UART profile and passive identification from
//! `os/docs/hw/usb/ft232r-ch340.md` (usb.ft232r-ch340 r1).

use super::{LineCoding, Parity, Queues, StopBits, TtyPort};
use alloc::sync::Arc;
use core::sync::atomic::Ordering::{Acquire, Release};
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::{self, ConfigItem, EndpointDesc, SetupPacket},
};

pub enum Bridge {
    Ft232r(Ft232r, TtyPort),
    /// The line initialization sequence is unverified. No TTY is exposed.
    Ch340,
}

/// Inspect the descriptors already in memory. Configure no pipes or lines.
pub fn detect(cap: &dyn UsbDeviceCap) -> Option<Bridge> {
    let device = cap.device_desc();
    let (subclass, protocol, packet, input, status) = match (device.vendor, device.product) {
        (0x0403, 0x939b) => (0xff, 0xff, 64, 0x81, false),
        (0x1a86, 0x7523) => (1, 2, 32, 0x82, true),
        _ => return None,
    };
    let config = cap.config_desc();
    // Both observed layouts consist of a configuration, one interface and
    // standard endpoint descriptors. Check bNumEndpoints as well as the walk.
    let count = 2 + usize::from(status);
    if config.len() != 9 + 9 + 7 * count || config[0] != 9 || config[9] != 9 || usize::from(config[13]) != count
        || usize::from(u16::from_le_bytes([config[2], config[3]])) != config.len()
    {
        return None;
    }
    let mut interface = false;
    let mut valid = true;
    let mut output = None;
    let mut has_input = false;
    let mut has_status = false;
    usb::walk_config(config, |item| match item {
        ConfigItem::Config { interfaces, .. } => valid &= interfaces == 1,
        ConfigItem::Interface(i) => {
            valid &= !interface && (i.number, i.alt, i.class, i.subclass, i.protocol) == (0, 0, 0xff, subclass, protocol);
            interface = true;
        }
        ConfigItem::Endpoint(ep) if interface => match (ep.address, ep.attributes, ep.max_packet, ep.interval) {
            (2, 2, n, 0) if n == packet && output.is_none() => output = Some(ep),
            (a, 2, n, 0) if a == input && n == packet && !has_input => has_input = true,
            (0x81, 3, 8, 1) if status && !has_status => has_status = true,
            _ => valid = false,
        },
        _ => valid = false,
    });
    let output = output?;
    if !valid || !has_input || status != has_status {
        return None;
    }
    if status {
        return Some(Bridge::Ch340);
    }
    let queues = Queues::new(None, false);
    Some(Bridge::Ft232r(Ft232r { output, queues: queues.clone() }, TtyPort(queues)))
}

pub struct Ft232r {
    output: EndpointDesc,
    queues: Arc<Queues>,
}

impl Ft232r {
    pub const LINE: LineCoding = LineCoding { rate: 921600, bits: 8, stop: StopBits::One, parity: Parity::None };

    pub fn disconnect(&self) {
        self.queues.connected.store(false, Release);
    }

    pub fn is_connected(&self) -> bool {
        self.queues.connected.load(Acquire)
    }

    /// Only an explicit line configuration enables writes on this attachment.
    /// Leave DTR and RTS alone unless their states were explicitly requested.
    pub fn configure(
        &mut self,
        cap: &mut dyn UsbDeviceCap,
        line: Option<LineCoding>,
        control: Option<(bool, bool)>,
        ms: u32,
    ) -> Result<(), UsbError> {
        if !self.is_connected() || !cap.is_connected() {
            self.disconnect();
            return Err(UsbError::Disconnected);
        }
        if line.is_some_and(|l| l != Self::LINE) || (line.is_none() && control.is_none()) {
            return Err(UsbError::InvalidArg);
        }
        if !self.queues.configured.load(Acquire) {
            if line.is_none() {
                return Err(UsbError::PermissionDenied);
            }
            cap.configure_endpoints(&[(self.output, None)])?;
        }
        let mut set = |request, value| {
            let setup = SetupPacket::new(0x40, request, value, 0, 0);
            match cap.control_transfer(setup, &mut [], ms) {
                Ok(0) => Ok(()),
                result => {
                    self.disconnect();
                    Err(result.err().unwrap_or(UsbError::Io))
                }
            }
        };
        if line.is_some() {
            set(2, 0)?; // No flow control.
            set(3, 0x8003)?; // Divisor 3.25.
            set(4, 8)?; // 8N1, break clear.
        }
        if let Some((dtr, rts)) = control {
            set(1, 0x0300 | u16::from(dtr) | (u16::from(rts) << 1))?;
        }
        self.queues.configured.store(true, Release);
        Ok(())
    }

    pub fn needs_polling(&self) -> bool {
        self.is_connected() && self.queues.configured.load(Acquire) && self.queues.tx.available() != 0
    }

    /// Submit one batch without a CDC terminating packet. An ambiguous transfer
    /// retires this attachment so a later poll cannot replay accepted bytes.
    pub fn poll_tx(&mut self, cap: &mut dyn UsbDeviceCap, scratch: &mut [u8], ms: u32) -> Result<usize, UsbError> {
        if !self.needs_polling() {
            return Ok(0);
        }
        let count = self.queues.tx.peek(scratch);
        if count == 0 {
            return Err(UsbError::InvalidArg);
        }
        let result = if cap.is_connected() {
            cap.bulk_out(self.output.address, &scratch[..count], ms)
        } else {
            Err(UsbError::Disconnected)
        };
        match result {
            Ok(n) if n > 0 && n <= count => {
                self.queues.tx.consume(n);
                Ok(n)
            }
            _ => {
                self.disconnect();
                Err(result.err().unwrap_or(UsbError::Io))
            }
        }
    }
}

impl Drop for Ft232r {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::usb::{DeviceDesc, SsEpCompanionDesc, UsbSpeed};

    struct Mock {
        desc: DeviceDesc,
        config: Vec<u8>,
        controls: Vec<SetupPacket>,
        output: Vec<Vec<u8>>,
        sent: Option<Result<usize, UsbError>>,
        fail_request: Option<u8>,
        configured: bool,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                desc: DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 8, vendor: 0x0403, product: 0x939b, configs: 1 },
                config: vec![
                    9, 2, 32, 0, 1, 1, 0, 128, 50, 9, 4, 0, 0, 2, 0xff, 0xff, 0xff, 0,
                    7, 5, 0x81, 2, 64, 0, 0, 7, 5, 2, 2, 64, 0, 0,
                ],
                controls: vec![], output: vec![], sent: None, fail_request: None, configured: false,
            }
        }
    }

    impl UsbDeviceCap for Mock {
        fn device_desc(&self) -> DeviceDesc { self.desc }
        fn config_desc(&self) -> &[u8] { &self.config }
        fn speed(&self) -> UsbSpeed { UsbSpeed::Full }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            assert_eq!(eps.len(), 1);
            assert_eq!(eps[0].0.address, 2);
            self.configured = true;
            Ok(())
        }
        fn control_transfer(&mut self, setup: SetupPacket, bytes: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert!(self.configured && bytes.is_empty());
            self.controls.push(setup);
            if self.fail_request == Some(setup.request) { Err(UsbError::Stall) } else { Ok(0) }
        }
        fn bulk_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 2);
            assert!(!data.is_empty());
            self.output.push(data.to_vec());
            self.sent.take().unwrap_or(Ok(data.len()))
        }
        fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> { unreachable!() }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> { unreachable!() }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> { unreachable!() }
    }

    #[test]
    fn bridge_detection_requires_the_observed_endpoints_and_interface() {
        let mut dev = Mock::new();
        dev.desc.product = 0x6001;
        assert!(detect(&dev).is_none());
        dev.desc.product = 0x939b;
        dev.config[13] = 3;
        assert!(detect(&dev).is_none());
        dev.config[13] = 2;
        dev.config[15] = 0;
        assert!(detect(&dev).is_none());
        dev.config[15] = 0xff;
        dev.config[27] = 0x82;
        assert!(detect(&dev).is_none());
        dev.desc.vendor = 0x1a86;
        dev.desc.product = 0x7523;
        dev.config = vec![
            9, 2, 39, 0, 1, 1, 0, 128, 50, 9, 4, 0, 0, 3, 0xff, 1, 2, 0,
            7, 5, 2, 2, 32, 0, 0, 7, 5, 0x82, 2, 32, 0, 0, 7, 5, 0x81, 3, 8, 0, 1,
        ];
        assert!(matches!(detect(&dev), Some(Bridge::Ch340)));
        dev.config.pop();
        assert!(detect(&dev).is_none());
    }

    #[test]
    fn ft232r_configuration_is_explicit_and_partial_writes_resume_at_the_suffix() {
        let mut dev = Mock::new();
        let Some(Bridge::Ft232r(mut driver, mut tty)) = detect(&dev) else { panic!() };
        assert_eq!(tty.write(b"test"), Err(UsbError::PermissionDenied));
        assert!(!driver.needs_polling() && !tty.write_ready());
        assert_eq!(driver.configure(&mut dev, None, Some((true, true)), 50), Err(UsbError::PermissionDenied));
        let wrong = LineCoding { rate: 115200, ..Ft232r::LINE };
        assert_eq!(driver.configure(&mut dev, Some(wrong), None, 50), Err(UsbError::InvalidArg));
        assert!(!dev.configured && dev.controls.is_empty());
        driver.configure(&mut dev, Some(Ft232r::LINE), None, 50).unwrap();
        assert_eq!(dev.controls, [
            SetupPacket::new(0x40, 2, 0, 0, 0),
            SetupPacket::new(0x40, 3, 0x8003, 0, 0),
            SetupPacket::new(0x40, 4, 8, 0, 0),
        ]);
        driver.configure(&mut dev, None, Some((true, true)), 50).unwrap();
        assert_eq!(dev.controls[3], SetupPacket::new(0x40, 1, 0x0303, 0, 0));
        assert!(tty.write_ready());
        assert_eq!(tty.read(&mut [0]), Err(UsbError::PermissionDenied));
        let data: [u8; 70] = core::array::from_fn(|i| i as u8);
        assert_eq!(tty.write(&data), Ok(70));
        dev.sent = Some(Ok(6));
        let mut buf = [0; 128];
        assert_eq!(driver.poll_tx(&mut dev, &mut buf, 50), Ok(6));
        assert_eq!(driver.poll_tx(&mut dev, &mut buf, 50), Ok(64));
        assert_eq!(driver.poll_tx(&mut dev, &mut buf, 50), Ok(0));
        assert_eq!(dev.output, [data.to_vec(), data[6..].to_vec()]);
    }

    #[test]
    fn uncertain_transfer_is_never_replayed() {
        let mut dev = Mock::new();
        let Some(Bridge::Ft232r(mut driver, mut tty)) = detect(&dev) else { panic!() };
        driver.configure(&mut dev, Some(Ft232r::LINE), None, 50).unwrap();
        tty.write(b"example").unwrap();
        let mut buf = [0; 64];
        dev.sent = Some(Err(UsbError::Timeout));
        assert_eq!(driver.poll_tx(&mut dev, &mut buf, 50), Err(UsbError::Timeout));
        assert_eq!(driver.poll_tx(&mut dev, &mut buf, 50), Ok(0));
        assert_eq!(dev.output.len(), 1);
        assert_eq!(tty.write(b"test"), Err(UsbError::Disconnected));
        let Some(Bridge::Ft232r(mut next, mut fresh)) = detect(&dev) else { panic!() };
        assert_eq!(fresh.write(b"test"), Err(UsbError::PermissionDenied));
        dev.fail_request = Some(3);
        assert_eq!(next.configure(&mut dev, Some(Ft232r::LINE), Some((true, true)), 50), Err(UsbError::Stall));
        assert_eq!(dev.controls.last().unwrap().request, 3);
        assert!(!fresh.write_ready());
    }
}
