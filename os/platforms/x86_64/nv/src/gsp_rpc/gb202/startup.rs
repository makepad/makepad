//! R570 system information and registry payloads (doc_id nvidia.gb202-gsp).
//! The cold-boot constructor populates the discrete, non-virtualized profile.

use super::{le32, le64, NvError, MAX_PAYLOAD, PAGE, REGISTRY_ENTRY, REGISTRY_HEADER, REGISTRY_TOO_LONG, SYSTEM_INFO_BYTES};
use core::ffi::CStr;
use crate::regs::{NV_EP_PCFGM, NV_EP_PCFGM_SIZE};
use crate::transport::{PcieBusInfo, PcieTopology};
use makepad_os_core::pci::{PciDeviceDesc, PCI_BAR_64BIT, PCI_VENDOR_NVIDIA};

pub fn nv_domain_bus_dev_func(domain: u32, bus: u8, dev: u8) -> u64 {
    (u64::from(domain) << 32) | (u64::from(bus) << 8) | u64::from(dev)
}

pub struct PciId {
    pub vendor: u16,
    pub device: u16,
}

impl PciId {
    fn packed(&self) -> u32 {
        u32::from(self.vendor) | (u32::from(self.device) << 16)
    }
}

/// Additional feature flags, reserved fields and padding, indexed by wire offset.
pub struct PlatformBytes {
    pub at_40: [u8; 24],
    pub at_100: [u8; 38],
    pub at_158: [u8; 2],
    pub at_836: [u8; 12],
    pub at_897: [u8; 3],
    pub at_904: [u8; 4],
    pub at_909: [u8; 4],
    pub at_914: [u8; 6],
}

pub struct PlatformInfo {
    pub register_address: u64,
    pub framebuffer_address: u64,
    pub instance_address: u64,
    pub io_address: u64,
    /// Firmware encoding of the PCI domain, bus, device and function.
    pub pci_identifier: u64,
    pub console_bytes: u64,
    pub user_va_limit: u64,
    pub config_mirror_base: u32,
    pub config_mirror_extent: u32,
    pub gpu: PciId,
    pub subsystem: PciId,
    pub revision: u32,
    pub bridge: [u8; 10],
    pub chipset: [u8; 10],
    /// Includes the leading validity byte.
    pub acpi: [u8; 676],
    pub timer_offset_ns: u64,
    pub virtual_function: [u8; 40],
    pub primary_display: bool,
    pub pcie_link_caps: u32,
    pub preserve_video_allocations: bool,
    pub route_display_interrupts_to_cpu: bool,
    pub host_page_bytes: u64,
    pub other: PlatformBytes,
}

pub(super) fn validate_system(bytes: &[u8; SYSTEM_INFO_BYTES]) -> Result<(), NvError> {
    let gb202 = (0x2b85 << 16) | u32::from(PCI_VENDOR_NVIDIA);
    if le32(bytes, 88) != gb202 || le64(bytes, 920) != PAGE as u64 {
        return Err(NvError::InvalidArg("unexpected R570 GPU or host page size"));
    }
    let extent = le32(bytes, 84);
    if extent != 0 && le32(bytes, 80).checked_add(extent - 1).is_none() {
        return Err(NvError::InvalidArg("R570 configuration mirror range overflow"));
    }
    Ok(())
}

impl PlatformInfo {
    pub fn gb202_cold_boot(pci: &PciDeviceDesc, topology: PcieTopology, subsystem: u32, flr_supported: bool, link_caps: u32) -> Self {
        let upstream = u8::from(topology.upstream_bridge.is_some());
        let mut at_100 = [0; 38];
        at_100[24] = upstream;
        at_100[25] = u8::from(flr_supported);
        at_100[26] = u8::from(pci.bars[0].flags & PCI_BAR_64BIT != 0);
        at_100[37] = upstream;
        Self {
            register_address: pci.bars[0].phys,
            framebuffer_address: pci.bars[1].phys,
            instance_address: pci.bars[3].phys,
            io_address: pci.bars[5].phys,
            pci_identifier: nv_domain_bus_dev_func(pci.addr.segment.into(), pci.addr.bus, pci.addr.dev),
            console_bytes: 0x20000,
            user_va_limit: 1 << 47,
            config_mirror_base: NV_EP_PCFGM,
            config_mirror_extent: NV_EP_PCFGM_SIZE,
            gpu: PciId { vendor: pci.vendor_id, device: pci.device_id },
            subsystem: PciId { vendor: subsystem as u16, device: (subsystem >> 16) as u16 },
            revision: pci.rev_id.into(),
            bridge: topology.upstream_bridge.map(PcieBusInfo::to_bytes).unwrap_or_default(),
            chipset: topology.host_bridge.map(PcieBusInfo::to_bytes).unwrap_or_default(),
            acpi: [0; 676],
            timer_offset_ns: 0,
            virtual_function: [0; 40],
            primary_display: true,
            pcie_link_caps: link_caps,
            preserve_video_allocations: false,
            route_display_interrupts_to_cpu: false,
            host_page_bytes: PAGE as u64,
            other: PlatformBytes {
                at_40: [0; 24], at_100, at_158: [0; 2], at_836: [0; 12],
                at_897: [0; 3], at_904: [0; 4], at_909: [0; 4], at_914: [0; 6],
            },
        }
    }

    pub fn serialize(&self) -> Result<[u8; SYSTEM_INFO_BYTES], NvError> {
        let mut bytes = [0; SYSTEM_INFO_BYTES];
        for (off, value) in [
            (0, self.register_address), (8, self.framebuffer_address), (16, self.instance_address),
            (24, self.io_address), (32, self.pci_identifier), (64, self.console_bytes), (72, self.user_va_limit),
            (848, self.timer_offset_ns), (920, self.host_page_bytes),
        ] {
            bytes[off..off + 8].copy_from_slice(&value.to_le_bytes());
        }
        for (off, value) in [
            (80, self.config_mirror_base), (84, self.config_mirror_extent), (88, self.gpu.packed()),
            (92, self.subsystem.packed()), (96, self.revision), (900, self.pcie_link_caps),
        ] {
            bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[40..64].copy_from_slice(&self.other.at_40);
        bytes[100..138].copy_from_slice(&self.other.at_100);
        bytes[138..148].copy_from_slice(&self.bridge);
        bytes[148..158].copy_from_slice(&self.chipset);
        bytes[158..160].copy_from_slice(&self.other.at_158);
        bytes[160..836].copy_from_slice(&self.acpi);
        bytes[836..848].copy_from_slice(&self.other.at_836);
        bytes[856..896].copy_from_slice(&self.virtual_function);
        bytes[896] = u8::from(self.primary_display);
        bytes[897..900].copy_from_slice(&self.other.at_897);
        bytes[904..908].copy_from_slice(&self.other.at_904);
        bytes[908] = u8::from(self.preserve_video_allocations);
        bytes[909..913].copy_from_slice(&self.other.at_909);
        bytes[913] = u8::from(self.route_display_interrupts_to_cpu);
        bytes[914..920].copy_from_slice(&self.other.at_914);
        validate_system(&bytes)?;
        Ok(bytes)
    }
}

#[derive(Clone, Copy)]
pub enum RegistryValue<'a> {
    U32(u32),
    Binary(&'a [u8]),
    String(&'a CStr),
}

impl<'a> RegistryValue<'a> {
    fn external_bytes(self) -> &'a [u8] {
        match self {
            Self::U32(_) => &[],
            Self::Binary(bytes) => bytes,
            Self::String(value) => value.to_bytes_with_nul(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct RegistryEntry<'a> {
    pub key: &'a CStr,
    pub value: RegistryValue<'a>,
    /// Alignment padding, zero on discrete cold boot.
    pub after_type: [u8; 3],
}

pub fn gb202_baseline_registry() -> Result<Vec<u8>, NvError> {
    let keys = [c"RMSecBusResetEnable", c"RMForcePcieConfigSave", c"RMDevidCheckIgnore"];
    encode_registry(&keys.map(|key| RegistryEntry { key, value: RegistryValue::U32(1), after_type: [0; 3] }))
}

/// Encode the caller's ordered keys in a single startup message. No key set
/// is implied. Check the full payload against the slot limit before allocation.
pub fn encode_registry(entries: &[RegistryEntry<'_>]) -> Result<Vec<u8>, NvError> {
    if entries.len() > (MAX_PAYLOAD - REGISTRY_HEADER) / REGISTRY_ENTRY {
        return Err(REGISTRY_TOO_LONG);
    }
    let table_bytes = REGISTRY_HEADER + entries.len() * REGISTRY_ENTRY;
    let mut total = table_bytes;
    for entry in entries {
        if entry.key.to_bytes().is_empty() {
            return Err(NvError::InvalidArg("empty R570 registry key"));
        }
        for part in [entry.key.to_bytes_with_nul(), entry.value.external_bytes()] {
            if part.len() > MAX_PAYLOAD - total {
                return Err(REGISTRY_TOO_LONG);
            }
            total += part.len();
        }
    }

    let mut bytes = Vec::with_capacity(total);
    bytes.resize(table_bytes, 0);
    bytes[..4].copy_from_slice(&(total as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (i, entry) in entries.iter().enumerate() {
        // Put the key after its value so even an empty binary has an in-range offset.
        let start = bytes.len() as u32;
        let external = entry.value.external_bytes();
        bytes.extend_from_slice(external);
        let key = bytes.len() as u32;
        bytes.extend_from_slice(entry.key.to_bytes_with_nul());
        let (kind, data, length) = match entry.value {
            RegistryValue::U32(value) => (1, value, 4),
            RegistryValue::Binary(_) => (2, start, external.len() as u32),
            RegistryValue::String(_) => (3, start, external.len() as u32),
        };
        let off = REGISTRY_HEADER + REGISTRY_ENTRY * i;
        let row = &mut bytes[off..off + REGISTRY_ENTRY];
        row[..4].copy_from_slice(&key.to_le_bytes());
        row[4] = kind;
        row[5..8].copy_from_slice(&entry.after_type);
        row[8..12].copy_from_slice(&data.to_le_bytes());
        row[12..].copy_from_slice(&length.to_le_bytes());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::validate_registry;

    #[test]
    fn cold_startup_has_exact_discrete_bus_and_registry_fields() {
        let mut pci = PciDeviceDesc { vendor_id: 0x10de, device_id: 0x2b85, rev_id: 0xa1, ..Default::default() };
        pci.addr.bus = 1;
        pci.bars[0].flags = PCI_BAR_64BIT;
        for i in [0, 1, 3, 5] { pci.bars[i].phys = (i as u64 + 1) << 32; }
        let bridge = PcieBusInfo { device_id: 0x1234, vendor_id: 0x5678, subdevice_id: 9, subvendor_id: 10, rev_id: 11 };
        let topology = PcieTopology { upstream_bridge: Some(bridge), host_bridge: Some(PcieBusInfo { rev_id: 12, ..bridge }) };
        let data = PlatformInfo::gb202_cold_boot(&pci, topology, 0xaabbccdd, true, 0x47f905).serialize().unwrap();
        assert_eq!(nv_domain_bus_dev_func(2, 3, 4), 0x2_0000_0304);
        for (off, value) in [(0, 1), (8, 2), (16, 4), (24, 6)] { assert_eq!(le64(&data, off), value << 32); }
        assert_eq!(le64(&data, 32), 0x100);
        assert_eq!((le64(&data, 64), le64(&data, 72)), (0x20000, 1 << 47));
        assert_eq!((le32(&data, 80), le32(&data, 84)), (0x92000, 0x1000));
        assert_eq!((le32(&data, 88), le32(&data, 92), le32(&data, 96)), (0x2b8510de, 0xaabbccdd, 0xa1));
        assert_eq!(&data[124..128], &[1, 1, 1, 0]);
        assert_eq!(data[137], 1);
        assert_eq!(&data[138..158], &[0x34, 0x12, 0x78, 0x56, 9, 0, 10, 0, 11, 0, 0x34, 0x12, 0x78, 0x56, 9, 0, 10, 0, 12, 0]);
        assert!(data[158..896].iter().all(|&b| b == 0));
        assert_eq!((data[896], le32(&data, 900), data[908], data[913], le64(&data, 920)), (1, 0x47f905, 0, 0, 4096));

        let bytes = gb202_baseline_registry().unwrap();
        validate_registry(&bytes).unwrap();
        assert_eq!((le32(&bytes, 0) as usize, le32(&bytes, 4)), (bytes.len(), 3));
        for (row, key) in [(8, 56), (24, 76), (40, 98)] {
            assert_eq!((le32(&bytes, row), le32(&bytes, row + 4), le32(&bytes, row + 8), le32(&bytes, row + 12)), (key, 1, 1, 4));
        }
        assert_eq!(&bytes[56..], b"RMSecBusResetEnable\0RMForcePcieConfigSave\0RMDevidCheckIgnore\0");
    }

    #[test]
    fn platform_record_preserves_all_caller_bytes() {
        let mut info = PlatformInfo {
            register_address: 1 << 32,
            framebuffer_address: 2 << 32,
            instance_address: 3 << 32,
            io_address: 4 << 32,
            pci_identifier: 0x1122334455667788,
            console_bytes: 4096,
            user_va_limit: 1 << 47,
            config_mirror_base: 0x8000,
            config_mirror_extent: 0x1000,
            gpu: PciId { vendor: 0x10de, device: 0x2b85 },
            subsystem: PciId { vendor: 0x1234, device: 0x5678 },
            revision: 3,
            bridge: [0x10; 10],
            chipset: [0x11; 10],
            acpi: [0x12; 676],
            timer_offset_ns: 7 << 32,
            virtual_function: [0x13; 40],
            primary_display: true,
            pcie_link_caps: 0xaabbccdd,
            preserve_video_allocations: false,
            route_display_interrupts_to_cpu: true,
            host_page_bytes: 4096,
            other: PlatformBytes {
                at_40: [1; 24], at_100: [2; 38], at_158: [3; 2], at_836: [4; 12],
                at_897: [5; 3], at_904: [6; 4], at_909: [7; 4], at_914: [8; 6],
            },
        };
        info.acpi[0] = 1;
        let bytes = info.serialize().unwrap();
        assert_eq!(bytes.len(), 928);
        for i in 0..4 {
            assert_eq!(le64(&bytes, i * 8), (i as u64 + 1) << 32);
        }
        assert_eq!(le64(&bytes, 32), 0x1122334455667788);
        assert_eq!((le64(&bytes, 64), le64(&bytes, 72)), (4096, 1 << 47));
        assert_eq!((le32(&bytes, 80), le32(&bytes, 84)), (0x8000, 0x1000));
        assert_eq!((le32(&bytes, 88), le32(&bytes, 92), le32(&bytes, 96)), (0x2b8510de, 0x56781234, 3));
        assert_eq!(&bytes[160..836], &info.acpi);
        assert_eq!((le64(&bytes, 848), le32(&bytes, 900), le64(&bytes, 920)), (7 << 32, 0xaabbccdd, 4096));
        assert_eq!((bytes[896], bytes[908], bytes[913]), (1, 0, 1));
        for (range, marker) in [
            (40..64, 1), (100..138, 2), (138..148, 0x10), (148..158, 0x11), (158..160, 3),
            (836..848, 4), (856..896, 0x13), (897..900, 5), (904..908, 6), (909..913, 7), (914..920, 8),
        ] {
            assert!(bytes[range].iter().all(|&b| b == marker));
        }
        info.config_mirror_base = u32::MAX;
        assert!(info.serialize().is_err());
        info.config_mirror_base = 0x8000;
        info.gpu.device = 0x22e8;
        assert!(info.serialize().is_err());
    }

    #[test]
    fn registry_offsets_are_relative_to_the_full_payload() {
        let entries = [
            RegistryEntry { key: c"A", value: RegistryValue::U32(0x11223344), after_type: [1, 2, 3] },
            RegistryEntry { key: c"B", value: RegistryValue::Binary(&[1, 0, 3]), after_type: [4, 5, 6] },
            RegistryEntry { key: c"C", value: RegistryValue::String(c"x"), after_type: [7, 8, 9] },
        ];
        let bytes = encode_registry(&entries).unwrap();
        validate_registry(&bytes).unwrap();
        assert_eq!((le32(&bytes, 0), le32(&bytes, 4)), (67, 3));
        for (i, expected) in [(56, 1, 0x11223344, 4), (61, 2, 58, 3), (65, 3, 63, 2)].into_iter().enumerate() {
            let at = 8 + i * 16;
            assert_eq!((le32(&bytes, at), bytes[at + 4], le32(&bytes, at + 8), le32(&bytes, at + 12)), expected);
            assert_eq!(&bytes[at + 5..at + 8], &entries[i].after_type);
        }
        assert_eq!(&bytes[56..], b"A\0\x01\0\x03B\0x\0C\0");
    }

    #[test]
    fn registry_preflights_the_single_frame_limit() {
        let entry = RegistryEntry { key: c"K", value: RegistryValue::Binary(&[]), after_type: [0; 3] };
        validate_registry(&encode_registry(&[entry]).unwrap()).unwrap();
        assert!(encode_registry(&[RegistryEntry { key: c"", ..entry }]).is_err());
        let data = vec![0x7f; 65456 - 26 + 1];
        let exact = RegistryEntry { value: RegistryValue::Binary(&data[..data.len() - 1]), ..entry };
        let bytes = encode_registry(&[exact]).unwrap();
        assert_eq!(bytes.len(), 65456);
        validate_registry(&bytes).unwrap();
        let over = RegistryEntry { value: RegistryValue::Binary(&data), ..entry };
        assert_eq!(encode_registry(&[over]), Err(REGISTRY_TOO_LONG));
        assert_eq!(encode_registry(&vec![entry; 4091]), Err(REGISTRY_TOO_LONG));
    }
}
