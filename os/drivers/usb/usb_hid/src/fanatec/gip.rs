//! Passive decoding only. See usb.fanatec-csl-dd r3, Xbox transport boundary.

use super::supports;
use makepad_os_core::usb::{DeviceDesc, EndpointDesc, InterfaceDesc};

/// A GIP data interface shared by several controller classes. Neither this
/// interface nor its Hello establishes a CSL DD identity or wheel support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GipInterface {
    vendor: u16,
    product: u16,
    input: u8,
}

impl GipInterface {
    /// Supply only the endpoints of this interface and alternate setting.
    pub fn recognize(device: DeviceDesc, interface: InterfaceDesc, endpoints: &[EndpointDesc]) -> Option<Self> {
        let InterfaceDesc { number: 0, alt: 0, class: 0xff, subclass: 0x47, protocol: 0xd0 } = interface else {
            return None;
        };
        let [a, b] = endpoints else { return None };
        let (input, output) = if a.is_in() { (a, b) } else { (b, a) };
        // The HID and GIP presentations must have distinct product IDs.
        if supports(device.vendor, device.product) || !input.is_interrupt_in() || !output.is_interrupt_out()
            || endpoints.iter().any(|ep| ep.max_packet != 64 || ep.interval == 0 || !(1..=15).contains(&(ep.address & 0x7f)))
        {
            return None;
        }
        Some(Self { vendor: device.vendor, product: device.product, input: input.address })
    }

    /// Accept one complete primary Hello on the observed IN endpoint.
    /// Bytes 4..12 identify an individual device and are never retained.
    pub fn primary_hello(&self, endpoint: u8, message: &[u8]) -> Option<GipHello> {
        if endpoint != self.input || message.len() != 32 || !matches!(message, [0x02, 0x20, _, 28, ..]) {
            return None;
        }
        let word = |at: usize| u16::from_le_bytes([message[at], message[at + 1]]);
        if word(12) != self.vendor || word(14) != self.product {
            return None;
        }
        Some(GipHello {
            vendor: self.vendor,
            product: self.product,
            firmware_major: word(16),
            firmware_minor: word(18),
            input: self.input,
        })
    }
}

/// Public parts of a primary Hello that agrees with the USB descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GipHello {
    pub vendor: u16,
    pub product: u16,
    pub firmware_major: u16,
    pub firmware_minor: u16,
    input: u8,
}

impl GipHello {
    /// Common navigation bits from one unflagged input on the same attachment.
    /// Bits 2..=7 are Menu, View, A, B, X, Y, 8..=11 are up, down, left,
    /// right and 12..=13 are LB, RB. Other fields depend on the controller.
    pub fn navigation_buttons(&self, endpoint: u8, message: &[u8]) -> Option<u16> {
        let [0x20, 0, _, len, lo, hi, ..] = message else { return None };
        if endpoint != self.input || message.len() > 64 || message.len() != 4 + usize::from(*len) {
            return None;
        }
        Some(u16::from_le_bytes([*lo, *hi]) & 0x3ffc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic controller, unrelated to either known PC identity.
    const DEVICE: DeviceDesc = DeviceDesc {
        usb_bcd: 0x200, class: 0xff, max_packet0: 64, vendor: 0x1209, product: 0xabcd, configs: 1,
    };
    const INTERFACE: InterfaceDesc = InterfaceDesc { number: 0, alt: 0, class: 0xff, subclass: 0x47, protocol: 0xd0 };
    const IN: EndpointDesc = EndpointDesc { address: 0x83, attributes: 3, max_packet: 64, interval: 1 };
    const OUT: EndpointDesc = EndpointDesc { address: 2, ..IN };

    #[test]
    fn gip_transport_is_distinct_from_wheel_attachment() {
        let detected = |interface, endpoints: &[EndpointDesc]| GipInterface::recognize(DEVICE, interface, endpoints);
        assert!(detected(INTERFACE, &[OUT, IN]).is_some());
        assert!(!supports(DEVICE.vendor, DEVICE.product));
        assert!(detected(InterfaceDesc { alt: 1, ..INTERFACE }, &[IN, OUT]).is_none());
        assert!(detected(InterfaceDesc { protocol: 0, ..INTERFACE }, &[IN, OUT]).is_none());
        assert!(detected(INTERFACE, &[IN]).is_none());
        assert!(detected(INTERFACE, &[IN, IN]).is_none());
        assert!(detected(INTERFACE, &[IN, EndpointDesc { attributes: 2, ..OUT }]).is_none());
        assert!(detected(INTERFACE, &[OUT, EndpointDesc { address: 0x80, ..IN }]).is_none());
        assert!(detected(INTERFACE, &[OUT, EndpointDesc { max_packet: 32, ..IN }]).is_none());
        let pc = DeviceDesc { vendor: 0x0eb7, product: 0x0020, ..DEVICE };
        assert!(GipInterface::recognize(pc, INTERFACE, &[IN, OUT]).is_none());
    }

    #[test]
    fn gip_hello_checks_framing_and_identity_without_retaining_individual_bytes() {
        let gip = GipInterface::recognize(DEVICE, INTERFACE, &[IN, OUT]).unwrap();
        let mut msg = [0; 32];
        msg[..4].copy_from_slice(&[2, 0x20, 7, 28]);
        msg[12..20].copy_from_slice(&[9, 0x12, 0xcd, 0xab, 2, 1, 4, 3]);
        let hello = gip.primary_hello(IN.address, &msg).unwrap();
        assert_eq!((hello.vendor, hello.product), (DEVICE.vendor, DEVICE.product));
        assert_eq!((hello.firmware_major, hello.firmware_minor), (0x102, 0x304));
        msg[4..12].fill(0xff);
        assert_eq!(gip.primary_hello(IN.address, &msg), Some(hello));
        assert!(gip.primary_hello(OUT.address, &msg).is_none());
        for n in 0..msg.len() {
            assert!(gip.primary_hello(IN.address, &msg[..n]).is_none());
        }
        for at in [0, 1, 3, 12, 15] {
            let mut bad = msg;
            bad[at] ^= 1;
            assert!(gip.primary_hello(IN.address, &bad).is_none());
        }
        assert!(gip.primary_hello(IN.address, &msg.repeat(2)).is_none());
        let buttons = |bytes: &[u8]| hello.navigation_buttons(IN.address, bytes);
        assert_eq!(buttons(&[0x20, 0, 1, 3, 0x17, 0xe1, 0xff]), Some(0x2114));
        assert_eq!(buttons(&[0x20, 0, 2, 2, 0, 0]), Some(0));
        assert_eq!(buttons(&[0x20, 0, 3, 1, 0]), None);
        assert_eq!(buttons(&[0x20, 0, 4, 3, 0, 0]), None);
        assert_eq!(buttons(&[0x20, 1, 5, 2, 0, 0]), None);
        assert_eq!(buttons(&[0x20, 0, 6, 2, 0, 0, 0]), None);
        assert_eq!(buttons(&[0x02, 0, 7, 2, 0, 0]), None);
        assert_eq!(hello.navigation_buttons(OUT.address, &[0x20, 0, 8, 2, 0, 0]), None);
    }
}
