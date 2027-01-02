//! Wireless links for MakepadOS workstations and laptops, in safe Rust:
//!
//! - [`iwlwifi`]: Intel Wi-Fi 6/6E/7 PCIe NICs (AX200, AX201, AX210, AX211, BE200), booted from
//!   a user-supplied `/firmware/iwlwifi-*.ucode` in makepad-store, exposing raw 802.11 frames
//!   through [`iwlwifi::WifiRadio`] to the supplicant.
//! - [`bt`]: Bluetooth controllers over USB (class E0:01:01), UART H4 and the Apple Silicon
//!   Broadcom PCIe functions ([`bt::bcm_pcie`]): HCI, L2CAP, HID keyboards, mice and Apple
//!   Magic devices as input events, and an A2DP source with an integer SBC encoder.
//! - [`sdio`]: SDIO 3.00 enumeration and CIS parsing for the WuQi `WQ9201S`, the load of the
//!   owner's firmware, a station interface, scans, a WPA2 connection and its frames.
//!   `driver_probe` binds nothing to it yet.
//! - [`firmware`]: the user-supplied firmware files both read from makepad-store.
//!
//! The crate is a source driver (`driver.toml`): no `unsafe`, no floating point, no crates beyond
//! `makepad-os-core`, and every device input is bounds-checked before use.
#![cfg_attr(not(any(test, feature = "sim")), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bt;
pub mod firmware;
pub mod iwlwifi;
pub mod sdio;

/// A device the driver manager offers this driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeTarget {
    Pci { vendor: u16, device: u16, class: u8, subclass: u8 },
    /// The class triple of a USB device or one of its interfaces.
    Usb { class: u8, subclass: u8, protocol: u8 },
}

/// What the driver will drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probed {
    Wifi(&'static iwlwifi::regs::IwlPciId),
    /// USB Bluetooth.
    Bluetooth,
    /// The Broadcom Bluetooth function of an Apple combo chip, on PCIe.
    BluetoothPcie(&'static bt::bcm_pcie_regs::BcmBtPciId),
}

/// The manifest's probe entry: `Some` for the devices this driver binds.
pub fn driver_probe(target: ProbeTarget) -> Option<Probed> {
    match target {
        ProbeTarget::Pci { vendor, device, class, subclass } => {
            // Apple's Broadcom Bluetooth functions report 02:80 or 0d:11: matched by id alone.
            if let Some(id) = bt::bcm_pcie_regs::match_bcm_bt_pci(vendor, device) {
                return Some(Probed::BluetoothPcie(id));
            }
            if class != iwlwifi::regs::PCI_CLASS_NETWORK || subclass != iwlwifi::regs::PCI_SUBCLASS_NETWORK_OTHER {
                return None;
            }
            iwlwifi::regs::match_pci(vendor, device).map(Probed::Wifi)
        }
        ProbeTarget::Usb { class, subclass, protocol } => {
            (class == bt::USB_CLASS_WIRELESS && subclass == bt::USB_SUBCLASS_RF && protocol == bt::USB_PROTOCOL_BLUETOOTH).then_some(Probed::Bluetooth)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt::bcm_pcie_regs::BcmBtFamily;
    use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverCap, DriverExecutionMode, HardwareMatch, LoadStage, SandboxPolicy};

    /// `driver.toml` as shipped. A source driver may not read files (core's safe-Rust gate
    /// refuses `include_str!` and `std::fs` in any `.rs` file it ships), so the text is kept
    /// here too; keep the two the same.
    const DRIVER_TOML: &str = r#"# MakepadOS source-driver manifest, in the flat format `makepad_os_core::driver` parses.
# The driver manager loads this crate only when the hardware matches, compiles it ahead of time
# and caches the result.
[driver]
name = "wireless"
version = "0.1.0"
root = "src/lib.rs"
probe = "driver_probe"
deps = ["makepad_os_core", "makepad_os_apple_core"]
# Intel Wi-Fi 6/6E/7 PCIe NICs are network controllers of class 02:80; `driver_probe` keeps
# only the device ids of `iwlwifi::regs::IWL_PCI_IDS`.
pci_class = "02:80"
# Apple Broadcom PCIe Bluetooth (BCM4377/4378/4387/4388), bound by id whatever class code the
# function reports (02:80 or 0d:11); `driver_probe` keeps only `bt::bcm_pcie_regs::BCM_BT_PCI_IDS`.
pci = ["14e4:5fa0", "14e4:5f69", "14e4:5f71", "14e4:5f72"]
# USB Bluetooth: Wireless Controller, RF, Bluetooth programming interface.
usb_class = "e0:01:01"
# Pure safe Rust: MMIO, DMA and USB come from the kernel as safe capabilities.
allow_unsafe = false
caps = ["pci", "mmio", "dma", "irq", "usb", "network", "input"]
# Bluetooth keyboards work at boot; Wi-Fi firmware comes from makepad-store once it is mounted.
stage = "both"
"#;

    #[test]
    fn wireless_manifest_matches_apple_bcm4377_4378_4387_4388_and_rejects_bcm_wifi() {
        let m = parse_driver_manifest(DRIVER_TOML, "/drivers/wireless").expect("driver.toml parses with core's parser");
        assert_eq!((m.name.as_str(), m.root_src.as_str(), m.entry_probe.as_str()), ("wireless", "/drivers/wireless/src/lib.rs", "driver_probe"));
        let bcm = |device| HardwareMatch::PciId { vendor: 0x14E4, device };
        assert_eq!(m.matches, [HardwareMatch::PciClass { class: 0x02, subclass: 0x80 }, bcm(0x5FA0), bcm(0x5F69), bcm(0x5F71), bcm(0x5F72), HardwareMatch::UsbClass { class: 0xE0, subclass: 0x01, protocol: 0x01 }]);
        for id in &bt::bcm_pcie_regs::BCM_BT_PCI_IDS {
            assert!(m.matches.contains(&bcm(id.device)), "the manifest offers {}", id.name);
        }
        assert!(!m.allow_unsafe && !m.capabilities.contains(&DriverCap::UnsafeCode), "safe Rust only");
        assert_eq!(m.load_stage, LoadStage::Both);
        assert!(m.is_usb_driver(), "a USB driver: always sandboxed");
        // The gate the driver manager runs before compiling, over a source in this crate's style.
        let src: &[u8] = b"#![forbid(unsafe_code)]\nextern crate alloc;\npub fn driver_probe() {}\n";
        assert_eq!(verify_driver_safety(SandboxPolicy::EnforceSafe, &m, &[("src/lib.rs", src)]), Ok(DriverExecutionMode::SandboxedSafe));

        let ax210 = ProbeTarget::Pci { vendor: 0x8086, device: 0x2725, class: 0x02, subclass: 0x80 };
        assert!(matches!(driver_probe(ax210), Some(Probed::Wifi(id)) if id.name == "Wi-Fi 6E AX210"));
        assert_eq!(driver_probe(ProbeTarget::Pci { vendor: 0x8086, device: 0x2725, class: 0x02, subclass: 0x00 }), None, "an Ethernet function");
        assert_eq!(driver_probe(ProbeTarget::Pci { vendor: 0x14E4, device: 0x43A0, class: 0x02, subclass: 0x80 }), None, "another vendor's Wi-Fi");
        assert_eq!(driver_probe(ProbeTarget::Pci { vendor: 0x14E4, device: 0x4434, class: 0x02, subclass: 0x80 }), None, "BCM4388 Wi-Fi (function 0)");
        for (device, family) in [(0x5FA0, BcmBtFamily::Bcm4377), (0x5F69, BcmBtFamily::Bcm4378), (0x5F71, BcmBtFamily::Bcm4387), (0x5F72, BcmBtFamily::Bcm4388)] {
            for (class, subclass) in [(0x02, 0x80), (0x0D, 0x11)] {
                let probed = driver_probe(ProbeTarget::Pci { vendor: 0x14E4, device, class, subclass });
                assert!(matches!(probed, Some(Probed::BluetoothPcie(id)) if id.family == family), "{device:04x} as {class:02x}:{subclass:02x}: {probed:?}");
            }
        }
        assert_eq!(driver_probe(ProbeTarget::Pci { vendor: 0x8086, device: 0x5F72, class: 0x0D, subclass: 0x11 }), None, "the id belongs to Broadcom only");
        assert_eq!(driver_probe(ProbeTarget::Usb { class: 0xE0, subclass: 0x01, protocol: 0x01 }), Some(Probed::Bluetooth));
        assert_eq!(driver_probe(ProbeTarget::Usb { class: 0xE0, subclass: 0x01, protocol: 0x04 }), None, "an AMP controller");
    }
}
