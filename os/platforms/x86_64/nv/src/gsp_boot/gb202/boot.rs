//! GB202 discrete cold boot, doc_id nvidia.gb202-gsp, release 570.144.
//! Passive admission and byte records. Mapping, pinning and publication belong to the caller.

use super::{Bootloader, Fmc};
use super::fsp::{self, COT_REQUEST_HEADER, SINGLE_PACKET};
use core::cell::{Cell, RefCell};
use crate::gsp_boot::{GspFirmware, GSP_FW_WPR_META_MAGIC, PAGE};
use crate::regs::*;
use crate::{NvError, NvTransport};
use makepad_os_core::pci::{find_cap, ConfigAccess, PCI_CAP_ID_EXP, PCI_CAP_PTR, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE, PCI_COMMAND};

#[path = "../../../../../../kernel/src/dev/gb202_resources.rs"]
pub mod resources;

pub const WPR_BYTES: usize = 256;
pub const FMC_ARGS_BYTES: usize = 80;
const COT_BODY_BYTES: usize = 860;
pub const COT_REQUEST_BYTES: usize = 8 + COT_BODY_BYTES;

const MIB: u64 = 1 << 20;
const UNPROTECTED_HEAP: u64 = 0x220000;
const PMU: u32 = 0x1820000;
const FRTS: u32 = 0x100000;

/// Use the bounded core PCI walk, retaining transport errors and rejecting
/// malformed pointers before the conventional walk masks their two low bits.
pub fn find_pci_capability(read: impl FnMut(u16) -> Result<u32, NvError>, id: u8) -> Result<Option<u16>, NvError> {
    struct ReadOnly<F> {
        read: RefCell<F>,
        error: RefCell<Option<NvError>>,
        visited: Cell<u64>,
        id: u8,
    }
    impl<F: FnMut(u16) -> Result<u32, NvError>> ConfigAccess for ReadOnly<F> {
        fn read32(&self, off: u16) -> u32 {
            let err = match (self.read.borrow_mut())(off) {
                Err(e) => e,
                Ok(u32::MAX) => NvError::InvalidArg("inaccessible PCI capability list"),
                Ok(word) => {
                    if off == PCI_COMMAND || (off != PCI_CAP_PTR && word as u8 == self.id) { return word; }
                    let next = if off == PCI_CAP_PTR { word as u8 } else { (word >> 8) as u8 };
                    if next == 0 { return word; }
                    // Exhausting the walk on a cycle cannot establish SSVID absence.
                    let bit = 1u64 << (next / 4);
                    if next < 0x40 || next & 3 != 0 {
                        NvError::InvalidArg("invalid PCI capability offset")
                    } else if self.visited.get() & bit != 0 {
                        NvError::InvalidArg("cyclic PCI capability list")
                    } else {
                        self.visited.set(self.visited.get() | bit);
                        return word;
                    }
                }
            };
            *self.error.borrow_mut() = Some(err);
            0
        }
        fn write32(&self, _: u16, _: u32) { unreachable!("read-only PCI capability walk") }
    }
    let cfg = ReadOnly { read: RefCell::new(read), error: RefCell::new(None), visited: Cell::new(0), id };
    let offset = find_cap(&cfg, id);
    if let Some(err) = cfg.error.into_inner() { return Err(err); }
    Ok((offset != 0).then_some(u16::from(offset)))
}

/// The secure scratch words around the boot firmware's progress (bits 7:0 of the second),
/// which RM checks before it trains an HDMI FRL link.
pub const GFW_BOOT_PROGRESS_WORDS: [u32; 4] = [
    NV_PGC6_AON_SECURE_SCRATCH_GROUP_05 - 4, NV_PGC6_AON_SECURE_SCRATCH_GROUP_05,
    NV_PGC6_AON_SECURE_SCRATCH_GROUP_05 + 4, NV_PGC6_AON_SECURE_SCRATCH_GROUP_05 + 8,
];

/// Logs those words at one checkpoint of the boot (`tag`): a value that turns zero between two
/// checkpoints names the step that clears it. Four reads and no write; nothing without a log.
pub fn log_gfw_boot_progress<T: NvTransport>(tag: &str, tx: &T, log_sink: Option<fn(&str)>) {
    let Some(log) = log_sink else { return };
    let [below, progress, above, last] = GFW_BOOT_PROGRESS_WORDS.map(|off| tx.bar0_read32(off));
    log(&format!(
        "GB202 boot firmware progress {tag}: {:#010x} = {below:#010x} {progress:#010x} {above:#010x} {last:#010x}",
        GFW_BOOT_PROGRESS_WORDS[0]
    ));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gb202PreCotProbe {
    pub fb_bytes: u64,
    pub vga_workspace_size: u64,
    pub pcie_cap: u16,
    pub flr_supported: bool,
    pub link_caps: u32,
    pub command: u32,
    pub subsystem: u32,
    pub topology: crate::PcieTopology,
}

impl Gb202PreCotProbe {
    /// nvidia.gb202-reservations r3. No PCI writes, BAR sizing or EMEM data access.
    pub fn observe<T: NvTransport>(tx: &T, log_sink: Option<fn(&str)>) -> Result<Self, NvError> {
        let desc = tx.pci_desc();
        if !resources::valid_mirror(u32::from(desc.device_id) << 16 | u32::from(desc.vendor_id)) {
            return Err(NvError::NoDevice);
        }
        let pci = |off| {
            let word = tx.pci_cfg_read32(off)?;
            if let Some(log) = log_sink { log(&format!("GB202 PCI {off:#04x} = {word:#010x}")); }
            if word == u32::MAX { return Err(NvError::InvalidArg("inaccessible GB202 PCI configuration")); }
            Ok(word)
        };
        let command = pci(PCI_COMMAND)?;
        if command & u32::from(PCI_CMD_BUS_MASTER | PCI_CMD_MEM_SPACE) != u32::from(PCI_CMD_MEM_SPACE) {
            return Err(NvError::InvalidArg("GB202 requires Memory Space enabled and BusMaster disabled"));
        }
        let pcie_cap = find_pci_capability(|off| if off == PCI_COMMAND { Ok(command) } else { pci(off) }, PCI_CAP_ID_EXP)?
            .filter(|&p| resources::valid_capability(p))
            .ok_or(NvError::InvalidArg("missing or truncated GB202 PCIe capability"))?;
        if let Some(log) = log_sink { log(&format!("GB202 PCIe capability @ {pcie_cap:#04x}")); }
        let flr_supported = pci(pcie_cap + 4)? & (1 << 28) != 0;
        let dev_status = pci(pcie_cap + 8)?;
        let link_caps = pci(pcie_cap + 12)?;
        let subsystem = pci(0x2c)?;
        if dev_status & (1 << 21) != 0 {
            return Err(NvError::InvalidArg("GB202 PCIe transactions pending before COT"));
        }
        let read = |off| {
            let word = tx.bar0_read32(off);
            if let Some(log) = log_sink { log(&format!("GB202 BAR0 {off:#010x} = {word:#010x}")); }
            word
        };
        let boot0 = read(NV_PMC_BOOT_0);
        let boot42 = read(NV_PMC_BOOT_42);
        if resources::is_pri_invalid(boot0) || resources::is_pri_invalid(boot42) || !resources::valid_mirror(read(NV_EP_PCFGM)) {
            return Err(NvError::InvalidArg("GB202 BAR0 inaccessible or PCI mirror mismatch"));
        }
        fsp::observe_fsp_ready(tx, 4000, log_sink)?;
        for (head, tail) in [(NV_FSP_QUEUE_HEAD0, NV_FSP_QUEUE_TAIL0), (NV_FSP_MSGQ_HEAD0, NV_FSP_MSGQ_TAIL0)] {
            if fsp::EmemPacket::from_cursors(read(head), read(tail)).map_err(NvError::Fsp)?.is_some() {
                return Err(NvError::InvalidArg("GB202 FSP channel zero occupied before COT"));
            }
        }
        let usable = resources::usable_fb_bytes(read(NV_USABLE_FB_SIZE_IN_MB));
        let legacy = resources::legacy_fb_bytes(read(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY));
        let high = resources::high_pri_fb_bytes(read(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB));
        let wpr1 = resources::decode_wpr(read(NV_PFB_PRI_MMU_WPR1_ADDR_LO), read(NV_PFB_PRI_MMU_WPR1_ADDR_HI));
        let wpr2 = resources::decode_wpr(read(NV_PFB_PRI_MMU_WPR2_ADDR_LO), read(NV_PFB_PRI_MMU_WPR2_ADDR_HI));
        let vga = read(NV_PDISP_VGA_WORKSPACE_BASE);
        if let Some(log) = log_sink {
            log(&format!("GB202 FB bytes usable={usable:?} legacy={legacy:?} high-PRI={high:?} WPR1={wpr1:?} WPR2={wpr2:?}"));
        }
        if wpr2.map_err(NvError::InvalidArg)?.active {
            return Err(NvError::InvalidArg("WPR2 already active; GB202 requires SBR or cold power cycle"));
        }
        wpr1.map_err(NvError::InvalidArg)?;
        let fb_bytes = usable.map_err(NvError::InvalidArg)?;
        let high_bytes = high.map_err(NvError::InvalidArg)?;
        let legacy_bytes = match legacy {
            Ok(v) => v,
            Err(_) if high_bytes != 0 => 0,
            Err(err) => return Err(NvError::InvalidArg(err)),
        };
        let ranges = [legacy_bytes, high_bytes];
        if fb_bytes < 1 << 30
            || ranges == [0, 0]
            || ranges.iter().any(|&v| v != 0 && v != fb_bytes)
        {
            return Err(NvError::InvalidArg("GB202 framebuffer capacity mismatch"));
        }
        let vga_workspace_size = resources::vga_workspace_size(vga, fb_bytes).map_err(NvError::InvalidArg)?;
        let topology = tx.try_pcie_topology()?;
        if let Some(log) = log_sink { log(&format!("GB202 PCIe {topology:x?} VGA workspace={vga_workspace_size:#x}")); }
        Ok(Self { fb_bytes, vga_workspace_size, pcie_cap, flr_supported, link_caps, command, subsystem, topology })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SystemMemory {
    Coherent = 1,
    Noncoherent = 2,
}

/// A contiguous device-visible mapping. Capacity can exceed the logical data size.
#[derive(Clone, Copy, Debug)]
pub struct DmaRegion {
    pub address: u64,
    pub capacity: u64,
    pub memory: SystemMemory,
}

#[derive(Clone, Copy, Debug)]
pub struct BootDma {
    pub radix_root: DmaRegion,
    pub bootloader: DmaRegion,
    pub rm_signature: DmaRegion,
    pub wpr: DmaRegion,
    pub libos: DmaRegion,
    pub fmc_image: DmaRegion,
    pub fmc_args: DmaRegion,
}

/// Platform inputs for implicit WPR placement. Framebuffer capacity is physical
/// memory, independent of BAR aperture size. The FRTS distance needs platform
/// confirmation and is passed through without computing a framebuffer address.
#[derive(Clone, Copy, Debug)]
pub struct ColdBoot {
    pub framebuffer_bytes: u64,
    pub frts_distance: u64,
    pub vga_workspace_size: u64,
    pub wpr_flags: u8,
    pub init_flags: u32,
}

pub struct BootRecords {
    pub wpr: [u8; WPR_BYTES],
    pub fmc_args: [u8; FMC_ARGS_BYTES],
    pub cot_request: [u8; COT_REQUEST_BYTES],
}

impl BootDma {
    fn validate(&self, loader_bytes: usize, signature_bytes: usize, fmc_bytes: usize) -> Result<(), NvError> {
        if self.wpr.memory != SystemMemory::Coherent || self.libos.memory != SystemMemory::Noncoherent {
            return Err(NvError::InvalidArg("GB202 FMC DMA targets do not match the cold boot profile"));
        }
        let regions = [
            (self.radix_root, PAGE, PAGE),
            (self.bootloader, loader_bytes, 1),
            (self.rm_signature, signature_bytes, 1),
            (self.wpr, WPR_BYTES, 8),
            (self.libos, PAGE, PAGE),
            (self.fmc_image, fmc_bytes, 1),
            (self.fmc_args, FMC_ARGS_BYTES, 8),
        ];
        for (i, &(region, bytes, alignment)) in regions.iter().enumerate() {
            if region.address == 0 || region.address % alignment as u64 != 0 || region.capacity < bytes as u64 {
                return Err(NvError::InvalidArg("invalid GB202 boot DMA address, alignment or capacity"));
            }
            let end = region.address.checked_add(region.capacity).ok_or(NvError::InvalidArg("GB202 boot DMA range overflow"))?;
            for &(previous, _, _) in &regions[..i] {
                if previous.address < end && region.address < previous.address + previous.capacity {
                    return Err(NvError::InvalidArg("overlapping GB202 boot DMA regions"));
                }
            }
        }
        Ok(())
    }
}

impl ColdBoot {
    fn protected_heap(&self, image_bytes: u64, loader_bytes: u64) -> Result<u64, NvError> {
        let gib = self.framebuffer_bytes.div_ceil(1024 * MIB);
        let allowance = (gib * 96 * 1024).next_multiple_of(MIB);
        let heap = (22 + 14 + 96) * MIB + allowance;
        let minimum_distance = UNPROTECTED_HEAP + u64::from(PMU);
        let required = [minimum_distance, u64::from(FRTS), self.vga_workspace_size, heap, image_bytes, loader_bytes];
        if !(resources::VGA_MIN..=resources::VGA_MAX).contains(&self.vga_workspace_size)
            || self.frts_distance < minimum_distance || self.frts_distance > self.framebuffer_bytes
            || required.into_iter().try_fold(self.framebuffer_bytes, u64::checked_sub).is_none()
        {
            return Err(NvError::InvalidArg("GB202 framebuffer cannot accommodate boot reservations or FRTS distance"));
        }
        Ok(heap)
    }

    pub(crate) fn validate_images(rm: &GspFirmware<'_>, loader: &Bootloader<'_>, fmc: &Fmc<'_>) -> Result<(), NvError> {
        if rm.abi != ABI_PROFILE_R570_144.kind
            || rm.image.len() != 63_541_248 || rm.signature.len() != 4096
            || loader.image.len() != 200_704 || loader.manifest.len() != 2560 || loader.monitor_data.len() != 43008
            || loader.monitor_code.len() != 153600 || loader.tail.len() != 1536
            || fmc.image.len() != 199_240 || fmc.hash.len() != 48 || fmc.public_key.len() != 97 || fmc.signature.len() != 96
        {
            return Err(NvError::FirmwareBad("unexpected GB202 570.144 boot image geometry"));
        }
        Ok(())
    }

    /// The caller supplies parsed, trusted release files and mappings for the
    /// inner images. The RM image itself is scattered behind the radix root.
    pub fn serialize(&self, dma: &BootDma, rm: &GspFirmware<'_>, loader: &Bootloader<'_>, fmc: &Fmc<'_>) -> Result<BootRecords, NvError> {
        Self::validate_images(rm, loader, fmc)?;
        dma.validate(loader.image.len(), rm.signature.len(), fmc.image.len())?;
        let image_bytes = rm.image.len() as u64;
        let loader_bytes = loader.image.len() as u64;
        let heap = self.protected_heap(image_bytes, loader_bytes)?;
        let data_offset = loader.manifest.len() as u64;
        let code_offset = data_offset + loader.monitor_data.len() as u64;

        // Revision 1 cold, non-partitioned layout. Placement, boot count, VF
        // count and the firmware-owned verification field all start at zero.
        let mut wpr = [0; WPR_BYTES];
        for (offset, value) in [
            (0, GSP_FW_WPR_META_MAGIC), (8, 1),
            (16, dma.radix_root.address), (24, image_bytes),
            (32, dma.bootloader.address), (40, loader_bytes),
            (48, code_offset), (56, data_offset), (64, 0),
            (72, dma.rm_signature.address), (80, rm.signature.len() as u64),
            (104, UNPROTECTED_HEAP), (128, heap), (160, u64::from(FRTS)),
            (176, self.framebuffer_bytes), (192, self.vga_workspace_size),
        ] {
            wpr[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        wpr[241] = self.wpr_flags;
        wpr[244..248].copy_from_slice(&PMU.to_le_bytes());

        // Implicit placement leaves explicit WPR and SPDM arguments unused.
        let mut fmc_args = [0; FMC_ARGS_BYTES];
        fmc_args[..4].copy_from_slice(&self.init_flags.to_le_bytes());
        fmc_args[8..12].copy_from_slice(&(dma.wpr.memory as u32).to_le_bytes());
        fmc_args[12..16].copy_from_slice(&(WPR_BYTES as u32).to_le_bytes());
        fmc_args[16..24].copy_from_slice(&dma.wpr.address.to_le_bytes());
        fmc_args[36] = 1;
        fmc_args[40..44].copy_from_slice(&(dma.libos.memory as u32).to_le_bytes());
        fmc_args[48..56].copy_from_slice(&dma.libos.address.to_le_bytes());

        // The COT body is packed. The key and signature occupy separate
        // 384-byte fields with zero padding, in their original byte order.
        let mut cot_request = [0; COT_REQUEST_BYTES];
        cot_request[..4].copy_from_slice(&SINGLE_PACKET.to_le_bytes());
        cot_request[4..8].copy_from_slice(&COT_REQUEST_HEADER.to_le_bytes());
        let body = &mut cot_request[8..];
        body[..2].copy_from_slice(&2u16.to_le_bytes());
        body[2..4].copy_from_slice(&(COT_BODY_BYTES as u16).to_le_bytes());
        body[4..12].copy_from_slice(&dma.fmc_image.address.to_le_bytes());
        body[24..32].copy_from_slice(&self.frts_distance.to_le_bytes());
        body[32..36].copy_from_slice(&FRTS.to_le_bytes());
        body[36..84].copy_from_slice(fmc.hash);
        body[84..181].copy_from_slice(fmc.public_key);
        body[468..564].copy_from_slice(fmc.signature);
        body[852..860].copy_from_slice(&dma.fmc_args.address.to_le_bytes());
        Ok(BootRecords { wpr, fmc_args, cot_request })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gsp_rpc::{le32, le64};

    #[test]
    fn denied_legacy_range_requires_matching_high_pri_capacity() {
        let tx = fsp::tests::Channel::cold();
        tx.samples(NV_USABLE_FB_SIZE_IN_MB, [32_607]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, [0xbadf_5040]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [32_607 << 4]);
        let probe = || Gb202PreCotProbe::observe(&tx, None);
        assert_eq!(probe().unwrap().fb_bytes, 0x7_f5f0_0000);
        for bad in [0, 0xbadf_5040, 32_608 << 4] {
            tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [bad]);
            assert!(probe().is_err(), "high PRI range {bad:#x}");
        }
        tx.samples(NV_USABLE_FB_SIZE_IN_MB, [96 << 10]);
        tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [96 << 14]);
        assert_eq!(probe().unwrap().fb_bytes, 96 << 30);
        assert!(tx.writes.lock().unwrap().is_empty());
        assert!(tx.pci_writes.lock().unwrap().is_empty());
    }

    #[test]
    fn the_boot_firmware_progress_checkpoint_only_reads() {
        thread_local!(static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });
        let tx = fsp::tests::Channel::cold();
        for (off, value) in GFW_BOOT_PROGRESS_WORDS.into_iter().zip([0x11, 0xFF, 0, 0xbadf_5040]) {
            tx.samples(off, [value]);
        }
        // Without a log there is no read: the mock refuses one it was not given.
        log_gfw_boot_progress("pre-cot", &fsp::tests::Channel::cold(), None);
        log_gfw_boot_progress("pre-cot", &tx, Some(|line| LOG.with(|log| log.borrow_mut().push(line.to_owned()))));
        assert_eq!(LOG.with(|log| log.take()), ["GB202 boot firmware progress pre-cot: 0x00118230 = 0x00000011 0x000000ff 0x00000000 0xbadf5040"]);
        assert!(tx.writes.lock().unwrap().is_empty());
        assert!(tx.pci_writes.lock().unwrap().is_empty());
    }

    const BOOT: ColdBoot = ColdBoot {
        framebuffer_bytes: 32 << 30,
        frts_distance: 0x1c00000,
        vga_workspace_size: resources::VGA_MIN,
        wpr_flags: 0x42,
        init_flags: 0x12345678,
    };

    fn mappings() -> BootDma {
        let region = |offset: u64, capacity| DmaRegion { address: 0x1_0000_0000 + offset, capacity, memory: SystemMemory::Coherent };
        BootDma {
            radix_root: region(0, 4096),
            bootloader: region(0x1000, 200704),
            rm_signature: region(0x32000, 4096),
            wpr: region(0x33000, 4096),
            libos: DmaRegion { memory: SystemMemory::Noncoherent, ..region(0x34000, 4096) },
            fmc_image: region(0x35000, 200704),
            fmc_args: region(0x66000, 4096),
        }
    }

    #[test]
    fn cold_records_keep_full_addresses_and_exact_payload_sizes() {
        let dma = mappings();
        let image = vec![0u8; 63_541_248];
        let rm = GspFirmware {
            image: &image,
            signature: &image[..4096],
            version_str: Some("570.144"),
            abi: FirmwareAbiKind::SignedRelease { major: 570, minor: 144, patch: 0 },
        };
        let loader = Bootloader {
            image: &image[..200704],
            manifest: &image[..2560],
            monitor_data: &image[2560..45568],
            monitor_code: &image[45568..199168],
            tail: &image[199168..200704],
        };
        let auth: [u8; 241] = core::array::from_fn(|i| (i + 1) as u8);
        let mut fmc = Fmc {
            hash: &auth[..48],
            public_key: &auth[48..145],
            signature: &auth[145..],
            image: &image[..199240],
        };
        let BootRecords { wpr, fmc_args: args, cot_request: packet } = BOOT.serialize(&dma, &rm, &loader, &fmc).unwrap();
        let words: [u64; 32] = core::array::from_fn(|i| le64(&wpr, i * 8));
        assert_eq!(words, [
            0xdc3aae21371a60b3, 1, dma.radix_root.address, 63541248, dma.bootloader.address, 200704,
            45568, 2560, 0, dma.rm_signature.address, 4096, 0, 0, 0x220000, 0, 0, 135 * MIB,
            0, 0, 0, 0x100000, 0, 32 << 30, 0, 0x20000, 0, 0, 0, 0, 0, 0x01820000_00004200, 0,
        ]);
        assert_eq!(le64(&args, 0), 0x12345678);
        assert_eq!((le32(&args, 8), le32(&args, 12), le64(&args, 16)), (1, 256, dma.wpr.address));
        assert_eq!(&args[24..36], &[0; 12]);
        assert_eq!((le32(&args, 36), le64(&args, 40), le64(&args, 48)), (1, 2, dma.libos.address));
        assert_eq!(&args[56..], &[0; 24]);

        assert_eq!((packet.len(), le32(&packet, 0), le32(&packet, 4)), (868, 0xc0000000, 0x1410de7e));
        assert_eq!((le32(&packet, 8), le64(&packet, 12)), ((860 << 16) | 2, dma.fmc_image.address));
        assert_eq!(&packet[20..32], &[0; 12]);
        assert_eq!((le64(&packet, 32), le32(&packet, 40)), (0x1c00000, 0x100000));
        assert_eq!(&packet[44..92], fmc.hash);
        assert_eq!(&packet[92..189], fmc.public_key);
        assert_eq!(&packet[189..476], &[0; 287]);
        assert_eq!(&packet[476..572], fmc.signature);
        assert_eq!(&packet[572..860], &[0; 288]);
        assert_eq!(le64(&packet, 860), dma.fmc_args.address);

        let large = ColdBoot { vga_workspace_size: resources::VGA_MAX, ..BOOT };
        assert_eq!(le64(&large.serialize(&dma, &rm, &loader, &fmc).unwrap().wpr, 192), 0x100000);
        for vga_workspace_size in [resources::VGA_MIN - 1, resources::VGA_MAX + 1] {
            assert!(ColdBoot { vga_workspace_size, ..BOOT }.serialize(&dma, &rm, &loader, &fmc).is_err());
        }

        fmc.public_key = &auth[..96];
        assert!(BOOT.serialize(&dma, &rm, &loader, &fmc).is_err());
    }

    #[test]
    fn reject_invalid_dma_geometry_and_mapping_targets() {
        let valid = mappings();
        let check = |dma: BootDma| dma.validate(200704, 4096, 199240);
        assert!(check(valid).is_ok());
        let mut bad = valid;
        bad.fmc_args.address = u64::MAX - 4095;
        assert!(check(bad).is_err());
        bad = valid;
        bad.wpr.address = valid.rm_signature.address + 8;
        assert!(check(bad).is_err());
        bad = valid;
        bad.radix_root.address += 8;
        assert!(check(bad).is_err());
        bad = valid;
        bad.fmc_image.capacity = 199239;
        assert!(check(bad).is_err());
        bad = valid;
        bad.libos.memory = SystemMemory::Coherent;
        assert!(check(bad).is_err());
    }

    #[test]
    fn framebuffer_rounding_and_reservation_limits() {
        let heap = |framebuffer_bytes, frts_distance| {
            ColdBoot { framebuffer_bytes, frts_distance, ..BOOT }.protected_heap(63541248, 200704)
        };
        assert_eq!(heap(10 << 30, BOOT.frts_distance), Ok(133 * MIB));
        assert_eq!(heap((10 << 30) + 1, BOOT.frts_distance), Ok(134 * MIB));
        assert!(heap(128 * MIB, BOOT.frts_distance).is_err());
        assert!(heap(32 << 30, 0x1a3ffff).is_err());
        assert!(heap(32 << 30, u64::MAX).is_err());
        assert!(BOOT.protected_heap(u64::MAX, 1).is_err());
    }
}
