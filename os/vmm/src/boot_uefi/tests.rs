use super::*;
use crate::acpi::tests::link;
use crate::boot_linux::tests::bzimage;
use crate::cow_block::RamDelta;
use crate::e1000e::tests::{frame, Raw, Wire, MAC};
use crate::fw_cfg::{tests as fw_cfg_tests, DATA_PORT, DMA_PORT};
use crate::gop::tests::mode_set;
use crate::gop::FRAMEBUFFER_SIZE;
use crate::hyperv::tests::{manual_tsc, TSC_HZ};
use crate::machine::{LinuxVmConfig, VcpuStep};
use crate::nvme::tests::{config, overlay, Driver};
use crate::pflash::BLOCK;
use crate::pci::assigned::tests::{card, card_with, Hardware};
use crate::pci::{PciHost, PCI_WINDOW};
use crate::rtc::RTC_PORT;
use crate::test_bus::{shared_disk, GuestBus, SharedDisk};
use crate::vgpt::tests::host_disk;
use crate::vtpm::tests::counting;
use crate::{MockHypervisor, RamBacking};
use makepad_os_core::acpi::find_sdt;
use makepad_os_core::hv::{HvBackendKind, HV_FEAT_UNRESTRICTED_GUEST, VcpuExitReason, VcpuRunState, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_READONLY_ROM, VM_MEM_WRITE};
use std::collections::BTreeMap;
use std::sync::Mutex;

const RAM: u64 = 256 << 20;
const CODE_LEN: usize = 64 << 10;
const VARIABLES_LEN: usize = 16 << 10;
const VARIABLES: u64 = FLASH_END - (CODE_LEN + VARIABLES_LEN) as u64;
/// Where OVMF moves the window.
const ECAM: u64 = 0xE000_0000;
const NVME: u32 = 2;
const NIC: u32 = 3;
const DISPLAY: u32 = 4;
const NVME_VERSION: u64 = 8;

/// Code that only a test looks at, with a jump at the reset vector.
fn code() -> Vec<u8> {
    let mut code: Vec<u8> = (0..CODE_LEN).map(|n| (n / 251) as u8).collect();
    code[CODE_LEN - 16..].copy_from_slice(&[0xE9, 0xD0, 0xFF, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]);
    code
}

fn variables() -> Vec<u8> {
    let mut variables = vec![0xFF; VARIABLES_LEN];
    variables[..8].copy_from_slice(b"VARIABLE");
    variables
}

fn spec(code: &[u8]) -> FirmwareSpec<'_> {
    let system = System { manufacturer: "Maker".into(), product: "Model".into(), version: "1".into(), serial: "S-1".into(), uuid: *b"0123456789abcdef" };
    FirmwareSpec { ram_bytes: RAM, vcpu_count: 2, code, variables: variables(), system }
}

fn inbox(disk: &SharedDisk, wire: &Arc<Mutex<Wire>>) -> InboxDevices {
    InboxDevices {
        disk: Some((config(), overlay(disk, RamDelta::new(1 << 20)))),
        network: Some((MAC, Box::new(wire.clone()))),
        hyperv: Some(manual_tsc(TSC_HZ).0),
        tpm: Some(counting(1)),
        rtc: Some(Arc::new(|| 1_800_014_400)),
    }
}

fn exit(reason: VcpuExitReason, at: u64, size: u8, data: u64) -> VcpuRunState {
    VcpuRunState { exit_reason: reason as u32, gpa_or_port: at, access_size: size, data, ..VcpuRunState::default() }
}

/// A machine whose first vCPU does what a test says, one exit at a time.
struct Guest {
    hv: MockHypervisor,
    m: LinuxMachine,
    disk: SharedDisk,
    wire: Arc<Mutex<Wire>>,
}

impl Guest {
    fn new() -> Self {
        Self::on(MockHypervisor::new(2))
    }

    fn on(mut hv: MockHypervisor) -> Self {
        let (disk, wire) = (shared_disk(host_disk(512)), Arc::default());
        let m = WindowsMachine::new(&mut hv, spec(&code()), inbox(&disk, &wire), Arc::default()).unwrap().machine;
        Self { hv, m, disk, wire }
    }

    /// A machine with the same devices that starts a kernel.
    fn without_firmware() -> Self {
        let mut hv = MockHypervisor::new(2);
        let (disk, wire) = (shared_disk(host_disk(512)), Arc::default());
        let cfg = LinuxVmConfig { ram_bytes: RAM, vcpu_count: 2, enable_console: false, ..Default::default() };
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        m.attach_inbox(&mut hv, inbox(&disk, &wire)).unwrap();
        Self { hv, m, disk, wire }
    }

    /// The memory BARs of the disk, the network and the screen, as the machine made them.
    fn default_bars(&mut self) -> Vec<Range<u64>> {
        [(NVME, 0x10, 0x4000), (NIC, 0x10, 128 << 10), (NIC, 0x1C, 0x4000), (DISPLAY, 0x10, FRAMEBUFFER_SIZE)].map(|(device, reg, size)| {
            let base = u64::from(self.config(device, reg, None) & !15);
            base..base + size
        }).into()
    }

    fn step(&mut self, exit: VcpuRunState) {
        self.hv.push_exit(0, exit);
        assert_eq!(self.m.run_vcpu_once(&mut self.hv, 0, 0).unwrap(), VcpuStep::Continue);
    }

    /// What the vCPU gets for `exit` when it runs again.
    fn answer(&mut self, exit_: VcpuRunState) -> u64 {
        self.step(exit_);
        self.step(exit(VcpuExitReason::IrqWindowOpen, 0, 0, 0));
        let entry = self.hv.vcpus[0].entries.last().unwrap();
        assert_eq!(entry.complete_pending, 1);
        entry.data
    }

    fn port(&mut self, port: u16, size: u8, value: Option<u32>) -> u32 {
        match value {
            Some(value) => {
                self.step(exit(VcpuExitReason::IoOut, port.into(), size, value.into()));
                0
            }
            None => self.answer(exit(VcpuExitReason::IoIn, port.into(), size, 0)) as u32,
        }
    }

    fn read(&mut self, gpa: u64, size: u8) -> u64 {
        self.answer(exit(VcpuExitReason::MmioRead, gpa, size, 0))
    }

    fn write(&mut self, gpa: u64, size: u8, value: u64) {
        self.step(exit(VcpuExitReason::MmioWrite, gpa, size, value));
    }

    fn config(&mut self, device: u32, reg: u32, value: Option<u32>) -> u32 {
        self.port(0xCF8, 4, Some(1 << 31 | device << 11 | reg));
        self.port(0xCFC, 4, value)
    }

    fn file(&mut self, name: &str) -> Vec<u8> {
        let mut port = |port, size, value| self.port(port, size, value);
        let (_, key, len) = fw_cfg_tests::directory(&mut port).into_iter().find(|file| file.0 == name).unwrap();
        fw_cfg_tests::read_item(&mut port, key, len)
    }

    /// Sizes and places every BAR of every device, as a firmware does. A BAR that will not move
    /// stays where it is. Returns the memory each one claims, by device and register.
    fn place_bars(&mut self) -> BTreeMap<(u32, u32), Range<u64>> {
        let mut bars = Vec::new();
        for device in 1..32 {
            if self.config(device, 0, None) == u32::MAX {
                continue;
            }
            let mut reg = 0x10;
            while reg <= 0x24 {
                let was = self.config(device, reg, None);
                self.config(device, reg, Some(u32::MAX));
                let mask = self.config(device, reg, None);
                self.config(device, reg, Some(was & !15));
                let wide = was >> 1 & 3 == 2;
                let (mut base, mut size) = (u64::from(was & !15), u64::from(!(mask & !15)) + 1);
                if wide {
                    let high = self.config(device, reg + 4, None);
                    self.config(device, reg + 4, Some(u32::MAX));
                    let high_mask = self.config(device, reg + 4, None);
                    self.config(device, reg + 4, Some(high));
                    base |= u64::from(high) << 32;
                    size = (!(u64::from(high_mask) << 32 | u64::from(mask & !15))).wrapping_add(1);
                }
                if mask != 0 {
                    bars.push((device, reg, base, size));
                }
                reg += if wide { 8 } else { 4 };
            }
        }
        // One that keeps its place narrows what is left for the others.
        let mut placed = BTreeMap::new();
        for pass in 0..2 {
            let mut next = 0xC000_0000u64;
            for &(device, reg, base, size) in &bars {
                self.config(device, reg, Some(0));
                let fixed = self.config(device, reg, None) & !15 == base as u32;
                if fixed && pass == 0 {
                    placed.insert((device, reg), base..base + size);
                } else if !fixed && pass == 1 {
                    next = next.next_multiple_of(size);
                    while let Some(other) = placed.values().find(|p: &&Range<u64>| p.start < next + size && next < p.end) {
                        next = other.end.next_multiple_of(size);
                    }
                    self.config(device, reg, Some(next as u32));
                    assert_eq!(self.config(device, reg, None) & !15, next as u32);
                    placed.insert((device, reg), next..next + size);
                }
            }
        }
        assert_eq!(placed.len(), bars.len());
        placed
    }

    /// Turns on ports, memory and bus mastering.
    fn enable(&mut self, device: u32) {
        self.config(device, 4, Some(7));
        assert_eq!(self.config(device, 4, None) & 6, 6);
    }

    fn move_ecam(&mut self) {
        self.config(0, 0x64, Some(0));
        self.config(0, 0x60, Some(ECAM as u32 | 1));
    }

    fn set_mode(&mut self, width: u16, height: u16) {
        for (port, value) in mode_set(width, height) {
            self.port(port, 2, Some(value.into()));
        }
    }

    /// The machine's memory slots.
    fn slot(&mut self, gpa: u64) -> Option<(u64, u32)> {
        self.hv.mapped.iter().find(|slot| slot.0 == gpa).map(|slot| (slot.1, slot.2))
    }
}

fn read_all(ram: &dyn RamBacking, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    ram.read(0, &mut bytes);
    bytes
}

fn overlaps(ranges: impl Iterator<Item = Range<u64>>) -> bool {
    let mut ranges: Vec<_> = ranges.collect();
    ranges.sort_by_key(|range| range.start);
    ranges.windows(2).any(|pair| pair[0].end > pair[1].start)
}

#[test]
fn the_reset_vector_is_the_end_of_the_code_slot() {
    let mut guest = Guest::new();
    let cpu = &guest.hv.vcpus[0];
    let vector = cpu.sregs.cs.base + cpu.regs.rip;
    assert_eq!((vector, cpu.sregs.cs.selector, cpu.sregs.cr0 & 1, cpu.regs.rflags), (0xFFFF_FFF0, 0xF000, 0, 2));
    let start = FLASH_END - CODE_LEN as u64;
    assert_eq!(guest.slot(start), Some((CODE_LEN as u64, VM_MEM_READ | VM_MEM_EXEC | VM_MEM_READONLY_ROM)));
    let slot = read_all(&*guest.hv.attach_ram(start, CODE_LEN as u64).unwrap(), CODE_LEN);
    assert_eq!(slot, code());
    assert_eq!(slot[(vector - start) as usize..][..3], [0xE9, 0xD0, 0xFF]);
    assert_eq!(guest.slot(VARIABLES), None, "commands must arrive");
    assert_eq!(guest.m.run_vcpu_once(&mut guest.hv, 1, 0).unwrap(), VcpuStep::WaitingForSipi);
}

#[test]
fn flash_commands_change_the_variables() {
    let mut guest = Guest::new();
    assert_eq!(guest.read(VARIABLES, 8), u64::from_le_bytes(*b"VARIABLE"));
    assert_eq!(guest.read(VARIABLES - 8, 8), u64::MAX);
    // How firmware tells flash from RAM and ROM: a cleared status, not the byte written.
    guest.write(VARIABLES, 1, 0x50);
    guest.write(VARIABLES, 1, 0x98);
    let query: Vec<u8> = (0x10..0x13).map(|n| guest.read(VARIABLES + n, 1) as u8).collect();
    assert_eq!(query, b"QRY");
    for (at, byte) in [(0x1FFF, 0x5A), (0x2000, 0xA5)] {
        guest.write(VARIABLES + at, 1, 0x40);
        guest.write(VARIABLES + at, 1, byte);
        assert_eq!(guest.read(VARIABLES + at, 1), 0x80);
    }
    guest.write(VARIABLES, 1, 0x20);
    guest.write(VARIABLES, 1, 0xD0);
    guest.write(VARIABLES, 1, 0xFF);
    assert_eq!((guest.read(VARIABLES, 8), guest.read(VARIABLES + 0x1FFE, 4)), (u64::MAX, 0xFFA5_5AFF));
    let kept = guest.m.variables().unwrap();
    assert_eq!((kept.len(), kept[0x1FFF], kept[0x2000]), (VARIABLES_LEN, 0x5A, 0xA5));
}

#[test]
fn firmware_reads_the_memory_map_and_identity() {
    let mut guest = Guest::new();
    let map = guest.file(MEMORY_MAP_FILE);
    assert_eq!(map, [&0u64.to_le_bytes()[..], &RAM.to_le_bytes(), &E820_RAM.to_le_bytes()].concat());
    let mut port = |port, size, value| guest.port(port, size, value);
    assert_eq!(fw_cfg_tests::read_item(&mut port, CPU_COUNT, 2), [2, 0]);
    assert_eq!(fw_cfg_tests::read_item(&mut port, MAX_CPUS, 2), [2, 0]);
    assert_eq!(fw_cfg_tests::read_item(&mut port, RAM_SIZE, 8), RAM.to_le_bytes());
    assert_eq!(fw_cfg_tests::read_item(&mut port, UUID, 16), *b"0123456789abcdef");
    let (_, key, _) = fw_cfg_tests::directory(&mut port).into_iter().find(|file| file.0 == MEMORY_MAP_FILE).unwrap();
    let [anchor, tables] = spec(&code()).system.tables();
    assert_eq!((guest.file(smbios::ANCHOR_FILE), guest.file(smbios::TABLES_FILE)), (anchor, tables));

    // The same file through DMA: select and read.
    const RECORD: u64 = 0x9000;
    const TARGET: u64 = 0xA000;
    guest.m.mem.write_bytes(RECORD, &fw_cfg_tests::record(u32::from(key) << 16 | 0b1010, map.len() as u32, TARGET)).unwrap();
    guest.port(DMA_PORT, 4, Some(0));
    guest.port(DMA_PORT + 4, 4, Some((RECORD as u32).swap_bytes()));
    let mut copied = vec![0; map.len()];
    guest.m.mem.read_bytes(TARGET, &mut copied).unwrap();
    assert_eq!((guest.m.mem.read_u32(RECORD).unwrap(), copied), (0, map));

    // RAM above 4 GiB, in the map and in the clock's registers for older firmware.
    let layout = RamLayout::for_ram_bytes(6 << 30);
    let board = Board { vcpus: 1, layout, phys_bits: 40, tpm: false, rtc: true };
    let map = board.memory_map();
    assert_eq!(map.len(), 40);
    assert_eq!(map[20..], [&HIGH_RAM_START.to_le_bytes()[..], &((6 << 30) - layout.low_end).to_le_bytes(), &E820_RAM.to_le_bytes()].concat());
    let mut nvram = |at: u32| {
        guest.port(RTC_PORT, 1, Some(at));
        u64::from(guest.port(RTC_PORT + 1, 1, None))
    };
    assert_eq!((nvram(0x34) | nvram(0x35) << 8) * (64 << 10) + (16 << 20), RAM);
}

#[test]
fn bars_and_tables_agree_after_the_firmware_has_moved_everything() {
    let hw = Arc::<Hardware>::default();
    let mut hv = MockHypervisor::new(2);
    hv.assigned = Some(card(&hw));
    let mut guest = Guest::on(hv);
    let ids: Vec<u32> = (0..32).map(|device| guest.config(device, 0, None)).filter(|&id| id != u32::MAX).collect();
    assert_eq!(ids, [0x29C0_8086, 0x5678_1234, guest.config(NVME, 0, None), 0x10D3_8086, 0x1111_1234, 0x2918_8086]);
    assert_eq!(guest.config(NVME, 8, None) >> 8, 0x01_0802);
    assert_eq!(guest.config(0x1F, 0x40, None) & !1, 0x600, "where the FADT has the ports");

    guest.move_ecam();
    let bars = guest.place_bars();
    let devices: std::collections::BTreeSet<u32> = bars.keys().map(|bar| bar.0).collect();
    assert_eq!(devices.into_iter().collect::<Vec<_>>(), [1, NVME, NIC, DISPLAY]);
    let flash = FLASH_WINDOW;
    let taken = [0..RAM, ECAM..ECAM + ECAM_SIZE, 0xFEC0_0000..0xFEC0_1000, TPM_BASE..TPM_BASE + 0x1000, LAPIC_BASE..LAPIC_BASE + 0x1000, flash];
    assert!(!overlaps(bars.values().cloned().chain(taken)), "{bars:x?}");
    for device in [1, NVME, NIC, DISPLAY] {
        guest.enable(device);
    }
    // Each device answers at its new place, and the window has left its old one.
    assert_eq!(guest.read(ECAM + (u64::from(NIC) << 15), 4), 0x10D3_8086);
    assert_eq!(guest.read(ECAM_BASE, 4), 0xFFFF_FFFF);
    let version = guest.read(bars[&(NVME, 0x10)].start + NVME_VERSION, 4);
    assert!((0x1_0000..0x3_0000).contains(&version), "{version:x}");

    let files = acpi::FirmwareFiles { rsdp: guest.file(acpi::RSDP_FILE), tables: guest.file(acpi::TABLES_FILE), loader: guest.file(acpi::LOADER_FILE) };
    const RSDP: u64 = 0xF_0000;
    const TABLES: u64 = 0xF00_0000;
    let linked = link(&files, |file| if file == acpi::RSDP_FILE { RSDP } else { TABLES });
    let read = |at: u64, len: usize| {
        let (base, bytes) = if at < TABLES { (RSDP, &linked[0]) } else { (TABLES, &linked[1]) };
        bytes.get((at - base) as usize..)?.get(..len)
    };
    let table = |signature| find_sdt(RSDP, &read, signature).unwrap();
    let u32_at = |table: &[u8], at: usize| u32::from_le_bytes(table[at..at + 4].try_into().unwrap());
    let u64_at = |table: &[u8], at: usize| u64::from_le_bytes(table[at..at + 8].try_into().unwrap());
    assert_eq!(u64_at(table(b"MCFG"), 44), ECAM);
    assert_eq!(u64_at(table(b"TPM2"), 40), TPM_BASE + 0x40);
    let facp = table(b"FACP");
    assert_eq!(u32_at(facp, 56), 0x600);
    let (mut cpus, mut entries) = (0, &table(b"APIC")[44..]);
    while !entries.is_empty() {
        cpus += usize::from(entries[0] == 0);
        entries = &entries[entries[1].into()..];
    }
    assert_eq!(cpus, 2);
    // Every BAR lies in a window that the DSDT gives the root bridge, and the ECAM in none.
    let at = u64_at(facp, 140);
    let len = u32_at(read(at, 36).unwrap(), 4) as usize;
    let dsdt = read(at, len).unwrap();
    assert_eq!((&dsdt[..4], dsdt.iter().fold(0u8, |sum, &b| sum.wrapping_add(b))), (&b"DSDT"[..], 0));
    let wide = dsdt.windows(46).filter(|d| d[..4] == [0x8A, 43, 0, 0]).map(|d| u64_at(d, 14)..u64_at(d, 22) + 1);
    let narrow = dsdt.windows(26).filter(|d| d[..4] == [0x87, 23, 0, 0]).map(|d| u32_at(d, 10).into()..u64::from(u32_at(d, 14)) + 1);
    let windows: Vec<Range<u64>> = wide.chain(narrow).collect();
    for bar in bars.values() {
        assert!(windows.iter().any(|w| w.start <= bar.start && bar.end <= w.end), "{bar:x?} in {windows:x?}");
    }
    assert!(windows.iter().all(|w| w.end <= ECAM || ECAM + ECAM_SIZE <= w.start), "{windows:x?}");
}

#[test]
fn disk_and_network_work_beside_the_flash() {
    let mut guest = Guest::new();
    let notify = Arc::<Notify>::default();
    let bus = GuestBus::over(std::mem::take(&mut guest.m.pci), guest.m.mem.shared_view(), 64 << 20..80 << 20, notify);
    bus.enable(NVME.into());
    bus.enable(NIC.into());
    let mut nvme = Driver::start(&bus);
    nvme.write(8 << 20, &[0xA1; 4096], 0).unwrap();
    assert_eq!(nvme.read(8 << 20, 4096).unwrap(), [0xA1; 4096]);
    assert_eq!(nvme.read(512, 512).unwrap()[..8], *b"EFI PART");
    guest.wire.lock().unwrap().room = 1;
    Raw::start(&bus, 0).send(&frame(64, 1));
    assert_eq!(guest.wire.lock().unwrap().sent, [frame(64, 1)]);
}

#[test]
fn the_first_pixel_moves_the_screen_into_ram() {
    let mut guest = Guest::new();
    let mut picture = Vec::new();
    assert_eq!(guest.m.copy_picture(&mut picture), None);
    let screen = guest.place_bars()[&(DISPLAY, 0x10)].start;
    guest.enable(DISPLAY);
    guest.set_mode(1280, 800);
    assert!(!guest.m.has_framebuffer_slot());
    guest.write(screen + 4 * (1280 + 2), 4, 0x0011_2233);
    assert!(guest.m.has_framebuffer_slot());
    assert_eq!(guest.slot(screen), Some((FRAMEBUFFER_SIZE, VM_MEM_READ | VM_MEM_WRITE)));
    // The guest draws without exits from here on.
    let ram = guest.hv.attach_ram(screen, FRAMEBUFFER_SIZE).unwrap();
    ram.write(0, &[1, 2, 3, 0]);
    let mode = guest.m.copy_picture(&mut picture).unwrap();
    assert_eq!((mode.width, mode.height, mode.bits_per_pixel, mode.stride), (1280, 800, 32, 5120));
    assert_eq!((&picture[..4], &picture[4 * 1282..][..4]), (&[1, 2, 3, 0][..], &[0x33, 0x22, 0x11, 0][..]));
    guest.set_mode(1024, 768);
    let mode = guest.m.copy_picture(&mut picture).unwrap();
    assert_eq!((mode.width, mode.height, picture.len()), (1024, 768, 1024 * 768 * 4));
}

#[test]
fn a_clone_has_the_variables_the_tables_and_the_screen() {
    let mut guest = Guest::new();
    guest.move_ecam();
    let screen = guest.place_bars()[&(DISPLAY, 0x10)].start;
    guest.enable(DISPLAY);
    guest.set_mode(640, 480);
    guest.write(screen, 4, 0x00AA_BBCC);
    guest.write(VARIABLES + 0x100, 1, 0x40);
    guest.write(VARIABLES + 0x100, 1, 0x42);
    let tables = guest.file(acpi::TABLES_FILE);
    // Halfway through an item.
    let mut port = |port, size, value| guest.port(port, size, value);
    assert_eq!(fw_cfg_tests::read_item(&mut port, UUID, 3), *b"012");

    let Guest { mut hv, m, disk, wire } = guest;
    // Threads run the vCPUs from here on.
    hv.push_exit(0, exit(VcpuExitReason::MmioWrite, VARIABLES + 0x101, 1, 0x40));
    hv.push_exit(0, exit(VcpuExitReason::MmioWrite, VARIABLES + 0x101, 1, 0x43));
    let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
    for _ in 0..2 {
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
    }
    let mut variables = variables();
    variables[0x100..0x102].copy_from_slice(&[0x42, 0x43]);
    assert_eq!(bus.variables().unwrap(), variables);
    let mut picture = Vec::new();
    let mode = bus.copy_picture(&mut picture).unwrap();
    bus.quiesce();
    let state = bus.save_state(&mut cpus, 5).unwrap();
    bus.join_io();
    drop((cpus, bus));

    let template = hv.freeze_mock();
    for value in [0u32, 0x00FF_00FF] {
        let mut hv = template.spawn_mock();
        let m = WindowsMachine::restore(&mut hv, &state, inbox(&disk, &wire), Arc::default()).unwrap().machine;
        let mut clone = Guest { hv, m, disk: disk.clone(), wire: wire.clone() };
        assert_eq!(clone.m.variables().unwrap(), variables);
        let mut copy = Vec::new();
        assert_eq!((clone.m.copy_picture(&mut copy), &copy == &picture), (Some(mode), true));
        assert_eq!(clone.port(DATA_PORT, 1, None), u32::from(b'3'), "the item goes on");
        assert_eq!(clone.file(acpi::TABLES_FILE), tables);
        assert_eq!(clone.read(ECAM, 4), 0x29C0_8086);
        assert_eq!(clone.read(VARIABLES, 1), 0x80, "the chip shows its status");
        // What one clone changes, the next does not see.
        clone.write(VARIABLES, 1, 0x20);
        clone.write(VARIABLES, 1, 0xD0);
        assert!(clone.m.variables().unwrap()[..BLOCK].iter().all(|&b| b == 0xFF));
        clone.hv.attach_ram(screen, FRAMEBUFFER_SIZE).unwrap().write(0, &value.to_le_bytes());
        clone.m.copy_picture(&mut copy).unwrap();
        assert_eq!(copy[..4], value.to_le_bytes());
    }

    // One with firmware needs its devices.
    let mut hv = template.spawn_mock();
    let without = InboxDevices { tpm: None, ..inbox(&disk, &wire) };
    assert!(WindowsMachine::restore(&mut hv, &state, without, Arc::default()).is_err());
}

#[test]
fn a_saved_machine_without_firmware_is_no_windows_machine() {
    let Guest { mut hv, m, disk, wire } = Guest::without_firmware();
    let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
    bus.quiesce();
    let state = bus.save_state(&mut cpus, 5).unwrap();
    bus.join_io();
    drop((cpus, bus));
    let template = hv.freeze_mock();
    let mut hv = template.spawn_mock();
    let refused = WindowsMachine::restore(&mut hv, &state, inbox(&disk, &wire), Arc::default());
    assert_eq!((refused.err(), hv.vcpus.len()), (Some(VmmError::Snapshot(SnapError::Layout)), 0));
    // Nothing else is wrong with it.
    LinuxMachine::restore_with_inbox(&mut hv, &state, LinuxDevices::default(), inbox(&disk, &wire), Arc::default()).unwrap();
}

#[test]
fn a_machine_without_firmware_leaves_the_flash_window_to_pci() {
    let mut guest = Guest::without_firmware();
    let bar = FLASH_WINDOW.start;
    guest.config(NVME, 0x10, Some(bar as u32));
    guest.enable(NVME);
    assert!((0x1_0000..0x3_0000).contains(&guest.read(bar + NVME_VERSION, 4)));
    const ADMIN_QUEUES: u64 = 0x24;
    guest.write(bar + ADMIN_QUEUES, 4, 0x001F_001F);
    assert_eq!(guest.read(bar + ADMIN_QUEUES, 4), 0x001F_001F);
}

#[test]
fn the_screen_gets_no_slot_on_top_of_anything_else() {
    let mut guest = Guest::new();
    guest.enable(DISPLAY);
    guest.set_mode(640, 480);
    let nvme = u64::from(crate::pci::NVME_BAR);
    guest.enable(NVME);
    // The board's memory, RAM, and a disk controller's registers in the middle of the BAR.
    for bar in [BOARD_START, RAM - FRAMEBUFFER_SIZE, nvme & !(FRAMEBUFFER_SIZE - 1)] {
        guest.config(DISPLAY, 0x10, Some(bar as u32));
        guest.write(bar, 4, 0x55);
        assert!(!guest.m.has_framebuffer_slot(), "{bar:#x}");
        assert_eq!(guest.read(bar, 4), 0x55, "still behind exits");
    }
    assert!(!guest.m.pci.framebuffer_fits(ECAM_BASE + ECAM_SIZE - FRAMEBUFFER_SIZE));
    // The guest moves it to a free place, and it works.
    const SCREEN: u64 = 0xD000_0000;
    guest.config(DISPLAY, 0x10, Some(SCREEN as u32));
    guest.write(SCREEN + 4, 4, 0x66);
    assert_eq!(guest.slot(SCREEN), Some((FRAMEBUFFER_SIZE, VM_MEM_READ | VM_MEM_WRITE)));
    assert_eq!((guest.read(SCREEN, 4), guest.read(SCREEN + 4, 4)), (0x55, 0x66));

    // Nothing moves onto the slot afterwards.
    let place = |guest: &mut Guest, bar: u64| {
        guest.config(NVME, 0x10, Some(bar as u32));
        guest.config(NVME, 0x10, None) & !15
    };
    assert_eq!(place(&mut guest, SCREEN), nvme as u32);
    guest.config(NVME, 4, Some(0));
    assert_eq!(place(&mut guest, SCREEN), SCREEN as u32, "harmless while it is off");
    guest.config(NVME, 4, Some(6));
    assert_eq!(guest.config(NVME, 4, None) & 6, 0);
    place(&mut guest, nvme);
    guest.enable(NVME);
}

#[test]
fn a_saved_screen_on_top_of_anything_else_is_refused() {
    const SCREEN: u64 = 0xD000_0000;
    // Restores what `tamper` made of a sound machine, on a hypervisor without the RAM to attach.
    let restore = |tamper: &dyn Fn(&mut PciHost)| {
        let mut guest = Guest::new();
        guest.config(DISPLAY, 0x10, Some(SCREEN as u32));
        guest.enable(DISPLAY);
        guest.enable(NVME);
        guest.write(SCREEN, 4, 1);
        assert!(guest.m.has_framebuffer_slot());
        tamper(&mut guest.m.pci);
        let Guest { mut hv, m, disk, wire } = guest;
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        bus.quiesce();
        let state = bus.save_state(&mut cpus, 5).unwrap();
        bus.join_io();
        let mut hv = MockHypervisor::new(2);
        let refused = WindowsMachine::restore(&mut hv, &state, inbox(&disk, &wire), Arc::default()).err();
        assert!(hv.vcpus.is_empty());
        refused
    };
    assert_eq!(restore(&|_| {}), Some(VmmError::Hv(-22)), "a sound one gets as far as its RAM");
    let on_screen = |pci: &mut PciHost| pci.nvme.as_mut().unwrap().config_write(0x10, 4, SCREEN as u32);
    assert_eq!(restore(&on_screen), Some(VmmError::Snapshot(SnapError::Invalid)));
    for gpa in [0, BOARD_START, ECAM_BASE, u64::from(crate::pci::NVME_BAR) & !(FRAMEBUFFER_SIZE - 1)] {
        let moved = |pci: &mut PciHost| {
            let slot = std::sync::RwLock::new(vec![0; FRAMEBUFFER_SIZE as usize]);
            pci.gop.as_mut().unwrap().move_to_slot(gpa, Some(Box::new(slot)));
        };
        assert_eq!(restore(&moved), Some(VmmError::Snapshot(SnapError::Invalid)), "{gpa:#x}");
    }
}

#[test]
fn the_ecam_window_covers_nothing_else() {
    let mut guest = Guest::new();
    const SCREEN: u64 = 0xD000_0000;
    guest.config(DISPLAY, 0x10, Some(SCREEN as u32));
    guest.enable(DISPLAY);
    guest.enable(NVME);
    guest.write(SCREEN, 4, 1);
    assert!(guest.m.has_framebuffer_slot());
    guest.config(DISPLAY, 4, Some(0)); // the slot stays
    // RAM, the disk controller, the screen's slot, the board.
    for base in [0, 0xC000_0000, SCREEN, 0xF000_0000] {
        guest.config(0, 0x60, Some(base as u32 | 1));
        assert_eq!((guest.config(0, 0x60, None), guest.config(0, 0x64, None)), (ECAM_BASE as u32 | 1, 0), "{base:#x}");
        assert_eq!(guest.read(ECAM_BASE, 4), 0x29C0_8086);
    }
    guest.move_ecam();
    assert_eq!(guest.read(ECAM, 4), 0x29C0_8086);
    // Nor does a BAR go under it.
    guest.config(NVME, 0x10, Some(ECAM as u32));
    assert_eq!(guest.config(NVME, 0x10, None) & !15, crate::pci::NVME_BAR);

    // RAM above 4 GiB counts, and so does what a saved state says.
    let mut pci = PciHost::new();
    pci.install_q35(RamLayout::for_ram_bytes(4 << 30));
    let mut saved = Vec::new();
    pci.save(&mut saved).unwrap();
    let at = saved.len() - 8;
    let mut load = |ecam: u64| {
        saved[at..].copy_from_slice(&ecam.to_le_bytes());
        pci.load(&mut StateReader::new(&saved))
    };
    assert_eq!(load(ECAM | 1), Ok(()));
    for bad in [HIGH_RAM_START | 1, ECAM | 3, 1 << 40 | ECAM | 1] {
        assert_eq!(load(bad), Err(SnapError::Invalid), "{bad:#x}");
    }
    assert_eq!(load(HIGH_RAM_START), Ok(()), "it is off");
}

#[test]
fn default_bars_keep_clear_of_an_assigned_device() {
    let default = Guest::new().default_bars();
    // One that covers the disk's and the network's usual places, and one that fills the window.
    for low in [16 << 20, 256 << 20] {
        let mut hv = MockHypervisor::new(2);
        hv.assigned = Some(card_with(&Arc::<Hardware>::default(), low));
        let mut guest = Guest::on(hv);
        let card = PCI_WINDOW.start..PCI_WINDOW.start + low;
        assert!(default.iter().any(|bar| overlaps([bar.clone(), card.clone()].into_iter())));
        let bars = guest.default_bars();
        assert!(!overlaps(bars.iter().cloned().chain([card.clone(), ECAM_BASE..ECAM_BASE + ECAM_SIZE, FLASH_WINDOW])), "{bars:x?}");
        for device in [1, NVME, NIC, DISPLAY] {
            guest.enable(device);
        }
        assert!((0x1_0000..0x3_0000).contains(&guest.read(bars[0].start + NVME_VERSION, 4)));
        // A firmware that takes no notice of the card cannot put one on top of it.
        guest.config(NVME, 0x10, Some(card.start as u32));
        assert_eq!(u64::from(guest.config(NVME, 0x10, None) & !15), bars[0].start);
    }
}

#[test]
fn intel_processors_need_unrestricted_guest_mode() {
    let (disk, wire) = (shared_disk(host_disk(512)), Arc::default());
    for (features, starts) in [(0, false), (HV_FEAT_UNRESTRICTED_GUEST, true)] {
        let mut hv = MockHypervisor::new(2);
        hv.caps.backend = HvBackendKind::IntelVmx as u32;
        hv.caps.features |= features;
        assert_eq!(WindowsMachine::new(&mut hv, spec(&code()), inbox(&disk, &wire), Arc::default()).is_ok(), starts);
        assert_eq!(hv.vcpus.len(), if starts { 2 } else { 0 });
    }
}

#[test]
fn pci_memory_ends_where_nested_paging_does() {
    let layout = RamLayout::for_ram_bytes(RAM);
    let tables = |phys_bits| Board { vcpus: 1, layout, phys_bits, tpm: false, rtc: true }.acpi(ECAM_BASE).tables;
    assert_eq!(tables(52), tables(48));
    assert_ne!(tables(47), tables(48));
}

#[test]
fn images_that_cannot_boot_are_refused() {
    let (disk, wire) = (shared_disk(host_disk(512)), Arc::default());
    let code = code();
    let start = |spec: FirmwareSpec<'_>, inbox: InboxDevices| {
        let mut hv = MockHypervisor::new(2);
        let refused = WindowsMachine::new(&mut hv, spec, inbox, Arc::default()).is_err();
        assert!(!refused || hv.vcpus.is_empty());
        !refused
    };
    let devices = || inbox(&disk, &wire);
    assert!(start(spec(&code), devices()));
    let mut blank_vector = code.clone();
    blank_vector[CODE_LEN - 16..].fill(0xFF);
    let huge = vec![1; 16 << 20];
    for bad in [&[][..], &code[1..], &blank_vector, &huge] {
        assert!(!start(spec(bad), devices()));
    }
    for variables in [Vec::new(), vec![0xFF; BLOCK + 1]] {
        assert!(!start(FirmwareSpec { variables, ..spec(&code) }, devices()));
    }
    assert!(!start(spec(&code), InboxDevices { rtc: None, ..devices() }));
    assert!(!start(FirmwareSpec { vcpu_count: 3, ..spec(&code) }, devices()));
}
