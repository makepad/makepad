//! The virtual machine: guest memory laid out exactly as the kernel's loaders lay out real
//! memory, vCPUs started the way hardware starts them (the boot core in long mode at the
//! kernel's entry, the others waiting for INIT/SIPI), and the devices the kernel talks to: a
//! 16550 serial port, a linear framebuffer, the exit port, and the VirtIO-MMIO block, network
//! and input devices at `0xD000_0000`, whose interrupt lines are pulsed through the in-kernel
//! IOAPIC. The kernel is also told the time: the host's UTC seconds at the moment it starts.
//!
//! With a mock PCIe device (`--mock-nv`, `--mock-r8125`, `--mock-nvme`, `--mock-xhci`, `--mock-pci-gpu`) the
//! machine also has a PCIe bus, found through an ACPI `MCFG`: one ECAM window, the mock GPU at
//! 00:01.0, the mock NIC at 00:02.0, the mock SSD at 00:03.0 and the mock USB controller at
//! 00:04.0, each with its own BAR windows. The assignment GPU has its own port at 00:05.0
//! and a dedicated remapper described by DMAR. The NIC then is the machine's network device:
//! `BootInfo` lists no VirtIO one, and the bridge's frames go through the NIC's rings.
//!
//! `--baremetal-sim` shapes the machine as the UEFI loader leaves a desktop: `BootInfo` does
//! not say `BOOT_FLAG_KVM` and lists no VirtIO device, the low pages are RAM the loader gives
//! back, an even number of CPUs is cores of two threads (CPUID leaf 0xB, adjacent APIC ids),
//! and with `--ram-store` a store image sits in RAM as the loader's `\store.img` does. The
//! kernel then takes every path it takes on real hardware; `--no-serial` also removes COM1.

use crate::disk::DiskFile;
use crate::mock_assignment::{self, MockAssignment};
use crate::mock_nv::{self, MockNv};
use crate::mock_nvme::{self, MockSsd};
use crate::mock_r8125::{self, MockNic};
use crate::mock_xhci::{self, MockUsb};
use crate::kvm_abi::*;
use crate::net_bridge::Bridge;
use crate::virtio_mmio::{BlkDevice, GuestRam, InputDevice, NetDevice, RamSlot};
use makepad_os_core::abi::{
    BootArch, BootInfo, FramebufferInfo, NetBootCfg, PhysMemKind, VirtioInputEvent, PhysMemRegion, PhysSpan, PixelFormat, VirtioMmioDesc, ACPI_CREATOR_ID, BOOT_FLAG_AB_CONFIG, BOOT_FLAG_DISABLE_SMT, BOOT_FLAG_KVM,
    BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT, BOOT_INFO_MAGIC, BOOT_INFO_VERSION, BSP_STACK_SIZE, MAX_BOOT_RESERVED, MAX_VIRTIO_MMIO, NET_GUEST_MAC,
    PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END, PSTORE_LEN, SLOT_A, SLOT_FLAG_LAST_ROLLED_BACK, VA_BSP_STACK_TOP, VA_HHDM_BASE, VA_KERNEL_BASE, VA_WC_BASE,
    VIRTIO_BLK_GSI, VIRTIO_ID_BLK, VIRTIO_ID_INPUT, VIRTIO_ID_NET, VIRTIO_INPUT_GSI, VIRTIO_MMIO_BLK_PHYS, VIRTIO_MMIO_INPUT_PHYS, VIRTIO_MMIO_NET_PHYS,
    VIRTIO_MMIO_SLOT_LEN, VIRTIO_NET_GSI,
};
use makepad_os_nv::mock_hw::{MOCK_BAR0_SIZE, MOCK_BAR3_SIZE};
use makepad_os_core::elf::{load_elf64, ElfError, ElfLoadTarget, EM_X86_64};
use makepad_os_core::hal::{PageFlags, PhysAddr, VirtAddr};
use makepad_os_core::ota::{OtaAck, OtaHeader, PushKind, OTA_ACK_LEN, OTA_ACK_MAGIC, OTA_FLAG_EXPECT_ACK};
use makepad_os_core::paging::{PageTableMem, X64PageTable, IA32_PAT_MAKEPADOS};
use makepad_os_core::store::{read_boot_slot, write_boot_slot, BlockDevice, STORE_BLOCK_SIZE};
use makepad_os_core::virtio::SectorBackend;
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Config {
    pub kernel: String,
    /// A file the kernel is handed in RAM (`BootInfo::initrd_phys`): the image it starts.
    pub initrd: Option<String>,
    pub kexec_elf: Option<String>,
    pub cpus: usize,
    pub mem_mb: u64,
    pub timeout_secs: u64,
    pub dump_fb: Option<String>,
    pub disk: Option<String>,
    /// `(host port, guest port)` pairs.
    pub udp_fwd: Vec<(u16, u16)>,
    /// `(host address, host port, guest port)`: host TCP clients reach the guest's port.
    pub tcp_fwd: Vec<(Ipv4Addr, u16, u16)>,
    /// Ports of the host's loopback the guest may connect to, as ports of the gateway.
    pub tcp_out: Vec<u16>,
    /// A loopback UDP port whose datagrams are input events for the guest.
    pub input_udp: Option<u16>,
    /// The Mock-Blackwell GPU at PCI 00:01.0, found through an ACPI `MCFG` (`mock_nv`).
    pub mock_nv: bool,
    pub mock_pci_gpu: bool,
    pub display_case: mock_nv::DisplayCase,
    /// The mock 2.5 GbE NIC at PCI 00:02.0 instead of the VirtIO network device (`mock_r8125`).
    pub mock_r8125: bool,
    /// How long the mock NIC's PHY takes to negotiate its link, in milliseconds.
    pub mock_r8125_link_ms: u64,
    /// The mock NVMe SSD at PCI 00:03.0, on this disk image (`mock_nvme`).
    pub mock_nvme: Option<String>,
    /// The mock xHCI controller at PCI 00:04.0, with a hub, a keyboard and a mouse (`mock_xhci`).
    pub mock_xhci: bool,
    /// The machine as the UEFI loader leaves a desktop, instead of the monitor's own.
    pub baremetal_sim: bool,
    /// No UART answers at COM1.
    pub no_serial: bool,
    /// A store image the kernel finds in RAM, as the UEFI loader passes `\store.img`.
    pub ram_store: Option<String>,
    /// `BOOT_FLAG_DISABLE_SMT`: SMT off for the whole machine (`smt=off`).
    pub smt_off: bool,
    /// Optional `makepados.net` file (`ip=... [gw=...] [watchdog_secs=N]`) placed into `BootInfo::net`.
    pub net_cfg: Option<String>,
    /// Optional return-to-Linux failsafe watchdog timeout in seconds (overrides `makepados.net`).
    pub watchdog_secs: u16,
    /// Exit 0 (instead of 1) when the guest requests a clean hardware reboot via port `0xCF9`.
    pub expect_reboot: bool,
}

impl Config {
    /// The machine has a PCIe bus.
    pub fn pcie(&self) -> bool {
        self.mock_nv || self.mock_pci_gpu || self.mock_r8125 || self.mock_nvme.is_some() || self.mock_xhci
    }

    /// Logical CPUs of one core: two when the bare-metal machine has an even number of them.
    fn threads_per_core(&self) -> u32 {
        if self.baremetal_sim && self.cpus % 2 == 0 {
            2
        } else {
            1
        }
    }
}

const PAGE: u64 = 4096;
const HUGE: u64 = 2 << 20;
const FOUR_GIB: u64 = 4 << 30;

/// RAM above the low MMIO aperture resumes after the last device BAR. The
/// requested size is the sum of both slots, excluding the gap between them.
#[derive(Debug, PartialEq)]
struct RamLayout {
    low: u64,
    high_base: u64,
    high: u64,
}

impl RamLayout {
    fn new(bytes: u64, pcie: bool, gpu: bool, phys_bits: u32) -> Result<Self, String> {
        let low = bytes.min(if pcie { mock_nv::ECAM_PHYS } else { VIRTIO_MMIO_BLK_PHYS });
        let high_base = if gpu { mock_nv::BAR1_PHYS + mock_nv::VRAM_LEN as u64 } else { FOUR_GIB };
        let high = bytes - low;
        if high != 0 {
            let end = high_base.checked_add(high).ok_or("guest RAM address overflow")?;
            if end > makepad_os_core::uefi_map::direct_map_end(end, phys_bits) {
                return Err("guest RAM exceeds the CPU or direct-map address range".into());
            }
        }
        Ok(Self { low, high_base, high })
    }
}

#[test]
fn ram_skips_pci_and_framebuffer_windows() {
    let small = RamLayout::new(256 << 20, true, true, 36).unwrap();
    assert_eq!((small.low, small.high), (256 << 20, 0));
    for (pci, gpu) in [(false, false), (true, false), (true, true)] {
        let ram = RamLayout::new(8 << 30, pci, gpu, 36).unwrap();
        assert_eq!(ram.low + ram.high, 8 << 30);
        assert_eq!(ram.low, if pci { mock_nv::ECAM_PHYS } else { VIRTIO_MMIO_BLK_PHYS });
        assert_eq!(ram.high_base, if gpu { mock_nv::BAR1_PHYS + mock_nv::VRAM_LEN as u64 } else { FOUR_GIB });
    }
    assert!(RamLayout::new(8 << 30, true, true, 32).is_err());
    assert!(RamLayout::new(u64::MAX, false, false, 52).is_err());
}

// Guest physical layout.
const ACPI_RSDP: u64 = 0x000E_0000;
const ACPI_XSDT: u64 = 0x000E_0100;
const ACPI_MADT: u64 = 0x000E_0200;
const ACPI_MCFG: u64 = 0x000E_0400;
const ACPI_DMAR: u64 = 0x000E_0500;
const BOOT_GDT: u64 = 0x000E_1000;
const BOOT_DATA: u64 = 0x0010_0000; // BootInfo; everything up to USABLE_BASE is `BootData`
const MEM_MAP: u64 = 0x0010_1000;
const PT_POOL: u64 = 0x0010_4000;
const PT_POOL_END: u64 = 0x0018_0000;
const BSP_STACK: u64 = 0x0018_0000;
const PSTORE: u64 = 0x001E_0000;
const USABLE_BASE: u64 = 0x0020_0000; // the kernel image and its raw ELF copy go first
const VIRTIO_SLOTS: u64 = 3; // block, network, input, one register page each from VIRTIO_MMIO_BLK_PHYS
pub(crate) const FB_PHYS: u64 = 0xE000_0000;
const FB_SLOT_LEN: usize = 0x0020_0000;
pub(crate) const FB_WIDTH: u32 = 640;
pub(crate) const FB_HEIGHT: u32 = 480;
const IOAPIC_PHYS: u64 = 0xFEC0_0000;
const LAPIC_PHYS: u64 = 0xFEE0_0000;
const KVM_IDENTITY_MAP: u64 = 0xFFFD_C000;
const KVM_TSS: u64 = 0xFFFD_D000;

const EXIT_PORT: u16 = 0xF4;
const EXIT_PASS: u8 = 0x10;
const EXIT_FAIL: u8 = 0x11;
const COM1: u16 = 0x3F8;

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// An anonymous host mapping that backs a guest memory slot.
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// Guest memory is shared with the vCPUs by nature; the monitor itself touches it only before
// they start and after they stop.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    fn slot(&self) -> RamSlot {
        RamSlot { ptr: self.ptr, len: self.len }
    }

    fn device_view(&self, high: Option<(u64, &Mapping)>) -> GuestRam {
        GuestRam { low: self.slot(), high: high.map(|(base, mem)| (base, mem.slot())) }
    }

    fn new(len: usize) -> Result<Self, String> {
        let ptr = unsafe { mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0) };
        if ptr == MAP_FAILED {
            return Err(os_error("mmap of guest memory"));
        }
        Ok(Self { ptr: ptr as *mut u8, len })
    }

    fn put(&self, phys: u64, bytes: &[u8]) {
        assert!(phys as usize + bytes.len() <= self.len, "write past the end of guest memory");
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(phys as usize), bytes.len()) }
    }

    fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { munmap(self.ptr.cast(), self.len) };
    }
}

/// Builds the boot page tables in guest RAM, out of the pool inside `BootData`, and places the
/// kernel's segments from `USABLE_BASE` up.
struct GuestBuilder<'a> {
    ram: &'a Mapping,
    next_pt: u64,
    next_load: u64,
}

impl PageTableMem for GuestBuilder<'_> {
    fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
        (self.next_pt < PT_POOL_END).then(|| {
            self.next_pt += PAGE;
            PhysAddr(self.next_pt - PAGE) // fresh anonymous memory: already zero
        })
    }
    fn free_pt_frame(&mut self, _pa: PhysAddr) {}
    unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
        &mut *(self.ram.ptr.add(pa.0 as usize) as *mut [u64; 512])
    }
    unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
        &*(self.ram.ptr.add(pa.0 as usize) as *const [u64; 512])
    }
}

struct KernelLoader<'a, 'b> {
    builder: &'a mut GuestBuilder<'b>,
    pt: &'a mut X64PageTable,
}

impl ElfLoadTarget for KernelLoader<'_, '_> {
    fn alloc_zeroed_pages(&mut self, page_count: usize) -> Result<(PhysAddr, *mut u8), ElfError> {
        let pa = self.builder.next_load;
        let len = page_count as u64 * PAGE;
        if (pa + len) as usize > self.builder.ram.len {
            return Err(ElfError::OutOfMemory);
        }
        self.builder.next_load += len;
        Ok((PhysAddr(pa), unsafe { self.builder.ram.ptr.add(pa as usize) }))
    }
    fn map_4k(&mut self, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), ElfError> {
        unsafe { self.pt.map_page(self.builder, va, pa, flags) }.map_err(ElfError::MapFailed)
    }
}

fn map_range(pt: &mut X64PageTable, b: &mut GuestBuilder, va: u64, pa: u64, len: u64, step: u64, flags: PageFlags) -> Result<(), String> {
    let mut off = 0;
    while off < len {
        unsafe { pt.map_page(b, VirtAddr(va + off), PhysAddr(pa + off), flags) }.map_err(|e| format!("boot page tables: {e:?} at {:#x}", va + off))?;
        off += step;
    }
    Ok(())
}

/// Makes the bytes sum to zero by adjusting the one at `at`.
fn fix_checksum(table: &mut [u8], at: usize) {
    table[at] = 0;
    let sum = table.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    table[at] = 0u8.wrapping_sub(sum);
}

fn sdt_header(signature: &[u8; 4], length: usize, revision: u8) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    t[0..4].copy_from_slice(signature);
    t[4..8].copy_from_slice(&(length as u32).to_le_bytes());
    t[8] = revision;
    t[10..16].copy_from_slice(b"MKPDOS");
    t[16..24].copy_from_slice(b"MKPADKVM");
    t[24..28].copy_from_slice(&1u32.to_le_bytes());
    t[28..32].copy_from_slice(&ACPI_CREATOR_ID);
    t[32..36].copy_from_slice(&1u32.to_le_bytes());
    t
}

/// RSDP v2 -> XSDT -> MADT, describing `cpus` local APICs (ids 0..cpus), the IOAPIC and the
/// usual IRQ 0 -> GSI 2 override; with a PCIe bus (`pcie`), also an `MCFG` for its ECAM window.
fn write_acpi(ram: &Mapping, cpus: usize, pcie: bool, assignment: bool) {
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"MKPDOS");
    rsdp[15] = 2;
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&ACPI_XSDT.to_le_bytes());
    fix_checksum(&mut rsdp[..20], 8);
    fix_checksum(&mut rsdp, 32);
    ram.put(ACPI_RSDP, &rsdp);

    // Leave room for all 64 MADT entries on an assignment machine.
    let mcfg_base = if assignment { ACPI_DMAR + 0x100 } else { ACPI_MCFG };
    let mut xsdt = sdt_header(b"XSDT", 44 + 8 * (usize::from(pcie) + usize::from(assignment)), 1);
    xsdt.extend_from_slice(&ACPI_MADT.to_le_bytes());
    if pcie {
        xsdt.extend_from_slice(&mcfg_base.to_le_bytes());
    }
    if assignment {
        xsdt.extend_from_slice(&ACPI_DMAR.to_le_bytes());
        let body = mock_assignment::dmar_body();
        let mut dmar = sdt_header(b"DMAR", 36 + body.len(), 1);
        dmar.extend_from_slice(&body);
        fix_checksum(&mut dmar, 9);
        ram.put(ACPI_DMAR, &dmar);
    }
    fix_checksum(&mut xsdt, 9);
    ram.put(ACPI_XSDT, &xsdt);

    if pcie {
        // Header, 8 reserved bytes, one allocation: base, segment 0, buses 0..=ECAM_BUSES-1.
        let mut mcfg = sdt_header(b"MCFG", 60, 1);
        mcfg.extend_from_slice(&[0; 8]);
        mcfg.extend_from_slice(&mock_nv::ECAM_PHYS.to_le_bytes());
        mcfg.extend_from_slice(&0u16.to_le_bytes());
        mcfg.extend_from_slice(&[0, (mock_nv::ECAM_BUSES - 1) as u8, 0, 0, 0, 0]);
        assert_eq!(mcfg.len(), 60);
        fix_checksum(&mut mcfg, 9);
        ram.put(mcfg_base, &mcfg);
    }

    let madt_len = 44 + 8 * cpus + 12 + 10;
    let mut madt = sdt_header(b"APIC", madt_len, 3);
    madt.extend_from_slice(&(LAPIC_PHYS as u32).to_le_bytes());
    madt.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
    for i in 0..cpus as u8 {
        madt.extend_from_slice(&[0, 8, i, i, 1, 0, 0, 0]); // local APIC: uid, id, enabled
    }
    madt.extend_from_slice(&[1, 12, 0, 0]); // IOAPIC id 0
    madt.extend_from_slice(&(IOAPIC_PHYS as u32).to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes()); // GSI base
    madt.extend_from_slice(&[2, 10, 0, 0]); // override: bus 0, IRQ 0
    madt.extend_from_slice(&2u32.to_le_bytes()); // -> GSI 2
    madt.extend_from_slice(&0u16.to_le_bytes());
    assert_eq!(madt.len(), madt_len);
    fix_checksum(&mut madt, 9);
    ram.put(ACPI_MADT, &madt);
}

#[test]
fn assignment_acpi_keeps_full_madt_and_ecam_with_one_endpoint_scope() {
    let ram = Mapping::new(BOOT_GDT as usize).unwrap();
    write_acpi(&ram, 64, true, true);
    let image = ram.bytes();
    let find = |sig| makepad_os_core::acpi::find_sdt(ACPI_RSDP, &|base, len| {
        let start = usize::try_from(base).ok()?;
        image.get(start..start.checked_add(len)?)
    }, sig).unwrap();
    assert_eq!(find(b"APIC").len(), 44 + 8 * 64 + 12 + 10);
    assert_eq!(&find(b"MCFG")[44..52], &mock_nv::ECAM_PHYS.to_le_bytes());
    assert_eq!(&find(b"MCFG")[54..56], &[0, 1]);
    assert_eq!(&find(b"DMAR")[36..], &mock_assignment::dmar_body());
}

/// What the loader decides before the kernel runs: the A/B slot, and which devices exist.
struct BootChoice {
    slot: u8,
    flags: u32,
    devices: [VirtioMmioDesc; MAX_VIRTIO_MMIO],
}

/// The loader's part of the A/B protocol, on the record in the disk's blocks 2 and 3: pick the
/// slot, and write a spent trial (or a rollback) back before the kernel gets to run. A disk
/// without a record boots slot A, and none is created.
fn choose_boot_slot(disk: &mut DiskFile) -> Result<(u8, u32), String> {
    let mut block = vec![0u8; STORE_BLOCK_SIZE];
    let Some(record) = read_boot_slot(disk, &mut block).map_err(|e| format!("boot-slot record: {e:?}"))? else {
        return Ok((SLOT_A, 0));
    };
    let mut config = record.config;
    let trial = config.pending_tries > 0;
    let (slot, changed) = config.select_boot_slot();
    if changed {
        write_boot_slot(disk, &config, &mut block).map_err(|e| format!("boot-slot record: {e:?}"))?;
    }
    let mut flags = BOOT_FLAG_AB_CONFIG;
    if trial {
        flags |= BOOT_FLAG_TRIAL_BOOT;
    }
    if config.flags & SLOT_FLAG_LAST_ROLLED_BACK != 0 {
        flags |= BOOT_FLAG_ROLLED_BACK;
    }
    println!(
        "[makepad-kvm] boot slot {}{}{}",
        if slot == SLOT_A { "A" } else { "B" },
        if trial { format!(" on trial, {} more after this", config.pending_tries) } else { String::new() },
        if flags & BOOT_FLAG_ROLLED_BACK != 0 { ", rolled back from an unconfirmed slot" } else { "" }
    );
    Ok((slot, flags))
}

fn boot_reservations(flags: u32, segments: &[PhysSpan], store: PhysSpan) -> Result<[PhysSpan; MAX_BOOT_RESERVED], String> {
    let mut reserved = [PhysSpan::EMPTY; MAX_BOOT_RESERVED];
    let store_slot = if flags & BOOT_FLAG_KVM == 0 {
        // Cold UEFI reserves the page tables and stack first, then Store,
        // Home and the boot assets. The contiguous kernel already has its
        // own kernel_phys_base..kernel_phys_end reservation in BootInfo.
        reserved[0] = PhysSpan::new(PT_POOL, PT_POOL_END - PT_POOL);
        reserved[1] = PhysSpan::new(BSP_STACK, BSP_STACK_SIZE);
        2
    } else {
        reserved.get_mut(..segments.len()).ok_or("too many kernel spans")?.copy_from_slice(segments);
        segments.len()
    };
    if store.len != 0 {
        *reserved.get_mut(store_slot).ok_or("no boot_reserved entry is left for the store image")? = store;
    }
    Ok(reserved)
}

#[test]
fn simulated_uefi_keeps_store_and_home_slots_independent_of_kernel_segments() {
    let segments = [0, 1, 2, 3].map(|i| PhysSpan::new(USABLE_BASE + i * PAGE, PAGE));
    let store = PhysSpan::new(32 << 20, 16 << 20);
    for count in [3, 4] {
        for disk in [PhysSpan::EMPTY, store] {
            let spans = boot_reservations(BOOT_FLAG_DISABLE_SMT, &segments[..count], disk).unwrap();
            assert_eq!(spans[0], PhysSpan::new(PT_POOL, PT_POOL_END - PT_POOL));
            assert_eq!(spans[1], PhysSpan::new(BSP_STACK, BSP_STACK_SIZE));
            assert_eq!(spans[2], disk);
            assert!(spans[3..].iter().all(|&s| s == PhysSpan::EMPTY));
        }
    }
    let native = boot_reservations(BOOT_FLAG_KVM, &segments, store).unwrap();
    assert_eq!(&native[..segments.len()], &segments);
    assert_eq!(native[segments.len()], store);
    assert!(boot_reservations(BOOT_FLAG_KVM, &native, store).is_err());
}

/// Fills guest memory: ACPI, the boot GDT, page tables, the kernel, `BootInfo` and the memory
/// map. Returns the kernel's entry address.
fn build_guest(ram: &Mapping, high: Option<(u64, &Mapping)>, kernel: &[u8], initrd: Option<&[u8]>, ram_store: Option<&[u8]>, config: &Config, boot: &BootChoice) -> Result<u64, String> {
    let (mock_nv, mock_r8125) = (config.mock_nv, config.mock_r8125);
    write_acpi(ram, config.cpus, config.pcie(), config.mock_pci_gpu);
    // Null, 64-bit code (0x08), data (0x10), a 16-byte busy TSS (0x18).
    let gdt: [u64; 5] = [0, 0x00AF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF, 0x0000_8B00_0000_0067, 0];
    for (i, descriptor) in gdt.iter().enumerate() {
        ram.put(BOOT_GDT + i as u64 * 8, &descriptor.to_le_bytes());
    }

    let mut builder = GuestBuilder { ram, next_pt: PT_POOL, next_load: USABLE_BASE };
    let pml4 = builder.alloc_zeroed_pt_frame().ok_or("no page-table pool")?;
    let mut pt = X64PageTable::from_pml4(pml4);
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    // The identity map is read+execute only (never writable and executable at once): nothing
    // writes through it, the AP and kexec trampolines only run from it.
    map_range(&mut pt, &mut builder, 0, 0, FOUR_GIB, HUGE, PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M))?;
    let map_end = high.map_or(FOUR_GIB, |(base, mem)| (base + mem.len as u64).next_multiple_of(HUGE));
    map_range(&mut pt, &mut builder, VA_HHDM_BASE, 0, map_end, HUGE, rw.union(PageFlags::HUGE_2M))?;
    map_range(&mut pt, &mut builder, VA_BSP_STACK_TOP - BSP_STACK_SIZE, BSP_STACK, BSP_STACK_SIZE, PAGE, rw)?;
    let fb_size = u64::from(FB_WIDTH) * u64::from(FB_HEIGHT) * 4;
    map_range(&mut pt, &mut builder, VA_WC_BASE, FB_PHYS, fb_size.next_multiple_of(PAGE), PAGE, rw.union(PageFlags::CACHE_WC))?;

    let loaded = load_elf64(kernel, EM_X86_64, &mut KernelLoader { builder: &mut builder, pt: &mut pt }).map_err(|e| format!("kernel ELF: {e:?}"))?;
    if loaded.entry_va < VA_KERNEL_BASE {
        return Err(format!("kernel entry {:#x} is below the kernel base", loaded.entry_va));
    }
    let elf_copy = builder.next_load;
    if elf_copy as usize + kernel.len() > ram.len {
        return Err("guest RAM is too small for the kernel".into());
    }
    ram.put(elf_copy, kernel);
    // The image the kernel starts follows on its own pages. It sits in usable RAM; the kernel
    // keeps the frames `initrd_phys..+initrd_len` out of its allocator.
    let initrd_phys = (elf_copy + kernel.len() as u64).next_multiple_of(PAGE);
    if let Some(initrd) = initrd {
        if initrd_phys as usize + initrd.len() > ram.len {
            return Err(format!("guest RAM is too small for the {} KiB initrd", initrd.len() >> 10));
        }
        ram.put(initrd_phys, initrd);
    }
    // Keep the entire RAM store in one slot. Boot data must be physically contiguous.
    let store_len = ram_store.map_or(0, |image| image.len() as u64);
    let (store_base, store_mem) = high.filter(|(_, mem)| mem.len as u64 >= store_len).unwrap_or((0, ram));
    let store_offset = (store_mem.len as u64).checked_sub(store_len).ok_or("RAM store does not fit a guest RAM slot")?;
    let store_phys = store_base + store_offset;
    let low_end = if store_base == 0 { store_offset } else { ram.len as u64 };
    if let Some(image) = ram_store {
        if initrd_phys + initrd.map_or(0, |initrd| initrd.len() as u64) > low_end {
            return Err(format!("guest RAM is too small for the {} KiB store image", image.len() >> 10));
        }
        store_mem.put(store_offset, image);
    }
    // The monitor's own machine keeps the trampoline pages reserved and says so with
    // `BOOT_FLAG_KVM`; a UEFI loader gives them back as RAM, and the kernel checks the map.
    let low_pages = if config.baremetal_sim { PhysMemKind::BootloaderReclaimable } else { PhysMemKind::Reserved };

    let mut regions = vec![
        PhysMemRegion::new(0, PHYS_AP_TRAMPOLINE, PhysMemKind::Reserved),
        PhysMemRegion::new(PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END - PHYS_AP_TRAMPOLINE, low_pages),
        PhysMemRegion::new(PHYS_LOW_RESERVED_END, ACPI_RSDP - PHYS_LOW_RESERVED_END, PhysMemKind::Reserved),
        PhysMemRegion::new(ACPI_RSDP, PAGE, PhysMemKind::AcpiReclaimable),
        PhysMemRegion::new(BOOT_GDT, PAGE, PhysMemKind::BootloaderReclaimable),
        PhysMemRegion::new(BOOT_GDT + PAGE, BOOT_DATA - BOOT_GDT - PAGE, PhysMemKind::Reserved),
        PhysMemRegion::new(BOOT_DATA, USABLE_BASE - BOOT_DATA, PhysMemKind::BootData),
        PhysMemRegion::new(USABLE_BASE, low_end - USABLE_BASE, PhysMemKind::Usable),
        PhysMemRegion::new(VIRTIO_MMIO_BLK_PHYS, VIRTIO_SLOTS * VIRTIO_MMIO_SLOT_LEN, PhysMemKind::Mmio),
        PhysMemRegion::new(FB_PHYS, FB_SLOT_LEN as u64, PhysMemKind::Framebuffer),
        PhysMemRegion::new(IOAPIC_PHYS, PAGE, PhysMemKind::Mmio),
        PhysMemRegion::new(LAPIC_PHYS, PAGE, PhysMemKind::Mmio),
    ];
    if let Some((base, mem)) = high {
        let usable = if store_base == base { store_offset } else { mem.len as u64 };
        if usable != 0 {
            regions.push(PhysMemRegion::new(base, usable, PhysMemKind::Usable));
        }
    }
    if store_len != 0 {
        regions.push(PhysMemRegion::new(store_phys, store_len, PhysMemKind::BootData));
    }
    if config.pcie() {
        regions.push(PhysMemRegion::new(mock_nv::ECAM_PHYS, mock_nv::ECAM_LEN, PhysMemKind::Mmio));
    }
    if config.mock_nvme.is_some() {
        regions.push(PhysMemRegion::new(mock_nvme::BAR0_PHYS, mock_nvme::BAR0_LEN, PhysMemKind::Mmio));
    }
    if config.mock_xhci {
        regions.push(PhysMemRegion::new(mock_xhci::BAR0_PHYS, mock_xhci::BAR0_LEN, PhysMemKind::Mmio));
    }
    if mock_r8125 {
        regions.extend([
            PhysMemRegion::new(mock_r8125::BAR2_PHYS, mock_r8125::BAR2_LEN, PhysMemKind::Mmio),
            PhysMemRegion::new(mock_r8125::BAR4_PHYS, mock_r8125::BAR4_LEN, PhysMemKind::Mmio),
        ]);
    }
    if mock_nv {
        regions.extend([
            PhysMemRegion::new(mock_nv::BAR0_PHYS, MOCK_BAR0_SIZE, PhysMemKind::Mmio),
            PhysMemRegion::new(mock_nv::BAR3_PHYS, MOCK_BAR3_SIZE, PhysMemKind::Mmio),
            PhysMemRegion::new(mock_nv::BAR1_PHYS, mock_nv::VRAM_LEN as u64, PhysMemKind::Mmio),
        ]);
    }
    if config.mock_pci_gpu {
        regions.extend([
            PhysMemRegion::new(mock_assignment::BAR0_PHYS, mock_assignment::BAR0_LEN, PhysMemKind::Mmio),
            PhysMemRegion::new(mock_assignment::VTD_PHYS, PAGE, PhysMemKind::Mmio),
        ]);
        regions.sort_unstable_by_key(|r| r.base);
    }
    for (i, region) in regions.iter().enumerate() {
        unsafe { (ram.ptr.add(MEM_MAP as usize) as *mut PhysMemRegion).add(i).write_unaligned(*region) };
    }

    let mut bi = BootInfo::zeroed();
    bi.magic = BOOT_INFO_MAGIC;
    bi.version = BOOT_INFO_VERSION;
    bi.arch = BootArch::X86_64 as u32;
    bi.page_size = PAGE as u32;
    bi.hhdm_offset = VA_HHDM_BASE;
    bi.pml4_phys = pml4.0;
    bi.mem_map_phys = MEM_MAP;
    bi.mem_map_len = regions.len() as u32;
    bi.acpi_rsdp_phys = ACPI_RSDP;
    bi.fb = FramebufferInfo {
        present: 1,
        format: PixelFormat::Bgrx8888 as u32,
        phys_base: FB_PHYS,
        size: fb_size,
        width: FB_WIDTH,
        height: FB_HEIGHT,
        stride_pixels: FB_WIDTH,
        bpp: 32,
    };
    bi.kernel_elf_phys = elf_copy;
    bi.kernel_elf_len = kernel.len() as u64;
    bi.kernel_phys_base = loaded.phys_base;
    bi.kernel_phys_end = loaded.phys_end;
    bi.kernel_virt_base = VA_KERNEL_BASE;
    if let Some(initrd) = initrd.filter(|initrd| !initrd.is_empty()) {
        bi.initrd_phys = initrd_phys;
        bi.initrd_len = initrd.len() as u64;
    }
    bi.boot_flags = if config.baremetal_sim { 0 } else { BOOT_FLAG_KVM } | if config.smt_off { BOOT_FLAG_DISABLE_SMT } else { 0 } | boot.flags;
    bi.boot_slot = u32::from(boot.slot);
    bi.virtio_mmio = boot.devices;
    bi.boot_info_phys = BOOT_DATA;
    bi.boot_reserved = boot_reservations(bi.boot_flags, &loaded.segment_spans[..loaded.segment_span_count],
        PhysSpan::new(store_phys, store_len))?;
    bi.pstore_phys = PSTORE;
    bi.pstore_len = PSTORE_LEN;
    // The host's clock, as a loader's real-time clock would give it. 0 (a host clock before
    // 1970) tells the kernel there is none.
    bi.boot_wall_secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Some(path) = &config.net_cfg {
        let text = std::fs::read(path).map_err(|e| format!("--net {path}: {e}"))?;
        bi.net = NetBootCfg::parse(&text).ok_or_else(|| format!("--net {path}: invalid makepados.net config"))?;
    }
    if config.watchdog_secs != 0 {
        bi.net.watchdog_secs_le = config.watchdog_secs.to_le_bytes();
    }
    unsafe { (ram.ptr.add(BOOT_DATA as usize) as *mut BootInfo).write_unaligned(bi) };
    Ok(loaded.entry_va)
}

fn supported_cpuid(kvm_fd: i32) -> Result<Vec<KvmCpuidEntry2>, String> {
    fn query<const N: usize>(kvm_fd: i32) -> Result<Vec<KvmCpuidEntry2>, i32> {
        let mut buf = KvmCpuid2Buf::<N>::boxed();
        if unsafe { ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, &mut *buf as *mut KvmCpuid2Buf<N>) } < 0 {
            return Err(errno());
        }
        Ok(buf.entries[..buf.nent as usize].to_vec())
    }
    match query::<128>(kvm_fd) {
        Err(E2BIG) => query::<256>(kvm_fd),
        other => other,
    }
    .map_err(|e| format!("KVM_GET_SUPPORTED_CPUID: errno {e}"))
}

/// The host's CPUID as vCPU `id` of `cpus` should see it: its own APIC id, x2APIC, NX, long
/// mode and an invariant TSC. With `threads` above 1 the CPUs are cores of that many threads
/// (a power of two): leaf 0xB says so, whatever the host's own cores are, and the APIC ids of
/// one core differ in their low bits only.
fn cpuid_for(base: &[KvmCpuidEntry2], id: u32, cpus: u32, threads: u32) -> Vec<KvmCpuidEntry2> {
    /// `KVM_CPUID_FLAG_SIGNIFCANT_INDEX`: the entry is for one sub-leaf.
    const SIGNIFICANT_INDEX: u32 = 1;
    let mut entries = base.to_vec();
    let mut has_power_leaf = false;
    if threads > 1 {
        // Level 0 is the threads of a core, level 1 all CPUs of the package, level 2 ends it.
        entries.retain(|e| e.function != 0x0000_000B && e.function != 0x0000_001F);
        let levels = [(threads.trailing_zeros(), threads, 1u32), (cpus.next_power_of_two().trailing_zeros(), cpus, 2), (0, 0, 0)];
        for (index, (shift, count, kind)) in levels.into_iter().enumerate() {
            entries.push(KvmCpuidEntry2 { function: 0x0000_000B, index: index as u32, flags: SIGNIFICANT_INDEX, eax: shift, ebx: count, ecx: index as u32 | kind << 8, edx: id, ..Default::default() });
        }
        for e in entries.iter_mut().filter(|e| e.function == 0) {
            e.eax = e.eax.max(0x0000_000B);
        }
    }
    for e in &mut entries {
        match e.function {
            0x0000_0001 => {
                e.ebx = (e.ebx & 0xFF) | (8 << 8) | (cpus << 16) | (id << 24);
                e.ecx |= (1 << 21) | (1 << 31); // x2APIC, hypervisor
                e.edx |= (1 << 9) | (1 << 16) | if cpus > 1 { 1 << 28 } else { 0 }; // APIC, PAT, HTT
            }
            0x0000_000B | 0x0000_001F => e.edx = id, // x2APIC id
            0x8000_0001 => e.edx |= (1 << 20) | (1 << 29), // NX, long mode
            0x8000_0007 => {
                e.edx |= 1 << 8; // invariant TSC
                has_power_leaf = true;
            }
            _ => {}
        }
    }
    if !has_power_leaf {
        for e in entries.iter_mut().filter(|e| e.function == 0x8000_0000) {
            e.eax = e.eax.max(0x8000_0007);
        }
        entries.push(KvmCpuidEntry2 { function: 0x8000_0007, edx: 1 << 8, ..Default::default() });
    }
    entries
}

fn code_segment() -> KvmSegment {
    KvmSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x08, type_: 0xB, present: 1, dpl: 0, db: 0, s: 1, l: 1, g: 1, avl: 0, unusable: 0, _padding: 0 }
}

fn data_segment() -> KvmSegment {
    KvmSegment { base: 0, limit: 0xFFFF_FFFF, selector: 0x10, type_: 0x3, present: 1, dpl: 0, db: 1, s: 1, l: 0, g: 1, avl: 0, unusable: 0, _padding: 0 }
}

/// Puts the boot vCPU where a loader leaves a real boot core: 64-bit long mode on the boot
/// page tables, at the kernel's entry with `rdi` = `BootInfo`, interrupts off.
fn setup_boot_vcpu(vcpu_fd: i32, pml4: u64, entry: u64) -> Result<(), String> {
    let mut sregs = KvmSregs::default();
    if unsafe { ioctl(vcpu_fd, KVM_GET_SREGS, &mut sregs as *mut KvmSregs) } < 0 {
        return Err(os_error("KVM_GET_SREGS"));
    }
    sregs.cs = code_segment();
    let data = data_segment();
    (sregs.ds, sregs.es, sregs.fs, sregs.gs, sregs.ss) = (data, data, data, data, data);
    sregs.tr = KvmSegment { base: 0, limit: 0x67, selector: 0x18, type_: 0xB, present: 1, ..Default::default() };
    sregs.ldt = KvmSegment { unusable: 1, ..Default::default() };
    sregs.gdt = KvmDtable { base: BOOT_GDT, limit: 0x27, _padding: [0; 3] };
    sregs.cr3 = pml4;
    sregs.cr4 = 0xA0; // PAE | PGE
    sregs.efer = 0xD00; // LME | LMA | NXE
    sregs.cr0 = 0x8001_0033; // PE | MP | ET | NE | WP | PG
    if unsafe { ioctl(vcpu_fd, KVM_SET_SREGS, &sregs as *const KvmSregs) } < 0 {
        return Err(os_error("KVM_SET_SREGS"));
    }
    let msrs = KvmMsrsBuf::<1> { nmsrs: 1, _pad: 0, entries: [KvmMsrEntry { index: 0x277, _reserved: 0, data: IA32_PAT_MAKEPADOS }] };
    if unsafe { ioctl(vcpu_fd, KVM_SET_MSRS, &msrs as *const KvmMsrsBuf<1>) } != 1 {
        return Err(os_error("KVM_SET_MSRS (IA32_PAT)"));
    }
    // rsp is 8 below the top, as right after a call: the ABI's alignment at function entry.
    let regs = KvmRegs { rip: entry, rsp: VA_BSP_STACK_TOP - 8, rdi: VA_HHDM_BASE + BOOT_DATA, rflags: 0x2, ..Default::default() };
    if unsafe { ioctl(vcpu_fd, KVM_SET_REGS, &regs as *const KvmRegs) } < 0 {
        return Err(os_error("KVM_SET_REGS"));
    }
    Ok(())
}

/// The serial port: transmit goes to stdout (binary OTA acks are picked out and printed as
/// text), receive is fed from a queue that holds the OTA frame to push, if any.
struct Uart16550 {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scratch: u8,
    divisor: [u8; 2],
    rx: VecDeque<u8>,
    /// Handed to the guest when it first raises DTR, i.e. once its driver is listening: the
    /// FIFO reset in a driver's setup would otherwise throw it away.
    push_frame: Option<Vec<u8>>,
    line: Vec<u8>,
    ack: Vec<u8>,
}

impl Uart16550 {
    fn new(push_frame: Option<Vec<u8>>) -> Self {
        Self { ier: 0, lcr: 0, mcr: 0, scratch: 0, divisor: [1, 0], rx: VecDeque::new(), push_frame, line: Vec::new(), ack: Vec::new() }
    }

    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    fn read(&mut self, reg: u16) -> u8 {
        match reg {
            0 if self.dlab() => self.divisor[0],
            0 => self.rx.pop_front().unwrap_or(0),
            1 if self.dlab() => self.divisor[1],
            1 => self.ier,
            2 => 0xC1, // FIFOs on, no interrupt pending
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60 | u8::from(!self.rx.is_empty()), // THRE | TEMT | data ready
            6 => 0xB0,                                  // DCD | DSR | CTS
            _ => self.scratch,
        }
    }

    fn write(&mut self, reg: u16, value: u8) {
        match reg {
            0 if self.dlab() => self.divisor[0] = value,
            0 => self.transmit(value),
            1 if self.dlab() => self.divisor[1] = value,
            1 => self.ier = value,
            2 => {
                if value & 0x02 != 0 {
                    self.rx.clear(); // receive FIFO reset
                }
            }
            3 => self.lcr = value,
            4 => {
                self.mcr = value;
                if value & 0x01 != 0 {
                    if let Some(frame) = self.push_frame.take() {
                        self.rx.extend(frame);
                    }
                }
            }
            7 => self.scratch = value,
            _ => {}
        }
    }

    fn emit(&mut self, byte: u8) {
        self.line.push(byte);
        if byte == b'\n' {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&self.line);
        let _ = out.flush();
        self.line.clear();
    }

    /// Bytes that spell out an `OtaAck` are held back and reported as a line; everything else
    /// passes straight through.
    fn transmit(&mut self, byte: u8) {
        self.ack.push(byte);
        if self.ack.len() <= OTA_ACK_MAGIC.len() {
            if self.ack[..] != OTA_ACK_MAGIC[..self.ack.len()] {
                let held = std::mem::take(&mut self.ack);
                let last = held.len() - 1;
                held[..last].iter().for_each(|&b| self.emit(b));
                // The byte that broke the match may itself start one.
                if held[last] == OTA_ACK_MAGIC[0] && last != 0 {
                    self.ack.push(held[last]);
                } else {
                    self.emit(held[last]);
                }
            }
            return;
        }
        if self.ack.len() < OTA_ACK_LEN {
            return;
        }
        let frame: [u8; OTA_ACK_LEN] = self.ack[..].try_into().unwrap_or([0; OTA_ACK_LEN]);
        self.ack.clear();
        self.flush();
        match OtaAck::from_bytes(&frame) {
            Some(ack) => println!("[makepad-kvm] ota_ack seq={} status={} epoch={} detail={}", ack.seq, ack.status, ack.boot_epoch, ack.detail),
            None => println!("[makepad-kvm] ota_ack with a bad checksum: {frame:02x?}"),
        }
    }
}

struct Vcpu {
    fd: i32,
    run: *mut KvmRun,
    thread: AtomicU64, // pthread id once its thread runs
}

// `run` is the vCPU's shared page: its own thread reads exits from it, any thread may set
// `immediate_exit` to kick it.
unsafe impl Send for Vcpu {}
unsafe impl Sync for Vcpu {}

struct Machine {
    vcpus: Vec<Vcpu>,
    uart: Mutex<Uart16550>,
    stopping: AtomicBool,
    exit_code: AtomicI32, // -1 until something ends the run
    vm_fd: i32,
    ram: GuestRam,
    blk: Option<BlkDevice>,
    net: Mutex<NetDevice>,
    input: Mutex<InputDevice>,
    bridge: Bridge,
    mock_nv: Option<MockNv>,
    mock_pci_gpu: Option<MockAssignment>,
    mock_r8125: Option<MockNic>,
    mock_nvme: Option<MockSsd>,
    mock_xhci: Option<MockUsb>,
    no_serial: bool,
    expect_reboot: bool,
}

impl Machine {
    /// Ends the run; the first reason given is the one that counts. Every vCPU thread is
    /// kicked out of `KVM_RUN`, whether it is running guest code, halted or still waiting for
    /// its SIPI.
    fn stop(&self, code: i32) {
        let _ = self.exit_code.compare_exchange(-1, code, Ordering::AcqRel, Ordering::Acquire);
        self.stopping.store(true, Ordering::Release);
        if let Some(blk) = &self.blk {
            blk.stop();
        }
        for vcpu in &self.vcpus {
            unsafe { (&raw mut (*vcpu.run).immediate_exit).write_volatile(1) };
            let thread = vcpu.thread.load(Ordering::Acquire);
            if thread != 0 {
                unsafe { pthread_kill(thread, SIGUSR1) };
            }
        }
    }

    /// One edge on interrupt line `gsi`: up, then down. The kernel programs its lines
    /// edge-triggered; an edge on a line it has masked is lost, which its drivers allow for.
    fn pulse_irq(&self, gsi: u32) {
        for level in [1, 0] {
            let line = KvmIrqLevel { irq: gsi, level };
            if unsafe { ioctl(self.vm_fd, KVM_IRQ_LINE, &line as *const KvmIrqLevel) } < 0 {
                eprintln!("[makepad-kvm] KVM_IRQ_LINE {gsi}: {}", std::io::Error::last_os_error());
            }
        }
    }

    /// Hands the network device one frame for the guest: the mock NIC when the machine has
    /// it (it raises its own interrupt message), else the VirtIO device.
    fn deliver_to_guest(&self, frame: Vec<u8>) {
        if let Some(nic) = &self.mock_r8125 {
            nic.deliver(frame);
        } else if self.net.lock().is_ok_and(|mut net| net.deliver(frame, &self.ram)) {
            self.pulse_irq(VIRTIO_NET_GSI);
        }
    }

    /// Frames the guest sent go to the bridge; the gateway's own answers go back in. Called
    /// outside the network device's lock.
    fn forward_from_guest(&self, sent: Vec<Vec<u8>>) {
        let mut replies = Vec::new();
        for frame in sent {
            self.bridge.from_guest(&frame, &mut replies);
        }
        for reply in replies {
            self.deliver_to_guest(reply);
        }
    }

    /// Hands the input device one event for the guest.
    fn deliver_input(&self, event: VirtioInputEvent) {
        if self.input.lock().is_ok_and(|mut input| input.deliver_event(event, &self.ram)) {
            self.pulse_irq(VIRTIO_INPUT_GSI);
        }
    }

    /// A guest access to a VirtIO register page or a mock PCIe device. False when the address
    /// is no device's. The NIC's, the SSD's and the USB controller's own configuration pages
    /// and BARs come first; the rest of the ECAM window is the GPU's bus when the machine has
    /// it, and empty otherwise.
    fn handle_mmio(&self, run: *mut KvmRun) -> bool {
        let exit = unsafe { (run as *mut u8).add(KVM_RUN_UNION_OFFSET) as *mut KvmRunMmio };
        let mmio = unsafe { exit.read() };
        let pcie = self.mock_nv.is_some() || self.mock_pci_gpu.is_some() || self.mock_r8125.is_some()
            || self.mock_nvme.is_some() || self.mock_xhci.is_some();
        if pcie {
            let (addr, is_write) = (mmio.phys_addr, mmio.is_write != 0);
            let mut data = mmio.data;
            let len = (mmio.len as usize).min(8);
            let mut sent = Vec::new();
            let mut ours = self.mock_r8125.as_ref().is_some_and(|nic| nic.mmio(addr, is_write, &mut data[..len], &mut sent))
                || self.mock_nvme.as_ref().is_some_and(|ssd| ssd.mmio(addr, is_write, &mut data[..len]))
                || self.mock_xhci.as_ref().is_some_and(|usb| usb.mmio(addr, is_write, &mut data[..len]))
                || self.mock_pci_gpu.as_ref().is_some_and(|gpu| gpu.mmio(addr, is_write, &mut data[..len]))
                || self.mock_nv.as_ref().is_some_and(|nv| nv.mmio(addr, is_write, &mut data[..len]));
            // No function answers elsewhere on the bus: reads give all ones, writes are lost.
            if !ours && self.mock_nv.is_none() && addr.checked_sub(mock_nv::ECAM_PHYS).is_some_and(|off| off < mock_nv::ECAM_LEN) {
                data[..len].fill(0xFF);
                ours = true;
            }
            if ours {
                if !is_write {
                    unsafe { (&raw mut (*exit).data).write(data) };
                }
                self.forward_from_guest(sent);
                return true;
            }
        }
        // No TPM device is attached to this monitor: its conventional locality window floats
        // all ones on reads and drops writes, matching hardware without a TPM.
        const TPM_WINDOW_PHYS: u64 = 0xFED4_0000;
        const TPM_WINDOW_LEN: u64 = 0x5000;
        if mmio.phys_addr.checked_sub(TPM_WINDOW_PHYS).is_some_and(|off| off < TPM_WINDOW_LEN) {
            if mmio.is_write == 0 {
                let mut data = [0u8; 8];
                let len = (mmio.len as usize).min(8);
                data[..len].fill(0xFF);
                unsafe { (&raw mut (*exit).data).write(data) };
            }
            return true;
        }
        let Some(at) = mmio.phys_addr.checked_sub(VIRTIO_MMIO_BLK_PHYS).filter(|&at| at < VIRTIO_SLOTS * VIRTIO_MMIO_SLOT_LEN) else {
            return false;
        };
        let (slot, offset) = (at / VIRTIO_MMIO_SLOT_LEN, at % VIRTIO_MMIO_SLOT_LEN);
        let len = (mmio.len as usize).min(8);
        if mmio.is_write != 0 {
            let mut bytes = [0u8; 8];
            bytes[..len].copy_from_slice(&mmio.data[..len]);
            let value = u64::from_le_bytes(bytes);
            match slot {
                0 => {
                    if let Some(blk) = &self.blk {
                        blk.write(offset, len, value);
                    }
                }
                1 => {
                    let mut sent = Vec::new();
                    if self.net.lock().is_ok_and(|mut net| net.write(offset, len, value, &self.ram, &mut sent)) {
                        self.pulse_irq(VIRTIO_NET_GSI);
                    }
                    self.forward_from_guest(sent);
                }
                _ => {
                    // Events that waited for the buffers the driver just put out go in now.
                    if self.input.lock().is_ok_and(|mut input| input.write(offset, len, value, &self.ram)) {
                        self.pulse_irq(VIRTIO_INPUT_GSI);
                    }
                }
            }
        } else {
            let value = match slot {
                0 => self.blk.as_ref().map_or(0, |blk| blk.read(offset, len)),
                1 => self.net.lock().map_or(0, |net| net.read(offset, len)),
                _ => self.input.lock().map_or(0, |input| input.read(offset, len)),
            };
            unsafe { (&raw mut (*exit).data).write(value.to_le_bytes()) };
        }
        true
    }

    fn io_in(&self, port: u16) -> u8 {
        match port {
            // No UART: the port floats, as on a board without one.
            COM1..=0x3FF if self.no_serial => 0xFF,
            COM1..=0x3FF => self.uart.lock().map_or(0xFF, |mut uart| uart.read(port - COM1)),
            _ => 0xFF,
        }
    }

    fn io_out(&self, port: u16, value: u8) {
        match port {
            COM1..=0x3FF if self.no_serial => {}
            COM1..=0x3FF => {
                if let Ok(mut uart) = self.uart.lock() {
                    uart.write(port - COM1, value);
                }
            }
            EXIT_PORT if value == EXIT_PASS => self.stop(0),
            EXIT_PORT if value == EXIT_FAIL => self.stop(1),
            0xCF9 if value & 0x06 == 0x06 => {
                if let Ok(mut uart) = self.uart.lock() {
                    uart.flush();
                }
                println!("[makepad-kvm] guest hardware reboot (port 0xCF9={value:#04x})");
                self.stop(if self.expect_reboot { 0 } else { 1 });
            }
            _ => {}
        }
    }

    fn print_registers(&self, id: usize) {
        let segment = |name: &str, s: &KvmSegment| {
            format!(
                "{name}={:#x}(base={:#x} limit={:#x} type={:#x} p={} dpl={} db={} s={} l={} g={} avl={} unusable={})",
                s.selector, s.base, s.limit, s.type_, s.present, s.dpl, s.db, s.s, s.l, s.g, s.avl, s.unusable
            )
        };
        let vcpu = &self.vcpus[id];
        let (mut regs, mut sregs) = (KvmRegs::default(), KvmSregs::default());
        unsafe {
            ioctl(vcpu.fd, KVM_GET_REGS, &mut regs as *mut KvmRegs);
            ioctl(vcpu.fd, KVM_GET_SREGS, &mut sregs as *mut KvmSregs);
        }
        eprintln!(
            "[makepad-kvm] vcpu {id}: rip={:#018x} rsp={:#018x} rflags={:#x} cr0={:#x} cr2={:#018x} cr3={:#x} cr4={:#x} cr8={:#x} efer={:#x} apic_base={:#x}",
            regs.rip, regs.rsp, regs.rflags, sregs.cr0, sregs.cr2, sregs.cr3, sregs.cr4, sregs.cr8, sregs.efer, sregs.apic_base
        );
        eprintln!(
            "[makepad-kvm] vcpu {id}: rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}",
            regs.rax, regs.rbx, regs.rcx, regs.rdx, regs.rsi, regs.rdi, regs.rbp, regs.r8, regs.r9, regs.r10, regs.r11, regs.r12, regs.r13, regs.r14, regs.r15
        );
        eprintln!(
            "[makepad-kvm] vcpu {id}: {} {} {} gdt={:#x}/{:#x} idt={:#x}/{:#x} pending={:x?}",
            segment("cs", &sregs.cs),
            segment("ss", &sregs.ss),
            segment("tr", &sregs.tr),
            sregs.gdt.base,
            sregs.gdt.limit,
            sregs.idt.base,
            sregs.idt.limit,
            sregs.interrupt_bitmap
        );
    }

    fn handle_io(&self, run: *mut KvmRun) {
        let io = unsafe { ((run as *const u8).add(KVM_RUN_UNION_OFFSET) as *const KvmRunIo).read() };
        let size = usize::from(io.size);
        let data = unsafe { core::slice::from_raw_parts_mut((run as *mut u8).add(io.data_offset as usize), size * io.count as usize) };
        for item in data.chunks_exact_mut(size) {
            match io.direction {
                KVM_EXIT_IO_OUT => self.io_out(io.port, item[0]),
                _ => {
                    debug_assert_eq!(io.direction, KVM_EXIT_IO_IN);
                    item.fill(0xFF);
                    item[0] = self.io_in(io.port);
                }
            }
        }
    }

    fn vcpu_loop(&self, id: usize) {
        let vcpu = &self.vcpus[id];
        vcpu.thread.store(unsafe { pthread_self() }, Ordering::Release);
        while !self.stopping.load(Ordering::Acquire) {
            if unsafe { ioctl(vcpu.fd, KVM_RUN, 0) } < 0 {
                match errno() {
                    EINTR | EAGAIN => continue,
                    e => {
                        eprintln!("[makepad-kvm] vcpu {id}: KVM_RUN failed, errno {e}");
                        self.stop(1);
                        break;
                    }
                }
            }
            let reason = unsafe { (*vcpu.run).exit_reason };
            match reason {
                KVM_EXIT_IO => self.handle_io(vcpu.run),
                KVM_EXIT_MMIO if self.handle_mmio(vcpu.run) => {}
                KVM_EXIT_INTR => {}
                _ => {
                    let detail = unsafe { (vcpu.run as *const u8).add(KVM_RUN_UNION_OFFSET) };
                    let what = match reason {
                        KVM_EXIT_HLT => "halted with interrupts off".to_string(),
                        KVM_EXIT_SHUTDOWN => "triple fault".to_string(),
                        KVM_EXIT_MMIO => format!("MMIO at an address with no device: {:#x}", unsafe { (detail as *const u64).read() }),
                        KVM_EXIT_FAIL_ENTRY => {
                            let f = unsafe { (detail as *const KvmRunFailEntry).read() };
                            format!("VM entry failed, hardware reason {:#x} on host cpu {}", f.reason, f.cpu)
                        }
                        KVM_EXIT_INTERNAL_ERROR => {
                            let e = unsafe { (detail as *const KvmRunInternal).read() };
                            format!("KVM internal error {} {:x?}", e.suberror, &e.data[..(e.ndata as usize).min(16)])
                        }
                        other => format!("unexpected exit reason {other}"),
                    };
                    if let Ok(mut uart) = self.uart.lock() {
                        uart.flush();
                    }
                    eprintln!("[makepad-kvm] vcpu {id}: {what}");
                    self.stop(1);
                }
            }
        }
        // A run that did not end in PASS: say where every vCPU was.
        if self.exit_code.load(Ordering::Acquire) != 0 {
            self.print_registers(id);
        }
    }
}

extern "C" fn on_kick(_signal: i32) {}

fn write_ppm(path: &str, fb: &[u8]) -> Result<(), String> {
    let pixels = (FB_WIDTH * FB_HEIGHT) as usize;
    let mut out = Vec::with_capacity(16 + pixels * 3);
    out.extend_from_slice(format!("P6\n{FB_WIDTH} {FB_HEIGHT}\n255\n").as_bytes());
    for bgrx in fb[..pixels * 4].chunks_exact(4) {
        out.extend_from_slice(&[bgrx[2], bgrx[1], bgrx[0]]);
    }
    std::fs::write(path, out).map_err(|e| format!("{path}: {e}"))
}

pub fn run(config: &Config) -> Result<i32, String> {
    let started = Instant::now();
    let ram_bytes = config.mem_mb.checked_mul(1 << 20).ok_or("--mem-mb overflows a physical address")?;
    let kernel = std::fs::read(&config.kernel).map_err(|e| format!("{}: {e}", config.kernel))?;
    let initrd = match &config.initrd {
        Some(path) => Some(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?),
        None => None,
    };
    let ram_store = match &config.ram_store {
        Some(path) => {
            let image = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            if image.is_empty() || image.len() % STORE_BLOCK_SIZE != 0 || image.len() as u64 > ram_bytes / 2 {
                return Err(format!("--ram-store {path}: {} bytes is not whole 4 KiB blocks that fit in half of guest RAM", image.len()));
            }
            println!("[makepad-kvm] store image {path}: {} KiB in RAM", image.len() >> 10);
            Some(image)
        }
        None => None,
    };
    if config.baremetal_sim {
        let threads = config.threads_per_core() as usize;
        println!(
            "[makepad-kvm] bare-metal machine: {} cores of {threads} thread{}, no VirtIO devices, {}",
            config.cpus / threads,
            if threads == 1 { "" } else { "s" },
            if config.no_serial { "no serial port" } else { "COM1" }
        );
    }
    // The kernel to hot-swap to travels as one OTA frame on the serial line.
    let push_frame = match &config.kexec_elf {
        Some(path) => {
            let elf = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            let mut frame = OtaHeader::for_payload(PushKind::KernelKexec, OTA_FLAG_EXPECT_ACK, 1, &elf).to_bytes().to_vec();
            frame.extend_from_slice(&elf);
            Some(frame)
        }
        None => None,
    };

    // The order below is the order KVM wants: irqchip before PIT and before any vCPU.
    let kvm = OpenOptions::new().read(true).write(true).open("/dev/kvm").map_err(|e| format!("/dev/kvm: {e}"))?;
    let kvm_fd = kvm.as_raw_fd();
    let version = unsafe { ioctl(kvm_fd, KVM_GET_API_VERSION, 0) };
    if version != KVM_API_VERSION {
        return Err(format!("KVM API version {version}, expected {KVM_API_VERSION}"));
    }
    let vm_fd = unsafe { ioctl(kvm_fd, KVM_CREATE_VM, 0) };
    if vm_fd < 0 {
        return Err(os_error("KVM_CREATE_VM"));
    }
    if unsafe { ioctl(vm_fd, KVM_SET_IDENTITY_MAP_ADDR, &KVM_IDENTITY_MAP as *const u64) } < 0 {
        return Err(os_error("KVM_SET_IDENTITY_MAP_ADDR"));
    }
    if unsafe { ioctl(vm_fd, KVM_SET_TSS_ADDR, KVM_TSS) } < 0 {
        return Err(os_error("KVM_SET_TSS_ADDR"));
    }
    if unsafe { ioctl(vm_fd, KVM_CREATE_IRQCHIP, 0) } < 0 {
        return Err(os_error("KVM_CREATE_IRQCHIP"));
    }
    let pit = KvmPitConfig { flags: KVM_PIT_SPEAKER_DUMMY, pad: [0; 15] };
    if unsafe { ioctl(vm_fd, KVM_CREATE_PIT2, &pit as *const KvmPitConfig) } < 0 {
        return Err(os_error("KVM_CREATE_PIT2"));
    }

    // The disk comes first: its boot-slot record decides what the kernel is told.
    let mut boot = BootChoice { slot: SLOT_A, flags: 0, devices: [VirtioMmioDesc::ABSENT; MAX_VIRTIO_MMIO] };
    let mut device_count = 0;
    let mut add_device = |phys_base, gsi, device_id| {
        boot.devices[device_count] = VirtioMmioDesc { phys_base, gsi, device_id };
        device_count += 1;
    };
    let disk = match &config.disk {
        Some(path) => {
            let disk = DiskFile::open(path)?;
            println!("[makepad-kvm] disk {path}: {} MiB", disk.block_count() >> 8);
            add_device(VIRTIO_MMIO_BLK_PHYS, VIRTIO_BLK_GSI, VIRTIO_ID_BLK);
            Some(disk)
        }
        None => None,
    };
    // With the mock NIC the kernel finds its network device on the PCIe bus. A bare-metal
    // machine has no VirtIO device at all.
    if !config.mock_r8125 && !config.baremetal_sim {
        add_device(VIRTIO_MMIO_NET_PHYS, VIRTIO_NET_GSI, VIRTIO_ID_NET);
    }
    if !config.baremetal_sim {
        add_device(VIRTIO_MMIO_INPUT_PHYS, VIRTIO_INPUT_GSI, VIRTIO_ID_INPUT);
    }
    let mut disk = disk;
    if let Some(disk) = &mut disk {
        (boot.slot, boot.flags) = choose_boot_slot(disk)?;
    }
    let bridge = Bridge::new(&config.udp_fwd, &config.tcp_fwd, &config.tcp_out)?;
    for (host_port, guest_port) in &config.udp_fwd {
        println!("[makepad-kvm] udp 127.0.0.1:{host_port} -> guest port {guest_port}");
    }
    for (bind_ip, host_port, guest_port) in &config.tcp_fwd {
        println!("[makepad-kvm] tcp {bind_ip}:{host_port} -> guest port {guest_port}");
    }
    for port in &config.tcp_out {
        println!("[makepad-kvm] tcp guest -> gateway port {port} -> 127.0.0.1:{port}");
    }
    let input_socket = match config.input_udp {
        Some(port) => {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("--input-udp {port}: {e}"))?;
            // So the thread waiting here notices the end of the run.
            socket.set_read_timeout(Some(Duration::from_millis(100))).map_err(|e| format!("--input-udp {port}: {e}"))?;
            println!("[makepad-kvm] input events on udp 127.0.0.1:{port}");
            Some(socket)
        }
        None => None,
    };

    let host_cpuid = supported_cpuid(kvm_fd)?;
    let phys_bits = host_cpuid.iter().find(|e| e.function == 0x8000_0008).map_or(36, |e| e.eax & 0xff);
    let layout = RamLayout::new(ram_bytes, config.pcie(), config.mock_nv, phys_bits)?;
    let ram = Mapping::new(layout.low as usize)?;
    let high_ram = (layout.high != 0).then(|| Mapping::new(layout.high as usize)).transpose()?;
    let high = high_ram.as_ref().map(|mem| (layout.high_base, mem));
    let guest_ram = ram.device_view(high);
    let fb = Mapping::new(FB_SLOT_LEN)?;
    let vram = if config.mock_nv { Some(Mapping::new(mock_nv::VRAM_LEN)?) } else { None };
    let mut slots = vec![(&ram, 0), (&fb, FB_PHYS)];
    if let Some(vram) = &vram {
        slots.push((vram, mock_nv::BAR1_PHYS));
    }
    if let Some((base, mem)) = high {
        slots.push((mem, base));
    }
    for (slot, (mapping, guest_phys)) in slots.into_iter().enumerate() {
        let region =
            KvmUserspaceMemoryRegion { slot: slot as u32, flags: 0, guest_phys_addr: guest_phys, memory_size: mapping.len as u64, userspace_addr: mapping.ptr as u64 };
        if unsafe { ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region as *const KvmUserspaceMemoryRegion) } < 0 {
            return Err(os_error("KVM_SET_USER_MEMORY_REGION"));
        }
    }
    let entry = build_guest(&ram, high, &kernel, initrd.as_deref(), ram_store.as_deref(), config, &boot)?;

    let run_size = unsafe { ioctl(kvm_fd, KVM_GET_VCPU_MMAP_SIZE, 0) };
    if run_size <= 0 {
        return Err(os_error("KVM_GET_VCPU_MMAP_SIZE"));
    }
    let mut vcpus = Vec::new();
    for id in 0..config.cpus {
        let fd = unsafe { ioctl(vm_fd, KVM_CREATE_VCPU, id as u64) };
        if fd < 0 {
            return Err(os_error("KVM_CREATE_VCPU"));
        }
        let run = unsafe { mmap(core::ptr::null_mut(), run_size as usize, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) };
        if run == MAP_FAILED {
            return Err(os_error("mmap of kvm_run"));
        }
        let entries = cpuid_for(&host_cpuid, id as u32, config.cpus as u32, config.threads_per_core());
        let mut cpuid = KvmCpuid2Buf::<256>::boxed();
        if entries.len() > cpuid.entries.len() {
            return Err(format!("{} CPUID entries do not fit", entries.len()));
        }
        cpuid.nent = entries.len() as u32;
        cpuid.entries[..entries.len()].copy_from_slice(&entries);
        if unsafe { ioctl(fd, KVM_SET_CPUID2, &*cpuid as *const KvmCpuid2Buf<256>) } < 0 {
            return Err(os_error("KVM_SET_CPUID2"));
        }
        if id == 0 {
            setup_boot_vcpu(fd, PT_POOL, entry)?;
        } else {
            // Not started: it sleeps in KVM_RUN until the boot core sends INIT and SIPI, and
            // then begins in real mode at the SIPI vector, as on hardware.
            let state = KvmMpState { mp_state: KVM_MP_STATE_UNINITIALIZED };
            if unsafe { ioctl(fd, KVM_SET_MP_STATE, &state as *const KvmMpState) } < 0 {
                return Err(os_error("KVM_SET_MP_STATE"));
            }
        }
        vcpus.push(Vcpu { fd, run: run as *mut KvmRun, thread: AtomicU64::new(0) });
    }

    // A signal that does nothing but interrupt KVM_RUN.
    let action = SigAction { handler: on_kick as extern "C" fn(i32) as usize, mask: [0; 16], flags: 0, restorer: 0 };
    if unsafe { sigaction(SIGUSR1, &action, core::ptr::null_mut()) } < 0 {
        return Err(os_error("sigaction"));
    }

    let machine = Machine {
        vcpus,
        uart: Mutex::new(Uart16550::new(push_frame)),
        stopping: AtomicBool::new(false),
        exit_code: AtomicI32::new(-1),
        vm_fd,
        ram: guest_ram,
        blk: disk.as_ref().map(|disk| BlkDevice::new(disk.len_bytes())),
        net: Mutex::new(NetDevice::new(NET_GUEST_MAC)),
        input: Mutex::new(InputDevice::new()),
        bridge,
        mock_pci_gpu: config.mock_pci_gpu.then(|| MockAssignment::new(guest_ram, vm_fd)),
        mock_nv: vram.as_ref().map(|vram| MockNv::new(guest_ram, fb.device_view(None),
            vram.device_view(None), vm_fd, config.display_case)).transpose()?,
        mock_r8125: config.mock_r8125.then(|| MockNic::new(NET_GUEST_MAC, guest_ram, vm_fd, config.mock_r8125_link_ms)),
        mock_nvme: match &config.mock_nvme {
            Some(path) => Some(MockSsd::open(path, guest_ram, vm_fd)?),
            None => None,
        },
        mock_xhci: config.mock_xhci.then(|| MockUsb::new(guest_ram, vm_fd)),
        no_serial: config.no_serial,
        expect_reboot: config.expect_reboot,
    };
    let deadline = started + Duration::from_secs(config.timeout_secs);
    std::thread::scope(|scope| {
        if let (Some(blk), Some(disk)) = (&machine.blk, disk) {
            let machine = &machine;
            scope.spawn(move || blk.run(&machine.ram, disk, || machine.pulse_irq(VIRTIO_BLK_GSI)));
        }
        for id in 0..machine.vcpus.len() {
            let machine = &machine;
            scope.spawn(move || machine.vcpu_loop(id));
        }
        // One thread per forwarded port: it sleeps in the socket until a datagram comes.
        for index in 0..machine.bridge.forward_count() {
            let machine = &machine;
            scope.spawn(move || {
                while !machine.stopping.load(Ordering::Acquire) {
                    if let Some(frame) = machine.bridge.recv_host(index) {
                        machine.deliver_to_guest(frame);
                    }
                }
            });
        }
        // The mock NIC's PHY: its link comes up by itself when the negotiation's time has
        // passed, whether or not the guest touches the NIC meanwhile.
        if let Some(nic) = machine.mock_r8125.as_ref().filter(|_| config.mock_r8125_link_ms != 0) {
            let machine = &machine;
            scope.spawn(move || {
                while !machine.stopping.load(Ordering::Acquire) {
                    nic.tick();
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
        }
        // TCP: one thread carries bytes between host sockets and the gateway's connections
        // and runs their timers. It looks every millisecond while connections are busy and
        // ten times a second when none is; without a TCP flag it is not started at all.
        if machine.bridge.tcp_enabled() {
            let machine = &machine;
            scope.spawn(move || {
                let mut frames = Vec::new();
                let mut idle_rounds = 0u32;
                while !machine.stopping.load(Ordering::Acquire) {
                    let busy = machine.bridge.tcp_pump(&mut frames);
                    for frame in frames.drain(..) {
                        machine.deliver_to_guest(frame);
                    }
                    idle_rounds = if busy { 0 } else { idle_rounds.saturating_add(1) };
                    if idle_rounds > 0 {
                        std::thread::sleep(Duration::from_micros(if idle_rounds < 2000 { 500 } else { 5000 }));
                    }
                }
            });
        }
        // Input: each datagram is whole 8-byte events (type, code, value; little-endian), as
        // virtio-input carries them. A tail that is no whole event is dropped and said so.
        if let Some(socket) = &input_socket {
            let machine = &machine;
            scope.spawn(move || {
                let mut datagram = [0u8; 8 * 512];
                while !machine.stopping.load(Ordering::Acquire) {
                    let Ok((len, peer)) = socket.recv_from(&mut datagram) else { continue };
                    if len % 8 != 0 {
                        eprintln!("[makepad-kvm] input-udp: {} stray bytes after the last whole event from {peer}; dropped", len % 8);
                    }
                    for event in datagram[..len].chunks_exact(8) {
                        machine.deliver_input(VirtioInputEvent::from_le_bytes([event[0], event[1], event[2], event[3], event[4], event[5], event[6], event[7]]));
                    }
                }
            });
        }
        scope.spawn(|| {
            while !machine.stopping.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    if let Ok(mut uart) = machine.uart.lock() {
                        uart.flush();
                    }
                    eprintln!("[makepad-kvm] TIMEOUT after {} s", config.timeout_secs);
                    machine.stop(2);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    });
    if let Ok(mut uart) = machine.uart.lock() {
        uart.flush();
    }
    for vcpu in &machine.vcpus {
        unsafe { munmap(vcpu.run.cast(), run_size as usize) };
    }

    // What a mock device saw that a driver must never do fails the run, whatever the kernel
    // said about itself.
    let mut violations = 0u32;
    if let Some(gpu) = &machine.mock_pci_gpu {
        let (line, clean) = gpu.report();
        eprintln!("[makepad-kvm] mock-pci-gpu: {line}");
        violations += u32::from(!clean);
    }
    if let Some(nic) = &machine.mock_r8125 {
        let stats = nic.stats();
        eprintln!(
            "[makepad-kvm] mock-r8125: tx_frames={} rx_frames={} rx_dropped={} msi={} autoneg_restarts={} link_changes={} rx_while_off={} dma_writes_while_off={} no_link={}",
            stats.tx_frames, stats.rx_frames, stats.rx_dropped, stats.msis, stats.autoneg_restarts, stats.link_changes, stats.rx_while_off, stats.dma_writes_while_off, stats.no_link
        );
        violations += u32::from(stats.dma_writes_while_off != 0);
    }
    if let Some(ssd) = &machine.mock_nvme {
        let (line, clean) = ssd.report();
        eprintln!("[makepad-kvm] mock-nvme: {line}");
        violations += u32::from(!clean);
    }
    if let Some(usb) = &machine.mock_xhci {
        let (line, clean) = usb.report();
        eprintln!("[makepad-kvm] mock-xhci: {line}");
        violations += u32::from(!clean);
    }
    if let Some(path) = &config.dump_fb {
        if let Some(nv) = &machine.mock_nv {
            write_ppm(path, &nv.scanout()?)?;
        } else {
            write_ppm(path, fb.bytes())?;
        }
    }
    let code = match machine.exit_code.load(Ordering::Acquire) {
        -1 => 1,
        0 if violations != 0 => {
            eprintln!("[makepad-kvm] FAIL: {violations} mock device(s) saw what a driver must never do (the lines above)");
            1
        }
        code => code,
    };
    eprintln!("[makepad-kvm] exit {code} after {} ms ({} vCPUs, {} MiB)", started.elapsed().as_millis(), config.cpus, config.mem_mb);
    Ok(code)
}
