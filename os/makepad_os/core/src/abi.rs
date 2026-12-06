//! Boot ABI: the address-space map, `BootInfo`, the A/B boot slot record and the crash-log ring.
//!
//! One definition is shared by every loader (the UEFI loader, the KVM VMM, the in-kernel kexec)
//! and by the kernel they start.

use crate::hal::HalError;
use crate::ota::OtaPatchMeta;
/// The version 5 entries' records, here too so a user of the table needs one import.
pub use crate::rt::{CpuTopoEntry, RtThreadConfig};
pub use crate::pci::{PciAddr, PciBar, PciDeviceDesc, DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC};
pub use crate::virtio::{VirtioInputEvent, EV_ABS, EV_KEY, EV_REL, EV_SYN};

pub const BOOT_INFO_MAGIC: u64 = 0x4D41_4B45_5041_4431; // "MAKEPAD1"
pub const BOOT_INFO_VERSION: u32 = 4;
pub const MAX_MEM_REGIONS: usize = 256;
pub const MAX_BOOT_RESERVED: usize = 8;
pub const MAX_VIRTIO_MMIO: usize = 4;

// Lower canonical half (48-bit)
pub const VA_NULL_GUARD_END: u64 = 0x0000_0000_0010_0000; // 1 MiB unmapped
pub const VA_JIT_HOST_BASE: u64 = 0x0000_0000_4000_0000; // 1 GiB..2 GiB: the resident JIT host image (code-model=small)
pub const VA_JIT_HOST_END: u64 = 0x0000_0000_8000_0000;
pub const VA_JIT_RX_BASE: u64 = 0x0000_0100_0000_0000; // 1 TiB: Relax JIT units (RX + data)
pub const VA_JIT_RW_BASE: u64 = 0x0000_0200_0000_0000; // 1 TiB: W^X write alias (RX + WX_ALIAS_DELTA)
pub const WX_ALIAS_DELTA: u64 = 0x0000_0100_0000_0000; // exactly 1 TiB
pub const VA_RT_CODE_RX_BASE: u64 = 0x0000_01FC_0000_0000; // 16 GiB non-retired Hard-RTOS code slab (RX)
pub const VA_RT_CODE_RW_BASE: u64 = VA_RT_CODE_RX_BASE + WX_ALIAS_DELTA;
pub const VA_SFI_BASE: u64 = 0x0000_0400_0000_0000; // 4 TiB: SFI 4 GiB arenas (8 GiB stride)
pub const VA_DOM_STATIC_BASE: u64 = 0x0000_0800_0000_0000; // 4 TiB: domain 256 MiB static blocks
pub const VA_STACK_BASE: u64 = 0x0000_1000_0000_0000; // 16 TiB: thread stacks (64 KiB guards)
pub const VA_HEAP_BASE: u64 = 0x0000_2000_0000_0000; // 32 TiB: kernel/compiler heap

// Upper canonical half (48-bit)
pub const VA_HHDM_BASE: u64 = 0xFFFF_8000_0000_0000; // 16 TiB: direct physical RAM (WB)
pub const VA_DMA_BASE: u64 = 0xFFFF_9000_0000_0000; // 16 TiB: coherent DMA pool
pub const VA_MMIO_BASE: u64 = 0xFFFF_A000_0000_0000; // 16 TiB: PCIe ECAM / MMIO / BAR0 (UC)
pub const VA_WC_BASE: u64 = 0xFFFF_B000_0000_0000; // 32 TiB: write-combining (GOP FB + BAR1)
pub const VA_KERNEL_BASE: u64 = 0xFFFF_FFFF_8000_0000; // 2 GiB: static kernel (code-model=kernel)
pub const VA_BSP_STACK_TOP: u64 = 0xFFFF_FFFF_FFE0_0000; // 128 KiB BSP boot stack (64 KiB guard below)
pub const BSP_STACK_SIZE: u64 = 128 << 10;

// Relax JIT unit geometry (libs/relax/compiler/src/jit/unit.rs)
pub const RELAX_UNIT_DATA_SIZE: usize = 768 << 20;
pub const RELAX_UNIT_RW_SIZE: usize = 256 << 20;
pub const RELAX_UNIT_STRIDE: u64 = 4 << 30;

// Fixed low-memory layout every loader reserves (never handed to the frame allocator).
pub const PHYS_AP_TRAMPOLINE: u64 = 0x8000;
pub const PHYS_AP_MAILBOX: u64 = 0x8F00;
pub const PHYS_KEXEC_TRAMPOLINE: u64 = 0x9000;
pub const PHYS_AP_PARK_STUB: u64 = 0x9100;
pub const PHYS_LOW_RESERVED_END: u64 = 0xA000;

// Fixed VirtIO-MMIO v2 slots of the test hypervisor, in the hole below its framebuffer. A
// loader names the ones that exist in `BootInfo::virtio_mmio`; the kernel reads only that.
pub const VIRTIO_MMIO_BLK_PHYS: u64 = 0xD000_0000; // GSI 5, device id 2
pub const VIRTIO_MMIO_NET_PHYS: u64 = 0xD000_1000; // GSI 6, device id 1
pub const VIRTIO_MMIO_INPUT_PHYS: u64 = 0xD000_2000; // GSI 7, device id 18
pub const VIRTIO_MMIO_SLOT_LEN: u64 = 0x1000;
pub const VIRTIO_BLK_GSI: u32 = 5;
pub const VIRTIO_NET_GSI: u32 = 6;
pub const VIRTIO_INPUT_GSI: u32 = 7;
pub const VIRTIO_ID_NET: u32 = 1;
pub const VIRTIO_ID_BLK: u32 = 2;
pub const VIRTIO_ID_INPUT: u32 = 18;

// Wire and disk magics. One family, fixed before any disk or tool depends on them.
pub const OTA_MAGIC: [u8; 4] = *b"MKPO";
pub const OTA_ACK_MAGIC: [u8; 4] = *b"MKPA";
pub const OTA_CHUNK_MAGIC: [u8; 4] = *b"MKPU";
pub const PSTORE_MAGIC: [u8; 4] = *b"MKPP";
pub const ACPI_CREATOR_ID: [u8; 4] = *b"MKPK";
pub const BOOT_SLOT_MAGIC: u64 = 0x4D4B_5043_4647_3031; // "MKPCFG01"
pub const SLAB_MAGIC: u64 = 0x4D4B_5053_4C41_4231; // "MKPSLAB1"
pub const STORE_MAGIC: [u8; 8] = *b"MKPSTR01";

// The safe-mode responder's network identity on the test hypervisor's bridge.
pub const NET_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
pub const NET_HOST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
pub const NET_GUEST_IP: [u8; 4] = [10, 0, 2, 15];
pub const NET_HOST_IP: [u8; 4] = [10, 0, 2, 2];
pub const NET_SAFE_UDP_PORT: u16 = 9000;

pub const BOOT_FLAG_KEXEC: u32 = 1 << 0;
pub const BOOT_FLAG_AB_CONFIG: u32 = 1 << 1;
pub const BOOT_FLAG_TRIAL_BOOT: u32 = 1 << 2;
pub const BOOT_FLAG_ROLLED_BACK: u32 = 1 << 3;
pub const BOOT_FLAG_KVM: u32 = 1 << 4;
/// The loader could not reserve the low pages `[PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END)`:
/// the kernel starts no application processor and refuses a kexec.
pub const BOOT_FLAG_NO_LOW_PAGES: u32 = 1 << 5;
/// SMT is off for the whole machine (`SmtPolicy::DisableGlobal`, `smt=off`): the kernel starts
/// one logical CPU per physical core and reports the others as `CpuRuntimeState::DisabledSmt`.
pub const BOOT_FLAG_DISABLE_SMT: u32 = 1 << 6;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootArch {
    X86_64 = 1,
    Aarch64 = 2,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Unknown = 0,
    Rgbx8888 = 1,
    Bgrx8888 = 2,
}

impl PixelFormat {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Rgbx8888,
            2 => Self::Bgrx8888,
            _ => Self::Unknown,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FramebufferInfo {
    pub present: u32,
    pub format: u32, // PixelFormat as u32
    pub phys_base: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub stride_pixels: u32, // pixels per scanline (>= width)
    pub bpp: u32,           // 32
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysMemKind {
    Usable = 1,
    Reserved = 2,
    AcpiReclaimable = 3,
    AcpiNvs = 4,
    Mmio = 5,
    BootloaderReclaimable = 6,
    KernelAndModules = 7,
    Framebuffer = 8,
    /// `BootInfo`, the memory map array, the crash-log ring and other boot metadata. Only
    /// `Usable` is ever seeded into the frame allocator, so this survives every kexec.
    BootData = 9,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysMemRegion {
    pub base: u64,
    pub len: u64,
    pub kind: u32, // PhysMemKind as u32
    pub _pad: u32,
}

impl PhysMemRegion {
    pub const fn new(base: u64, len: u64, kind: PhysMemKind) -> Self {
        Self { base, len, kind: kind as u32, _pad: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysSpan {
    pub base: u64,
    pub len: u64,
}

impl PhysSpan {
    pub const EMPTY: Self = Self { base: 0, len: 0 };
    pub const fn new(base: u64, len: u64) -> Self {
        Self { base, len }
    }
    pub const fn end(&self) -> u64 {
        self.base + self.len
    }
}

/// One VirtIO-MMIO device the loader found (or, under the test hypervisor, placed).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtioMmioDesc {
    pub phys_base: u64, // 0 = absent
    pub gsi: u32,
    pub device_id: u32, // VIRTIO_ID_*
}

impl VirtioMmioDesc {
    pub const ABSENT: Self = Self { phys_base: 0, gsi: 0, device_id: 0 };
}

/// The machine's IPv4 identity as the operator wrote it in `\makepados.net` on the boot volume
/// (`ip=192.0.2.10/24 gw=192.0.2.1`). Absent (`present == 0`), the kernel answers on
/// `NET_GUEST_IP`, the test hypervisor's address.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetBootCfg {
    pub ip: [u8; 4],
    /// `0.0.0.0`: none was given, and only the local network is reached.
    pub gateway: [u8; 4],
    pub prefix: u8,
    pub present: u8,
    pub _pad: [u8; 6],
}
const _: () = assert!(core::mem::size_of::<NetBootCfg>() == 16);

impl NetBootCfg {
    pub const ABSENT: Self = Self { ip: [0; 4], gateway: [0; 4], prefix: 0, present: 0, _pad: [0; 6] };
    /// The longest file the loader hands to `parse`.
    pub const MAX_FILE_LEN: usize = 256;

    /// `a.b.c.d`: four decimal numbers of one to three digits, each at most 255.
    fn parse_ipv4(text: &[u8]) -> Option<[u8; 4]> {
        let mut out = [0u8; 4];
        let mut parts = text.split(|&b| b == b'.');
        for octet in &mut out {
            let part = parts.next()?;
            if part.is_empty() || part.len() > 3 || !part.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let value = part.iter().fold(0u32, |v, &b| v * 10 + u32::from(b - b'0'));
            *octet = u8::try_from(value).ok()?;
        }
        parts.next().is_none().then_some(out)
    }

    /// Parses the file: `ip=<address>/<prefix>` and optionally `gw=<address>`, separated by
    /// blanks or line ends, each at most once. `None` for anything else: an unknown word, a
    /// prefix outside 8..=30, an address that is no host address of its network (the network
    /// or broadcast address, loopback, multicast, `0.x`), or a gateway that is the host itself
    /// or lies outside the host's network. A file that is refused changes nothing: the kernel
    /// keeps its default address.
    pub fn parse(text: &[u8]) -> Option<Self> {
        if text.len() > Self::MAX_FILE_LEN {
            return None;
        }
        let (mut ip, mut gateway) = (None, None);
        for word in text.split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty()) {
            if let Some(value) = word.strip_prefix(b"ip=") {
                let slash = value.iter().position(|&b| b == b'/')?;
                let digits = &value[slash + 1..];
                if ip.is_some() || digits.is_empty() || digits.len() > 2 || !digits.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                let prefix = digits.iter().fold(0u8, |v, &b| v * 10 + (b - b'0'));
                ip = Some((Self::parse_ipv4(&value[..slash])?, prefix));
            } else if let Some(value) = word.strip_prefix(b"gw=") {
                if gateway.is_some() {
                    return None;
                }
                gateway = Some(Self::parse_ipv4(value)?);
            } else {
                return None;
            }
        }
        let (ip, prefix) = ip?;
        if !(8..=30).contains(&prefix) {
            return None;
        }
        let mask = u32::MAX << (32 - u32::from(prefix));
        let host = u32::from_be_bytes(ip);
        let is_host = |addr: u32| addr & !mask != 0 && addr & !mask != !mask;
        if !is_host(host) || ip[0] == 0 || ip[0] == 127 || ip[0] >= 224 {
            return None;
        }
        if let Some(gw) = gateway {
            let gw = u32::from_be_bytes(gw);
            if gw == host || gw & mask != host & mask || !is_host(gw) {
                return None;
            }
        }
        Some(Self { ip, gateway: gateway.unwrap_or([0; 4]), prefix, present: 1, _pad: [0; 6] })
    }
}

/// UTC seconds since 1970 of a calendar date and time of day (the proleptic Gregorian
/// calendar; a firmware clock's fields). `None` for a field out of range or a year before 1970.
pub fn unix_secs_from_utc(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<u64> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if year < 1970 || day == 0 || day > days_in_month || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    // Days from 1970-01-01, counting years from March so the leap day is the last of its year.
    let y = u64::from(year) - u64::from(month <= 2);
    let era_year = y % 400;
    let month_from_march = (u64::from(month) + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + u64::from(day) - 1;
    let day_of_era = era_year * 365 + era_year / 4 - era_year / 100 + day_of_year;
    let days = (y / 400) * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second))
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootInfo {
    pub magic: u64,   // BOOT_INFO_MAGIC
    pub version: u32, // BOOT_INFO_VERSION
    pub arch: u32,    // BootArch as u32
    pub page_size: u32, // 4096 or 16384
    pub _pad0: u32,
    pub hhdm_offset: u64,  // VA_HHDM_BASE
    pub pml4_phys: u64,    // root page-table physical address (< 4 GiB on x86_64)
    pub mem_map_phys: u64, // physical address of [PhysMemRegion; mem_map_len]
    pub mem_map_len: u32,
    pub _pad1: u32,
    pub acpi_rsdp_phys: u64, // 0 if absent
    pub dtb_phys: u64,       // 0 if absent
    pub dtb_len: u64,        // 0 if unknown
    pub fb: FramebufferInfo,
    pub initrd_phys: u64, // 0 in Slice 0
    pub initrd_len: u64,
    pub kernel_elf_phys: u64, // raw ELF copy, kept for symbol_at(pc)
    pub kernel_elf_len: u64,
    pub kernel_phys_base: u64, // lowest loaded PT_LOAD physical page
    pub kernel_phys_end: u64,  // end of the highest loaded PT_LOAD physical page
    pub kernel_virt_base: u64, // VA_KERNEL_BASE
    pub boot_epoch: u64,       // 0 on a cold boot, +1 per kexec
    pub boot_flags: u32,       // BOOT_FLAG_*
    pub boot_slot: u32,        // SLOT_A / SLOT_B
    pub boot_info_phys: u64,   // physical address of this BootInfo
    /// The running epoch's page-table pool, BSP stack and PT_LOAD spans. The kernel keeps these
    /// out of its frame allocator; a kexec rewrites them, which hands the old epoch's frames back.
    pub boot_reserved: [PhysSpan; MAX_BOOT_RESERVED],
    pub pstore_phys: u64, // crash-log ring (inside BootData), 0 if absent
    pub pstore_len: u32,
    pub _pad2: u32,
    // Version 2: appended, never reordered.
    pub virtio_mmio: [VirtioMmioDesc; MAX_VIRTIO_MMIO],
    // Version 3: appended, never reordered.
    /// UTC seconds since 1970 at the moment the kernel was entered, as the loader read them
    /// from its clock. 0: the loader has no clock, and the kernel falls back to a fixed date.
    pub boot_wall_secs: u64,
    // Version 4: appended, never reordered.
    /// The network identity from the boot volume's `\makepados.net`, if the operator wrote one.
    pub net: NetBootCfg,
}
const _: () = assert!(core::mem::offset_of!(BootInfo, pstore_phys) == 328);
const _: () = assert!(core::mem::offset_of!(BootInfo, virtio_mmio) == 344);
const _: () = assert!(core::mem::offset_of!(BootInfo, boot_wall_secs) == 344 + 16 * MAX_VIRTIO_MMIO);
const _: () = assert!(core::mem::offset_of!(BootInfo, net) == 344 + 16 * MAX_VIRTIO_MMIO + 8);
const _: () = assert!(core::mem::size_of::<BootInfo>() == 344 + 16 * MAX_VIRTIO_MMIO + 8 + 16);

impl BootInfo {
    pub const fn zeroed() -> Self {
        Self {
            magic: 0,
            version: 0,
            arch: 0,
            page_size: 0,
            _pad0: 0,
            hhdm_offset: 0,
            pml4_phys: 0,
            mem_map_phys: 0,
            mem_map_len: 0,
            _pad1: 0,
            acpi_rsdp_phys: 0,
            dtb_phys: 0,
            dtb_len: 0,
            fb: FramebufferInfo {
                present: 0,
                format: 0,
                phys_base: 0,
                size: 0,
                width: 0,
                height: 0,
                stride_pixels: 0,
                bpp: 0,
            },
            initrd_phys: 0,
            initrd_len: 0,
            kernel_elf_phys: 0,
            kernel_elf_len: 0,
            kernel_phys_base: 0,
            kernel_phys_end: 0,
            kernel_virt_base: 0,
            boot_epoch: 0,
            boot_flags: 0,
            boot_slot: 0,
            boot_info_phys: 0,
            boot_reserved: [PhysSpan::EMPTY; MAX_BOOT_RESERVED],
            pstore_phys: 0,
            pstore_len: 0,
            _pad2: 0,
            virtio_mmio: [VirtioMmioDesc::ABSENT; MAX_VIRTIO_MMIO],
            boot_wall_secs: 0,
            net: NetBootCfg::ABSENT,
        }
    }

    /// The loader's VirtIO-MMIO device of this kind, if it named one.
    pub fn virtio_device(&self, device_id: u32) -> Option<VirtioMmioDesc> {
        self.virtio_mmio.iter().copied().find(|d| d.phys_base != 0 && d.device_id == device_id)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.magic != BOOT_INFO_MAGIC {
            return Err("BootInfo: bad magic");
        }
        if self.version != BOOT_INFO_VERSION {
            return Err("BootInfo: unsupported version");
        }
        if self.arch != BootArch::X86_64 as u32 && self.arch != BootArch::Aarch64 as u32 {
            return Err("BootInfo: unknown arch");
        }
        if self.page_size != 4096 && self.page_size != 16384 {
            return Err("BootInfo: unsupported page size");
        }
        if self.hhdm_offset != VA_HHDM_BASE {
            return Err("BootInfo: wrong HHDM offset");
        }
        if self.mem_map_len as usize > MAX_MEM_REGIONS {
            return Err("BootInfo: memory map too long");
        }
        if self.mem_map_len != 0 && self.mem_map_phys == 0 {
            return Err("BootInfo: memory map missing");
        }
        if self.pml4_phys == 0 || self.pml4_phys % u64::from(self.page_size) != 0 {
            return Err("BootInfo: bad root page table");
        }
        if self.kernel_virt_base != VA_KERNEL_BASE {
            return Err("BootInfo: wrong kernel base");
        }
        if self.kernel_phys_end < self.kernel_phys_base {
            return Err("BootInfo: bad kernel span");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB8_8320)
// ---------------------------------------------------------------------------------------------

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in bytes {
        c = CRC32_TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------------------------------------
// A/B boot slots with automatic rollback
// ---------------------------------------------------------------------------------------------

pub const BOOT_SLOT_VERSION: u32 = 1;
pub const SLOT_A: u8 = 0; // \makepados_a.elf
pub const SLOT_B: u8 = 1; // \makepados_b.elf
pub const SLOT_FLAG_LAST_ROLLED_BACK: u8 = 1 << 0;
pub const SLOT_FLAG_CONFIRMED: u8 = 1 << 1;

/// The 64-byte `\makepados.cfg` record. The loader runs `select_boot_slot` and writes the record
/// back *before* it starts the kernel, so a kernel that dies at its first instruction still
/// burns a trial and the slot rolls back by itself.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootSlotConfig {
    pub magic: u64,              // 0..8   BOOT_SLOT_MAGIC
    pub version: u32,            // 8..12  1
    pub active_slot: u8,         // 12     0=A, 1=B
    pub pending_slot: u8,        // 13     0=A, 1=B
    pub pending_tries: u8,       // 14     remaining trial boots
    pub flags: u8,               // 15     SLOT_FLAG_*
    pub boot_epoch: u64,         // 16..24 on-disk slot-selection counter (not BootInfo::boot_epoch, the kexec count)
    pub slot_a_digest: [u8; 16], // 24..40 SHA-256[0..16] of slot A (0 if unset)
    pub slot_b_digest: [u8; 16], // 40..56 SHA-256[0..16] of slot B (0 if unset)
    pub _reserved: u32,          // 56..60 0
    pub crc32: u32,              // 60..64 IEEE CRC-32 over bytes [0..60]
}
const _: () = assert!(core::mem::size_of::<BootSlotConfig>() == 64);

impl BootSlotConfig {
    pub const SIZE: usize = 64;

    pub fn new_default() -> Self {
        let mut cfg = Self {
            magic: BOOT_SLOT_MAGIC,
            version: BOOT_SLOT_VERSION,
            active_slot: SLOT_A,
            pending_slot: SLOT_A,
            pending_tries: 0,
            flags: 0,
            boot_epoch: 0,
            slot_a_digest: [0; 16],
            slot_b_digest: [0; 16],
            _reserved: 0,
            crc32: 0,
        };
        cfg.crc32 = cfg.compute_crc32();
        cfg
    }

    pub fn to_bytes(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[0..8].copy_from_slice(&self.magic.to_le_bytes());
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12] = self.active_slot;
        out[13] = self.pending_slot;
        out[14] = self.pending_tries;
        out[15] = self.flags;
        out[16..24].copy_from_slice(&self.boot_epoch.to_le_bytes());
        out[24..40].copy_from_slice(&self.slot_a_digest);
        out[40..56].copy_from_slice(&self.slot_b_digest);
        out[56..60].copy_from_slice(&self._reserved.to_le_bytes());
        out[60..64].copy_from_slice(&self.crc32.to_le_bytes());
        out
    }

    pub fn from_bytes(b: &[u8; 64]) -> Self {
        let mut a = [0u8; 16];
        let mut d = [0u8; 16];
        a.copy_from_slice(&b[24..40]);
        d.copy_from_slice(&b[40..56]);
        Self {
            magic: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            version: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            active_slot: b[12],
            pending_slot: b[13],
            pending_tries: b[14],
            flags: b[15],
            boot_epoch: u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            slot_a_digest: a,
            slot_b_digest: d,
            _reserved: u32::from_le_bytes([b[56], b[57], b[58], b[59]]),
            crc32: u32::from_le_bytes([b[60], b[61], b[62], b[63]]),
        }
    }

    pub fn compute_crc32(&self) -> u32 {
        crc32_ieee(&self.to_bytes()[..60])
    }

    pub fn validate(&self) -> Result<(), HalError> {
        if self.magic != BOOT_SLOT_MAGIC
            || self.version != BOOT_SLOT_VERSION
            || self.active_slot > SLOT_B
            || self.pending_slot > SLOT_B
            || self.crc32 != self.compute_crc32()
        {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }

    /// Run by the loader before it loads a kernel. Returns the slot to boot and whether the
    /// record changed and must be flushed to disk first.
    pub fn select_boot_slot(&mut self) -> (u8, bool) {
        if self.pending_tries > 0 {
            self.pending_tries -= 1;
            self.boot_epoch += 1;
            self.flags &= !(SLOT_FLAG_CONFIRMED | SLOT_FLAG_LAST_ROLLED_BACK);
            self.crc32 = self.compute_crc32();
            (self.pending_slot, true)
        } else if self.pending_slot != self.active_slot {
            // Every trial was spent and nobody confirmed the candidate: roll back.
            self.pending_slot = self.active_slot;
            self.flags |= SLOT_FLAG_LAST_ROLLED_BACK;
            self.flags &= !SLOT_FLAG_CONFIRMED;
            self.boot_epoch += 1;
            self.crc32 = self.compute_crc32();
            (self.active_slot, true)
        } else {
            (self.active_slot, false)
        }
    }

    pub fn stage_pending_slot(&mut self, next_slot: u8, tries: u8, digest16: [u8; 16]) -> Result<(), HalError> {
        if next_slot > SLOT_B || tries == 0 {
            return Err(HalError::InvalidArg);
        }
        if next_slot == SLOT_A {
            self.slot_a_digest = digest16;
        } else {
            self.slot_b_digest = digest16;
        }
        self.pending_slot = next_slot;
        self.pending_tries = tries;
        self.flags &= !(SLOT_FLAG_CONFIRMED | SLOT_FLAG_LAST_ROLLED_BACK);
        self.crc32 = self.compute_crc32();
        Ok(())
    }

    /// Promotes the booted slot. Never called on early boot: it is reserved for an authenticated
    /// `PushKind::CommitSlot`, so a kernel with a broken network stack cannot bless itself.
    /// Returns whether the record changed.
    pub fn confirm_boot_healthy(&mut self, booted_slot: u8) -> bool {
        if booted_slot > SLOT_B {
            return false;
        }
        let before = *self;
        self.active_slot = booted_slot;
        self.pending_slot = booted_slot;
        self.pending_tries = 0;
        self.flags |= SLOT_FLAG_CONFIRMED;
        self.flags &= !SLOT_FLAG_LAST_ROLLED_BACK;
        self.crc32 = self.compute_crc32();
        *self != before
    }
}

// ---------------------------------------------------------------------------------------------
// pstore: the crash-log ring that survives kexec and warm reset
// ---------------------------------------------------------------------------------------------

pub const PSTORE_VERSION: u32 = 1;
pub const PSTORE_LEN: u32 = 64 << 10;
pub const PSTORE_HEADER_LEN: usize = 64;

/// A view of the pstore region. Header (little-endian, 64 bytes):
/// `magic[4] version:u32 write_off:u32 wrapped:u32 records:u32 _pad:u32 baton_epoch:u64
/// baton_free_frames:u64`, then a text ring. The "baton" is what one kernel epoch hands the
/// next across a kexec: its epoch number and its free frame count, so the next epoch can prove
/// it got every frame back.
pub struct Pstore<'a> {
    buf: &'a mut [u8],
}

impl<'a> Pstore<'a> {
    /// Wraps the region, formatting it when it holds no valid header.
    pub fn open(buf: &'a mut [u8]) -> Option<Self> {
        if buf.len() < PSTORE_HEADER_LEN + 64 {
            return None;
        }
        let mut p = Self { buf };
        let cap = p.capacity() as u32;
        if p.buf[0..4] != PSTORE_MAGIC || p.get_u32(4) != PSTORE_VERSION || p.get_u32(8) >= cap {
            p.buf[..PSTORE_HEADER_LEN].fill(0);
            p.buf[0..4].copy_from_slice(&PSTORE_MAGIC);
            p.set_u32(4, PSTORE_VERSION);
        }
        Some(p)
    }

    fn get_u32(&self, off: usize) -> u32 {
        u32::from_le_bytes([self.buf[off], self.buf[off + 1], self.buf[off + 2], self.buf[off + 3]])
    }
    fn set_u32(&mut self, off: usize, v: u32) {
        self.buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn get_u64(&self, off: usize) -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&self.buf[off..off + 8]);
        u64::from_le_bytes(b)
    }
    fn set_u64(&mut self, off: usize, v: u64) {
        self.buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    pub fn capacity(&self) -> usize {
        self.buf.len() - PSTORE_HEADER_LEN
    }
    pub fn write_off(&self) -> usize {
        self.get_u32(8) as usize
    }
    pub fn wrapped(&self) -> bool {
        self.get_u32(12) != 0
    }
    pub fn records(&self) -> u32 {
        self.get_u32(16)
    }

    /// Appends text to the ring, overwriting the oldest bytes once it wraps.
    pub fn append(&mut self, text: &[u8]) {
        let cap = self.capacity();
        let mut off = self.write_off();
        for &b in text {
            self.buf[PSTORE_HEADER_LEN + off] = b;
            off += 1;
            if off == cap {
                off = 0;
                self.set_u32(12, 1);
            }
        }
        self.set_u32(8, off as u32);
    }

    pub fn end_record(&mut self) {
        let n = self.records().wrapping_add(1);
        self.set_u32(16, n);
    }

    pub fn set_baton(&mut self, epoch: u64, free_frames: u64) {
        self.set_u64(24, epoch);
        self.set_u64(32, free_frames);
    }

    /// `(epoch, free_frames)` left by the kernel epoch that kexec'd into this one.
    pub fn baton(&self) -> (u64, u64) {
        (self.get_u64(24), self.get_u64(32))
    }

    /// The ring's text, oldest part first: `(older, newer)`.
    pub fn text(&self) -> (&[u8], &[u8]) {
        let off = self.write_off();
        let data = &self.buf[PSTORE_HEADER_LEN..];
        if self.wrapped() {
            (&data[off..], &data[..off])
        } else {
            (&data[..off], &data[..0])
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The kernel's table for the resident JIT image (`makepad-jit.elf`)
// ---------------------------------------------------------------------------------------------

pub const KERNEL_PAL_MAGIC: u64 = 0x4D4B_5050_414C_3031; // "MKPPAL01"
/// 2: `free_frames` and `ota_patch_wait` follow `rt_core_ipi_count`.
/// 3: `input_poll_events`, `net_mac` and `wall_clock_secs` follow those.
/// 4: nine PCIe / DMA / device-interrupt entries follow `wall_clock_secs` (slots 45..=53).
/// 5: seven Hard-RT thread and CPU topology entries follow `dma_free` (slots 54..=60).
pub const KERNEL_PAL_VERSION: u32 = 5;
/// The wall clock a kernel reports when its loader gave it none: 2026-01-01T00:00:00Z.
pub const WALL_CLOCK_FALLBACK_SECS: u64 = 1_767_225_600;

/// `FaultContext::vector` values the kernel hands to a `PalFaultHandler`.
pub const FAULT_VEC_DIVIDE: u64 = 0;
pub const FAULT_VEC_BREAKPOINT: u64 = 3;
pub const FAULT_VEC_INVALID_OPCODE: u64 = 6;
pub const FAULT_VEC_GENERAL_PROTECTION: u64 = 13;
pub const FAULT_VEC_PAGE_FAULT: u64 = 14;
pub const FAULT_VEC_SIMD: u64 = 19;
/// Not a fault: another thread asked for this one to be interrupted (`thread_kick`).
pub const FAULT_VEC_KICK: u64 = 0xF1;

/// `prot` of `vm_map_anon` / `vm_protect`: the POSIX bit values.
pub const PAL_PROT_READ: u32 = 1;
pub const PAL_PROT_WRITE: u32 = 2;
pub const PAL_PROT_EXEC: u32 = 4;
/// `flags` of `vm_map_anon`: `hint` is the address, and whatever anonymous memory lies there
/// is replaced by fresh pages.
pub const PAL_MAP_FIXED: u32 = 1;
/// `flags` of `vm_map_anon`: `hint` is the address, and the call fails when any of it is taken.
pub const PAL_MAP_FIXED_NOREPLACE: u32 = 2;
/// With `PAL_MAP_FIXED`: the range keeps its reservations and their protection and only loses
/// its frames; a page touched again is a fresh zeroed one.
pub const PAL_MAP_DECOMMIT: u32 = 4;

/// Anonymous mappings of the JIT image (`vm_map_anon` without an address) live here.
pub const VA_MMAP_BASE: u64 = VA_HEAP_BASE + (48 << 40);
pub const VA_MMAP_END: u64 = VA_HEAP_BASE + (80 << 40);
/// One SFI arena: 4 GiB at a multiple of this stride, a guard on each side.
pub const SFI_ARENA_SIZE: u64 = 4 << 30;
pub const SFI_ARENA_STRIDE: u64 = 8 << 30;

/// A JIT thread's stack: what `thread_spawn` gives for a size of 0, and the bounds it clamps
/// any other size to. Pages get frames when they are first touched.
pub const JIT_STACK_DEFAULT: usize = 4 << 20;
pub const JIT_STACK_MIN: usize = 256 << 10;
pub const JIT_STACK_MAX: usize = 16 << 20;
/// The stack a JIT thread's fault handler runs on.
pub const JIT_FAULT_STACK: usize = 256 << 10;

/// The thread control block at a JIT thread's thread pointer (`FS_BASE`), above its static TLS
/// (x86-64 TLS variant II). The kernel fills it when the thread is made.
pub const JIT_TCB_SIZE: usize = 256;
pub const JIT_TCB_SELF: usize = 0x00; // the thread pointer itself: `fs:[0]`
pub const JIT_TCB_CANARY: usize = 0x28; // what a stack-protector build reads
pub const JIT_TCB_ERRNO: usize = 0x40; // i32
pub const JIT_TCB_USER: usize = 0x48; // the image's own per-thread pointer, 0 at start
pub const JIT_TCB_TID: usize = 0x50;
pub const JIT_TCB_STACK_LO: usize = 0x58;
pub const JIT_TCB_STACK_HI: usize = 0x60;
/// A Hard-RT thread's TCB (`rt_thread_spawn`): the address of the byte `rt_thread_stop` sets to
/// 1. The thread polls it (`*(fs:[JIT_TCB_RT_STOP] as *const AtomicU8)`); 0 on other threads.
pub const JIT_TCB_RT_STOP: usize = 0x68;

/// What a fault handler of the JIT image is told, and what it may change: `rip`, `rsp`, `rbp`,
/// `rdi` and `rsi` are written back for `PalFaultAction::Resume`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FaultContext {
    pub vector: u64, // FAULT_VEC_*
    pub error_code: u64,
    pub cr2: u64,
    pub rip: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PalFaultAction {
    /// Nobody's fault to handle: the kernel records it and ends the run.
    Die = 0,
    /// Run the faulting instruction again.
    Retry = 1,
    /// Continue at `FaultContext::rip` with `rsp`, `rbp`, `rdi` and `rsi` as the context has them.
    Resume = 2,
    /// Handled; continue where the thread was.
    Ignore = 3,
}

pub type PalFaultHandler = extern "C" fn(ctx: *mut FaultContext) -> PalFaultAction;

/// Everything the resident JIT image gets from the kernel: plain function pointers in the one
/// address space, called like any C function. The image's entry point receives a pointer to
/// the kernel's one instance, which lives as long as the kernel.
#[repr(C)]
pub struct KernelPalTable {
    pub magic: u64,
    pub version: u32,
    pub cpu_count: u32,
    pub page_size: u64,
    pub total_ram_bytes: u64,
    pub jit_eh_frame_hdr_va: u64,
    pub jit_eh_frame_hdr_len: u64,
    pub jit_image_base: u64,
    pub jit_image_len: u64,
    pub fb: FramebufferInfo,
    pub fb_va: u64,
    /// The image's program headers as loaded (`Elf64_Phdr`), for `dl_iterate_phdr`.
    pub jit_phdrs_va: u64,
    pub jit_phdrs_count: u32,
    pub jit_phdrs_entsize: u32,
    pub boot_slot: u32,
    pub boot_flags: u32,
    pub boot_epoch: u64,

    // --- virtual memory and dual-view W^X code ---
    /// Reserves `code_len` bytes of code (read+execute at the returned address, read+write at
    /// `*out_rw_alias`) followed by `rest_len` bytes of read-write data. 0: no room, or
    /// `at_hint` (when not 0) is taken.
    pub wx_reserve_unit: extern "C" fn(at_hint: u64, code_len: usize, rest_len: usize, out_rw_alias: *mut u64) -> u64,
    /// Protection of code's read+execute view (`CodeProt` as u8). 0 or a negative errno.
    pub wx_protect_rx: extern "C" fn(rx_addr: u64, len: usize, prot: u8) -> i32,
    /// Frees a unit's frames; its addresses are never handed out again.
    pub wx_retire_unit: extern "C" fn(rx_base: u64, code_len: usize, rest_len: usize),
    pub icache_sync: extern "C" fn(rx_addr: u64, len: usize),
    /// Zeroed demand-paged memory (`prot`: PAL_PROT_*, `flags`: PAL_MAP_*). 0 on failure.
    pub vm_map_anon: extern "C" fn(hint: u64, len: usize, prot: u32, flags: u32) -> u64,
    pub vm_unmap: extern "C" fn(addr: u64, len: usize) -> i32,
    pub vm_protect: extern "C" fn(addr: u64, len: usize, prot: u32) -> i32,
    /// 4 GiB at a 4 GiB boundary, with 4 GiB of addresses nobody maps behind it. 0 on failure.
    pub vm_reserve_arena_4g: extern "C" fn() -> u64,

    // --- the kernel heap ---
    pub heap_alloc: extern "C" fn(size: usize, align: usize) -> *mut u8,
    pub heap_dealloc: extern "C" fn(ptr: *mut u8, size: usize, align: usize),
    pub heap_realloc: extern "C" fn(ptr: *mut u8, old_size: usize, align: usize, new_size: usize) -> *mut u8,

    // --- threads, futex, clocks, entropy, sampling ---
    /// A thread id, or 0. `stack_size` 0 means `JIT_STACK_DEFAULT`.
    pub thread_spawn: extern "C" fn(entry: extern "C" fn(*mut u8), arg: *mut u8, stack_size: usize, detached: u32) -> u64,
    pub thread_join: extern "C" fn(tid: u64) -> i32,
    pub thread_detach: extern "C" fn(tid: u64) -> i32,
    pub thread_current: extern "C" fn() -> u64,
    pub thread_yield: extern "C" fn(),
    pub thread_set_name: extern "C" fn(ptr: *const u8, len: usize),
    pub thread_get_name: extern "C" fn(tid: u64, out: *mut u8, cap: usize) -> usize,
    /// Interrupts thread `tid`: its fault handler runs with `FAULT_VEC_KICK`, and a wait it
    /// sleeps in ends.
    pub thread_kick: extern "C" fn(tid: u64) -> i32,
    pub thread_is_rt: extern "C" fn() -> u32,
    /// 0 woken, or a negative errno (-EAGAIN: `*addr != expected`, -ETIMEDOUT, -EINTR).
    /// `timeout_ns` -1: no timeout.
    pub futex_wait: extern "C" fn(addr: *const u32, expected: u32, timeout_ns: i64) -> i32,
    pub futex_wake: extern "C" fn(addr: *const u32, count: u32) -> u32,
    pub monotonic_ns: extern "C" fn() -> u64,
    pub getrandom: extern "C" fn(dst: *mut u8, len: usize) -> usize,
    /// Takes up to `cap` (pc, frame pointer) samples the timer tick recorded for `tid`.
    pub sample_drain: extern "C" fn(tid: u64, out_pc_fp: *mut [u64; 2], cap: usize) -> usize,

    // --- faults, console, exit ---
    pub install_fault_hook: extern "C" fn(cb: PalFaultHandler),
    pub console_write: extern "C" fn(ptr: *const u8, len: usize),
    pub kernel_exit: extern "C" fn(code: i32) -> !,

    // --- makepad-store ---
    /// Bytes of the value (also when `cap` is too small: nothing is copied then), or a
    /// negative errno.
    pub store_get: extern "C" fn(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64,
    pub store_put: extern "C" fn(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32,
    pub store_delete: extern "C" fn(key: *const u8, key_len: usize) -> i32,
    /// The keys with `prefix`, each followed by a NUL. Bytes needed (also when `cap` is too
    /// small: nothing is copied then), or a negative errno.
    pub store_list: extern "C" fn(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64,
    pub store_alloc_ext: extern "C" fn(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32,
    /// Reads `bytes` (whole blocks) starting at store block `start_lba`.
    pub store_read_ext: extern "C" fn(start_lba: u64, dst: *mut u8, bytes: usize) -> i32,
    pub store_find_extent: extern "C" fn(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32,

    // --- live patches and raw frames ---
    /// The next source patch: its length (copied to `out_buf` when it fits `cap`, and then
    /// taken off the queue), 0 when none is waiting, or a negative errno.
    pub ota_patch_poll: extern "C" fn(out_meta: *mut OtaPatchMeta, out_buf: *mut u8, cap: usize) -> i64,
    pub ota_patch_ack: extern "C" fn(meta: *const OtaPatchMeta, status: u16, detail: u32) -> i32,
    pub net_rx_frame: extern "C" fn(out: *mut u8, cap: usize, timeout_ns: i64) -> i64,
    pub net_tx_frame: extern "C" fn(frame: *const u8, len: usize) -> i32,
    /// Interrupts the Hard-RT cores have taken since boot, all of them together.
    pub rt_core_ipi_count: extern "C" fn() -> u64,
    /// Reaps exited JIT threads and returns the kernel buddy allocator's free 4 KiB frame count.
    pub free_frames: extern "C" fn() -> u64,
    /// Blocks until the safe-mode responder's queued-patch sequence differs from `last_seq` or
    /// `timeout_ns` expires (-1: no timeout). Returns the current sequence number. The first
    /// call makes the image the patch consumer; until then the responder refuses patches.
    pub ota_patch_wait: extern "C" fn(last_seq: u32, timeout_ns: i64) -> u32,

    // --- version 3: input, the network card's address, the wall clock ---
    /// Copies up to `cap` input events to `out`, oldest first, and returns how many. With none
    /// waiting it blocks for up to `timeout_ns` (0: not at all, -1: without limit). A negative
    /// errno when the machine has no input device.
    pub input_poll_events: extern "C" fn(out: *mut VirtioInputEvent, cap: usize, timeout_ns: i64) -> i64,
    /// The network card's 6-byte address at `out_mac`. 0, or a negative errno without a card.
    pub net_mac: extern "C" fn(out_mac: *mut u8) -> i32,
    /// UTC seconds since 1970, now.
    pub wall_clock_secs: extern "C" fn() -> u64,

    // --- version 4: PCI Express devices, coherent DMA, device interrupts ---
    /// PCIe functions the kernel found through the ACPI MCFG (0 without one).
    pub pci_device_count: extern "C" fn() -> u32,
    /// Function `index`'s identity, interrupt capabilities and BARs. 0 or a negative errno.
    pub pci_device_info: extern "C" fn(index: u32, out: *mut PciDeviceDesc) -> i32,
    /// One aligned dword of its configuration space (4 KiB, extended space included).
    pub pci_config_read32: extern "C" fn(index: u32, offset: u16, out_val: *mut u32) -> i32,
    pub pci_config_write32: extern "C" fn(index: u32, offset: u16, val: u32) -> i32,
    /// Maps BAR `bar` (uncached, or write-combining with `wc` != 0; once, later calls return the
    /// same mapping) and gives its address and length.
    pub pci_map_bar: extern "C" fn(index: u32, bar: u8, wc: u32, out_va: *mut u64, out_size: *mut u64) -> i32,
    /// Routes MSI-X table entry `entry` (MSI vector `entry` without MSI-X) to the boot core and
    /// gives the handle `pci_irq_wait` takes. Enabling an entry again gives its handle again.
    pub pci_enable_irq: extern "C" fn(index: u32, entry: u16, out_handle: *mut u32) -> i32,
    /// Sleeps until the interrupt count of `handle` differs from `last_seq` (or `timeout_ns`
    /// passes; -1: no limit) and returns the count, or a negative errno (-ETIMEDOUT, -EINTR).
    pub pci_irq_wait: extern "C" fn(handle: u32, last_seq: u32, timeout_ns: i64) -> i64,
    /// Zeroed, physically contiguous memory a device may read and write (`DMA_FLAG_*`): its
    /// kernel address at `out_va`, its bus address at `out_dma`.
    pub dma_alloc: extern "C" fn(bytes: usize, flags: u32, out_va: *mut u64, out_dma: *mut u64) -> i32,
    /// Gives back a `dma_alloc` buffer by its kernel address.
    pub dma_free: extern "C" fn(va: u64) -> i32,

    // --- version 5: Hard-RT threads and the CPU topology ---
    /// Takes a core (and parks its SMT siblings, per `cfg.smt_policy`), pre-commits the thread's
    /// stack and slab quota, and runs `entry(arg)` there with no tick and no IPI. Returns the
    /// thread's handle once it runs, or 0 (no core free, no memory, a bad config).
    pub rt_thread_spawn: extern "C" fn(cfg: *const RtThreadConfig, entry: extern "C" fn(*mut u8), arg: *mut u8) -> u64,
    /// `PairCoRun`: both threads of one physical SMT pair, `entry0(arg0)` and `entry1(arg1)`,
    /// started together. 0 with both handles in `out_handles`, or a negative errno
    /// (-ENODEV: the machine has no SMT pair, -EBUSY: none is free).
    pub rt_thread_spawn_pair: extern "C" fn(cfg: *const RtThreadConfig, entry0: extern "C" fn(*mut u8), arg0: *mut u8, entry1: extern "C" fn(*mut u8), arg1: *mut u8, out_handles: *mut [u64; 2]) -> i32,
    /// Asks the thread to return: one atomic store, no IPI. 0 or -ESRCH.
    pub rt_thread_stop: extern "C" fn(handle: u64) -> i32,
    /// Waits until the thread's entry has returned and its core passed a quiescent state.
    /// `timeout_ns` -1: no limit. 0, -ETIMEDOUT, -ESRCH or -EIO (stopped by a safety trap).
    pub rt_thread_join: extern "C" fn(handle: u64, timeout_ns: i64) -> i32,
    /// Stops and joins the thread if it still runs, frees its stack and quota, and gives its
    /// core and the siblings it parked back to the OS. 0 or a negative errno.
    pub rt_thread_destroy: extern "C" fn(handle: u64) -> i32,
    /// From a running Hard-RT thread: it is alive, its watchdog deadline starts again.
    pub rt_kick_watchdog: extern "C" fn(),
    /// Up to `cap` entries, one per logical CPU (started or left down); returns how many there
    /// are in all.
    pub cpu_topology: extern "C" fn(out: *mut CpuTopoEntry, cap: usize) -> usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_boot_info(page_size: u32) -> BootInfo {
        let mut bi = BootInfo::zeroed();
        bi.magic = BOOT_INFO_MAGIC;
        bi.version = BOOT_INFO_VERSION;
        bi.arch = BootArch::X86_64 as u32;
        bi.page_size = page_size;
        bi.hhdm_offset = VA_HHDM_BASE;
        bi.pml4_phys = 0x10_0000;
        bi.mem_map_phys = 0x10_4000;
        bi.mem_map_len = 4;
        bi.kernel_virt_base = VA_KERNEL_BASE;
        bi
    }

    #[test]
    fn boot_info_validation_rejects_bad_magic_and_page_size() {
        assert_eq!(valid_boot_info(4096).validate(), Ok(()), "4 KiB BootInfo is valid");
        assert_eq!(valid_boot_info(16384).validate(), Ok(()), "16 KiB BootInfo is valid");

        let mut bad = valid_boot_info(4096);
        bad.magic ^= 1;
        assert!(bad.validate().is_err(), "bad magic is rejected");
        let mut bad = valid_boot_info(4096);
        bad.arch = 7;
        assert!(bad.validate().is_err(), "unknown arch is rejected");
        assert!(valid_boot_info(8192).validate().is_err(), "8 KiB pages are rejected");
        let mut bad = valid_boot_info(4096);
        bad.mem_map_len = MAX_MEM_REGIONS as u32 + 1;
        assert!(bad.validate().is_err(), "an oversized memory map is rejected");
        let mut bad = valid_boot_info(4096);
        bad.hhdm_offset = 0;
        assert!(bad.validate().is_err(), "a wrong HHDM offset is rejected");

        // The layout is ABI: loaders and kernels of different builds meet at these offsets.
        assert_eq!(core::mem::size_of::<PhysMemRegion>(), 24);
        assert_eq!(core::mem::size_of::<FramebufferInfo>(), 40);
        assert_eq!(core::mem::offset_of!(BootInfo, fb), 80);
        assert_eq!(core::mem::offset_of!(BootInfo, boot_epoch), 176);
        assert_eq!(core::mem::offset_of!(BootInfo, boot_reserved), 200);
        assert_eq!(core::mem::offset_of!(BootInfo, pstore_phys), 328);
        assert_eq!(core::mem::offset_of!(BootInfo, virtio_mmio), 344, "version 2 only appends");
        assert_eq!(core::mem::size_of::<VirtioMmioDesc>(), 16);
        assert_eq!(core::mem::size_of::<BootInfo>(), 432);
        let mut with_blk = valid_boot_info(4096);
        with_blk.virtio_mmio[1] = VirtioMmioDesc { phys_base: VIRTIO_MMIO_BLK_PHYS, gsi: VIRTIO_BLK_GSI, device_id: VIRTIO_ID_BLK };
        assert_eq!(with_blk.virtio_device(VIRTIO_ID_BLK).map(|d| d.gsi), Some(VIRTIO_BLK_GSI), "a named device is found by its id");
        assert_eq!(with_blk.virtio_device(VIRTIO_ID_NET), None, "an absent device is not");
        let mut old = valid_boot_info(4096);
        old.version = 1;
        assert!(old.validate().is_err(), "a version 1 BootInfo is refused");
        old.version = 2;
        assert!(old.validate().is_err(), "and so is a version 2 one: it has no wall clock field");
        old.version = 3;
        assert!(old.validate().is_err(), "and a version 3 one: it has no network identity");
        assert_eq!(&BOOT_SLOT_MAGIC.to_be_bytes(), b"MKPCFG01");
        assert_eq!(&SLAB_MAGIC.to_be_bytes(), b"MKPSLAB1");
        assert!(VA_JIT_HOST_END - VA_JIT_HOST_BASE == 1 << 30 && VA_JIT_HOST_END <= 1 << 31, "the JIT host fits code-model=small");
        assert_eq!(VA_RT_CODE_RW_BASE, VA_RT_CODE_RX_BASE + WX_ALIAS_DELTA);
        assert_eq!(VA_JIT_RW_BASE, VA_JIT_RX_BASE + WX_ALIAS_DELTA);

        // The JIT image's table: the kernel and the image are built apart and meet here.
        assert_eq!(&KERNEL_PAL_MAGIC.to_be_bytes(), b"MKPPAL01");
        assert_eq!(core::mem::size_of::<FaultContext>(), 64);
        assert!(VA_MMAP_END <= 0x0000_8000_0000_0000 && JIT_TCB_STACK_HI + 8 <= JIT_TCB_SIZE);

        // The crash-log ring: formats itself, keeps the baton, wraps without losing the tail.
        let mut region = [0xAAu8; 64 + 100];
        let mut ps = Pstore::open(&mut region).expect("pstore opens");
        assert_eq!((ps.write_off(), ps.records(), ps.wrapped()), (0, 0, false), "garbage is reformatted");
        ps.set_baton(3, 61_000);
        ps.append(b"[PANIC] first\n");
        ps.end_record();
        let mut ps = Pstore::open(&mut region).expect("pstore reopens");
        assert_eq!(ps.baton(), (3, 61_000), "the baton survives a reopen");
        assert_eq!(ps.text().0, b"[PANIC] first\n", "the record survives a reopen");
        ps.append(&[b'x'; 95]);
        assert!(ps.wrapped(), "the ring wraps at its capacity");
        let (older, newer) = ps.text();
        assert_eq!(older.len() + newer.len(), 100, "a wrapped ring is full");
        assert_eq!(*newer.last().unwrap(), b'x', "the newest byte is last");
    }

    /// Version 3 only appends. `BootInfo` keeps every version 2 field where it was and the
    /// wall clock follows them; the table keeps its 42 entries and three new ones follow them,
    /// so an image and a kernel of different builds fail on the version, never on a shifted slot.
    #[test]
    fn boot_info_v3_and_kernel_pal_v3_layout() {
        use core::mem::{align_of, offset_of, size_of};
        assert!(KERNEL_PAL_VERSION >= 4, "a later BootInfo version only appends to the PAL table");
        assert_eq!(offset_of!(BootInfo, virtio_mmio), 344, "version 2's last field stays");
        assert_eq!(offset_of!(BootInfo, boot_wall_secs), 408, "the wall clock is appended");
        assert_eq!(BootInfo::zeroed().boot_wall_secs, 0, "no clock is the default");

        assert_eq!((offset_of!(KernelPalTable, magic), offset_of!(KernelPalTable, version)), (0, 8));
        assert_eq!(offset_of!(KernelPalTable, fb), 64);
        assert_eq!(offset_of!(KernelPalTable, jit_phdrs_va), 112);
        assert_eq!(offset_of!(KernelPalTable, wx_reserve_unit), 144, "the first of 45 function pointers");
        assert_eq!(offset_of!(KernelPalTable, ota_patch_poll), 144 + 35 * 8);
        assert_eq!(offset_of!(KernelPalTable, rt_core_ipi_count), 144 + 39 * 8, "the last entry of version 1");
        assert_eq!(offset_of!(KernelPalTable, free_frames), 144 + 40 * 8);
        assert_eq!(offset_of!(KernelPalTable, ota_patch_wait), 144 + 41 * 8, "the last entry of version 2");
        assert_eq!(offset_of!(KernelPalTable, input_poll_events), 480, "slot 42");
        assert_eq!(offset_of!(KernelPalTable, net_mac), 488, "slot 43");
        assert_eq!(offset_of!(KernelPalTable, wall_clock_secs), 496, "slot 44, the last entry of version 3");
        // Version 4 appends nine entries after slot 44.
        assert_eq!(offset_of!(KernelPalTable, pci_device_count), 144 + 45 * 8, "slot 45");
        assert_eq!(offset_of!(KernelPalTable, pci_map_bar), 144 + 49 * 8, "slot 49");
        assert_eq!(offset_of!(KernelPalTable, dma_alloc), 144 + 52 * 8, "slot 52");
        assert_eq!(offset_of!(KernelPalTable, dma_free), 144 + 53 * 8, "slot 53");
        assert!(size_of::<KernelPalTable>() >= 144 + 54 * 8, "later versions append after slot 53");
        assert_eq!(size_of::<PciDeviceDesc>(), 184, "the record pci_device_info fills");

        // An input event is the 8 bytes virtio-input puts on the wire.
        assert_eq!((size_of::<VirtioInputEvent>(), align_of::<VirtioInputEvent>()), (8, 4));
        assert_eq!((offset_of!(VirtioInputEvent, event_type), offset_of!(VirtioInputEvent, code), offset_of!(VirtioInputEvent, value)), (0, 2, 4));
        assert_eq!((EV_SYN, EV_KEY, EV_REL, EV_ABS), (0, 1, 2, 3));
        // 2026-01-01T00:00:00Z: 56 years of 365 days and 14 leap days after 1970.
        assert_eq!(WALL_CLOCK_FALLBACK_SECS, (56 * 365 + 14) * 86_400);
    }

    /// Version 4 only appends: every version 3 field stays where it was and the network
    /// identity follows the wall clock. The wall clock a loader fills comes from calendar
    /// fields, and a missing low-page reservation has its own flag.
    #[test]
    fn boot_info_v4_layout_ok() {
        use core::mem::{align_of, offset_of, size_of};
        assert_eq!(BOOT_INFO_VERSION, 4);
        assert_eq!(offset_of!(BootInfo, boot_wall_secs), 408, "version 3's last field stays");
        assert_eq!(offset_of!(BootInfo, net), 416, "the network identity is appended");
        assert_eq!((size_of::<NetBootCfg>(), align_of::<NetBootCfg>()), (16, 1), "sixteen bytes with no alignment of their own");
        assert_eq!((offset_of!(NetBootCfg, ip), offset_of!(NetBootCfg, gateway), offset_of!(NetBootCfg, prefix), offset_of!(NetBootCfg, present)), (0, 4, 8, 9));
        assert_eq!((size_of::<BootInfo>(), align_of::<BootInfo>()), (432, 8));
        assert_eq!(BootInfo::zeroed().net, NetBootCfg::ABSENT, "no identity is the default");
        assert_eq!(NetBootCfg::ABSENT.present, 0);
        let flags = [BOOT_FLAG_KEXEC, BOOT_FLAG_AB_CONFIG, BOOT_FLAG_TRIAL_BOOT, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_KVM, BOOT_FLAG_NO_LOW_PAGES];
        assert_eq!(flags.iter().fold(0, |all, f| all | f), 0x3F, "six flags, one bit each");
        assert_eq!(BOOT_FLAG_NO_LOW_PAGES, 1 << 5);
        assert_eq!(BOOT_FLAG_DISABLE_SMT, 1 << 6, "version 5's flag takes the next bit");
        assert!(PHYS_AP_TRAMPOLINE < PHYS_AP_MAILBOX && PHYS_AP_PARK_STUB < PHYS_LOW_RESERVED_END && PHYS_LOW_RESERVED_END - PHYS_AP_TRAMPOLINE == 0x2000, "the low pages are two");

        // The loader's wall clock: calendar fields to seconds.
        assert_eq!(unix_secs_from_utc(1970, 1, 1, 0, 0, 0), Some(0));
        assert_eq!(unix_secs_from_utc(2026, 1, 1, 0, 0, 0), Some(WALL_CLOCK_FALLBACK_SECS), "the fallback date");
        assert_eq!(unix_secs_from_utc(2000, 2, 29, 23, 59, 59), Some(951_868_799), "a leap day in a year divisible by 400");
        assert_eq!(unix_secs_from_utc(2024, 3, 1, 0, 0, 0), Some(1_709_251_200), "the day after a leap day");
        assert_eq!(unix_secs_from_utc(2100, 3, 1, 0, 0, 0), unix_secs_from_utc(2100, 2, 28, 0, 0, 0).map(|s| s + 86_400), "2100 has no leap day");
        for (y, mo, d, h, mi, s) in [(1969, 12, 31, 0, 0, 0), (2026, 0, 1, 0, 0, 0), (2026, 13, 1, 0, 0, 0), (2026, 2, 29, 0, 0, 0), (2026, 4, 31, 0, 0, 0), (2026, 1, 0, 0, 0, 0), (2026, 1, 1, 24, 0, 0), (2026, 1, 1, 0, 60, 0), (2026, 1, 1, 0, 0, 60)] {
            assert_eq!(unix_secs_from_utc(y, mo, d, h, mi, s), None, "{y}-{mo}-{d} {h}:{mi}:{s} is no time");
        }
    }

    /// Version 5 only appends: slots 0..=53 stay where version 4 put them and the seven
    /// Hard-RT and topology entries follow `dma_free`, so an image of either version fails on
    /// the version check, never on a shifted slot.
    #[test]
    fn kernel_pal_v5_layout_ok() {
        use core::mem::{offset_of, size_of};
        assert_eq!(KERNEL_PAL_VERSION, 5);
        assert_eq!(offset_of!(KernelPalTable, wx_reserve_unit), 144, "slot 0");
        assert_eq!(offset_of!(KernelPalTable, rt_core_ipi_count), 144 + 39 * 8, "slot 39");
        assert_eq!(offset_of!(KernelPalTable, wall_clock_secs), 144 + 44 * 8, "slot 44");
        assert_eq!(offset_of!(KernelPalTable, dma_free), 144 + 53 * 8, "slot 53, the last entry of version 4");
        let v5 = [
            offset_of!(KernelPalTable, rt_thread_spawn),
            offset_of!(KernelPalTable, rt_thread_spawn_pair),
            offset_of!(KernelPalTable, rt_thread_stop),
            offset_of!(KernelPalTable, rt_thread_join),
            offset_of!(KernelPalTable, rt_thread_destroy),
            offset_of!(KernelPalTable, rt_kick_watchdog),
            offset_of!(KernelPalTable, cpu_topology),
        ];
        for (i, off) in v5.into_iter().enumerate() {
            assert_eq!(off, 144 + (54 + i) * 8, "slot {}", 54 + i);
        }
        assert_eq!(size_of::<KernelPalTable>(), 144 + 61 * 8);
        assert_eq!(size_of::<KernelPalTable>(), 632);
        assert_eq!(size_of::<RtThreadConfig>(), 32);
        assert_eq!(size_of::<CpuTopoEntry>(), 16);
        assert!(JIT_TCB_RT_STOP > JIT_TCB_STACK_HI && JIT_TCB_RT_STOP + 8 <= JIT_TCB_SIZE, "the RT stop word's slot is inside the TCB");
        let flags = [BOOT_FLAG_KEXEC, BOOT_FLAG_AB_CONFIG, BOOT_FLAG_TRIAL_BOOT, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_KVM, BOOT_FLAG_NO_LOW_PAGES, BOOT_FLAG_DISABLE_SMT];
        assert_eq!(flags.iter().fold(0, |all, f| all | f), 0x7F, "seven flags, one bit each");
    }

    #[test]
    fn net_boot_cfg_parse_accepts_and_rejects() {
        let cfg = NetBootCfg::parse(b"ip=192.0.2.10/24 gw=192.0.2.1").expect("the documented form parses");
        assert_eq!(cfg, NetBootCfg { ip: [192, 0, 2, 10], gateway: [192, 0, 2, 1], prefix: 24, present: 1, _pad: [0; 6] });
        assert_eq!(NetBootCfg::parse(b"gw=192.0.2.1\r\n\tip=192.0.2.10/24\n"), Some(cfg), "any order, any blanks, any line ends");
        let alone = NetBootCfg::parse(b"ip=192.0.2.77/25\n").expect("an address without a gateway parses");
        assert_eq!((alone.ip, alone.gateway, alone.prefix, alone.present), ([192, 0, 2, 77], [0; 4], 25, 1));
        assert_eq!(NetBootCfg::parse(b"ip=192.0.2.2/30 gw=192.0.2.1").map(|c| c.prefix), Some(30), "the smallest network with two hosts");
        assert_eq!(NetBootCfg::parse(b"ip=192.0.2.3/8").map(|c| c.prefix), Some(8), "the widest prefix taken");

        let refused: [(&[u8], &str); 22] = [
            (b"", "an empty file"),
            (b"gw=192.0.2.1", "a gateway without an address"),
            (b"ip=192.0.2.10", "no prefix"),
            (b"ip=192.0.2.10/", "an empty prefix"),
            (b"ip=192.0.2.10/7", "a prefix below 8"),
            (b"ip=192.0.2.10/31", "a prefix above 30"),
            (b"ip=192.0.2.10/024", "a three-digit prefix"),
            (b"ip=192.0.2.256/24", "an octet above 255"),
            (b"ip=192.0.2/24", "three octets"),
            (b"ip=192.0.2.1.5/24", "five octets"),
            (b"ip=192.0.+2.1/24", "a sign"),
            (b"ip=192.0.2.0010/24", "a four-digit octet"),
            (b"ip=192.0.2.0/24", "the network's own address"),
            (b"ip=192.0.2.255/24", "the broadcast address"),
            (b"ip=127.0.0.1/8", "loopback"),
            (b"ip=224.0.0.5/24", "multicast"),
            (b"ip=192.0.2.10/24 gw=192.0.2.10", "a gateway that is the host"),
            (b"ip=192.0.2.10/25 gw=192.0.2.200", "a gateway outside the network"),
            (b"ip=192.0.2.10/24 gw=192.0.2.255", "a gateway at the broadcast address"),
            (b"ip=192.0.2.10/24 ip=192.0.2.11/24", "two addresses"),
            (b"ip=192.0.2.10/24 gw=192.0.2.1 gw=192.0.2.2", "two gateways"),
            (b"ip=192.0.2.10/24 dns=192.0.2.1", "an unknown word"),
        ];
        for (text, what) in refused {
            assert_eq!(NetBootCfg::parse(text), None, "{what} is refused");
        }
        let mut long = [b' '; NetBootCfg::MAX_FILE_LEN + 1];
        long[..16].copy_from_slice(b"ip=192.0.2.10/24");
        assert_eq!(NetBootCfg::parse(&long), None, "a file past the limit is refused");
        assert!(NetBootCfg::parse(&long[..NetBootCfg::MAX_FILE_LEN]).is_some(), "one at the limit parses");
    }

    #[test]
    fn boot_slot_config_ab_trial_confirm_and_auto_rollback() {
        assert_eq!(core::mem::size_of::<BootSlotConfig>(), 64);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926, "CRC-32 check value");

        let mut cfg = BootSlotConfig::new_default();
        assert_eq!(cfg.validate(), Ok(()));
        assert_eq!(cfg.select_boot_slot(), (SLOT_A, false), "a healthy config boots A without a flush");

        // A corrupted record is rejected, and it survives a byte round trip intact.
        let mut bytes = cfg.to_bytes();
        assert_eq!(BootSlotConfig::from_bytes(&bytes), cfg);
        bytes[17] ^= 0x04;
        assert_eq!(BootSlotConfig::from_bytes(&bytes).validate(), Err(HalError::InvalidArg), "CRC catches a bit flip");

        // Stage B with two trials: two trial boots of B, then the third boot rolls back to A.
        assert_eq!(cfg.stage_pending_slot(2, 1, [0; 16]), Err(HalError::InvalidArg));
        assert_eq!(cfg.stage_pending_slot(SLOT_B, 0, [0; 16]), Err(HalError::InvalidArg));
        cfg.stage_pending_slot(SLOT_B, 2, [7; 16]).unwrap();
        assert_eq!(cfg.slot_b_digest, [7; 16]);
        assert_eq!(cfg.select_boot_slot(), (SLOT_B, true), "first trial boots B");
        assert_eq!((cfg.pending_tries, cfg.boot_epoch), (1, 1));
        assert_eq!(cfg.validate(), Ok(()), "the CRC follows every change");
        assert_eq!(cfg.select_boot_slot(), (SLOT_B, true), "second trial boots B");
        assert_eq!(cfg.pending_tries, 0);
        assert_eq!(cfg.select_boot_slot(), (SLOT_A, true), "unconfirmed B rolls back to A");
        assert_eq!(cfg.active_slot, SLOT_A);
        assert_eq!(cfg.pending_slot, SLOT_A);
        assert_ne!(cfg.flags & SLOT_FLAG_LAST_ROLLED_BACK, 0, "the rollback is flagged");
        assert_eq!(cfg.boot_epoch, 3);
        assert_eq!(cfg.validate(), Ok(()));
        assert_eq!(cfg.select_boot_slot(), (SLOT_A, false), "after the rollback A boots without a flush");

        // Stage B again and confirm it during its first trial: B becomes permanent.
        cfg.stage_pending_slot(SLOT_B, 3, [9; 16]).unwrap();
        assert_eq!(cfg.select_boot_slot(), (SLOT_B, true));
        assert!(cfg.confirm_boot_healthy(SLOT_B), "confirming changes the record");
        assert_eq!((cfg.active_slot, cfg.pending_slot, cfg.pending_tries), (SLOT_B, SLOT_B, 0));
        assert_ne!(cfg.flags & SLOT_FLAG_CONFIRMED, 0);
        assert_eq!(cfg.validate(), Ok(()));
        assert!(!cfg.confirm_boot_healthy(SLOT_B), "a second confirm changes nothing");
        assert_eq!(cfg.select_boot_slot(), (SLOT_B, false), "B stays after the confirm");
        assert_eq!(cfg.select_boot_slot(), (SLOT_B, false));
    }
}
