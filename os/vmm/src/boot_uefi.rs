//! The UEFI boot path, and the Windows machine it is for.
//!
//! The firmware is the OVMF kind: code for a virtual machine that asks the
//! [configuration device](crate::fw_cfg) for its memory map, processors, ACPI and SMBIOS tables
//! instead of probing. It is given as two images, the code and the store for its variables, and
//! must be a build without System Management Mode, which this machine does not have.
//!
//! | Guest-physical | What |
//! |---|---|
//! | up to 4 GiB | the code, a read-only RAM slot that ends with the reset vector |
//! | right below it | the variables, a [flash chip](crate::pflash) |
//!
//! vCPU 0 starts as a processor does after reset: in real mode at `F000:FFF0` with a code
//! segment based at `0xFFFF_0000`, 16 bytes below 4 GiB.
//!
//! The firmware places the PCI BARs and the ECAM window. The ACPI tables describe them as they
//! are when it asks, which it does after it has placed them.

use std::ops::Range;
use std::sync::Arc;

use crate::acpi;
use crate::cow_block::{CowDisk, BLOCK_4K};
use crate::fw_cfg::{FwCfg, CPU_COUNT, MAX_CPUS, RAM_SIZE, UUID};
use crate::guest_mem::{GuestMemory, RamLayout, ECAM_BASE, ECAM_SIZE, HIGH_RAM_START, LAPIC_BASE};
use crate::machine::{real_mode_sregs, InboxDevices, LinuxDevices, LinuxMachine};
use crate::pflash::PFlash;
use crate::smbios::{self, System};
use crate::snapshot::{MachineState, SaveState, SnapError, StateReader};
use crate::vgpt::{Exposed, VgptError, VirtualGpt};
use crate::virtio_blk::BlockBackend;
use crate::vsock_bridge::Notify;
use crate::vtpm::TPM_BASE;
use crate::{HypervisorBackend, VmmError};
use makepad_os_core::hv::{VcpuRegs, VcpuSegment, VcpuSregs};

/// Where the two flash images must fit.
pub(crate) const FLASH_WINDOW: Range<u64> = FLASH_END - (16 << 20)..FLASH_END;
const FLASH_END: u64 = 1 << 32;
const PAGE: u64 = 4096;
/// Firmware leaves everything from here to 4 GiB to the board.
pub(crate) const BOARD_START: u64 = 0xFC00_0000;
const MEMORY_MAP_FILE: &str = "etc/e820";
const E820_RAM: u32 = 1;

pub(crate) fn reset_regs() -> VcpuRegs {
    VcpuRegs { rip: 0xFFF0, rflags: 2, ..VcpuRegs::default() }
}

pub(crate) fn reset_sregs() -> VcpuSregs {
    const ENABLED_BOOT_PROCESSOR: u64 = 1 << 11 | 1 << 8;
    let real_mode = real_mode_sregs(0, LAPIC_BASE | ENABLED_BOOT_PROCESSOR);
    VcpuSregs { cs: VcpuSegment { base: 0xFFFF_0000, selector: 0xF000, ..real_mode.cs }, ..real_mode }
}

/// A firmware and the machine it is to find.
pub struct FirmwareSpec<'a> {
    pub ram_bytes: u64,
    pub vcpu_count: u32,
    /// The code image, whole pages. Its last 16 bytes are the reset vector.
    pub code: &'a [u8],
    /// The variable store: a fresh one, or what [`LinuxMachine::variables`] gave last time.
    pub variables: Vec<u8>,
    pub system: System,
}

impl FirmwareSpec<'_> {
    pub(crate) fn code_range(&self) -> Range<u64> {
        FLASH_END - self.code.len() as u64..FLASH_END
    }

    fn check(&self) -> Result<(), VmmError> {
        let len = self.code.len() as u64;
        if len == 0 || len % PAGE != 0 || len + self.variables.len() as u64 > FLASH_WINDOW.end - FLASH_WINDOW.start {
            return Err(VmmError::Layout("the firmware images do not fit below 4 GiB"));
        }
        let vector = &self.code[self.code.len() - 16..];
        if vector.iter().all(|b| *b == vector[0]) {
            return Err(VmmError::Config("the firmware code has no reset vector"));
        }
        Ok(())
    }
}

/// The parts of the machine that its tables describe.
pub(crate) struct Board {
    pub vcpus: u32,
    pub layout: RamLayout,
    pub phys_bits: u32,
    pub tpm: bool,
    pub rtc: bool,
}

/// `range` without the part `hole` covers.
fn cut(range: Range<u64>, hole: &Range<u64>) -> [Range<u64>; 2] {
    [range.start..range.end.min(hole.start), range.start.max(hole.end)..range.end]
}

impl Board {
    fn high_ram_end(&self) -> u64 {
        HIGH_RAM_START + self.layout.high_len
    }

    /// The tables for an ECAM window at `ecam`. BARs may be anywhere else outside RAM.
    fn acpi(&self, ecam: u64) -> acpi::FirmwareFiles {
        let hole = ecam..ecam + ECAM_SIZE;
        // Four-level nested paging reaches 48 bits, whatever the processor has.
        let high = self.high_ram_end()..1 << self.phys_bits.min(48);
        acpi::Machine {
            platform: acpi::Platform::X86 { vcpus: self.vcpus, rtc: self.rtc },
            ecam,
            pci_memory: [cut(self.layout.low_end..BOARD_START, &hole), cut(high, &hole)].concat(),
            tpm: self.tpm.then_some(TPM_BASE),
            hpet: None,
        }.firmware_files()
    }

    fn memory_map(&self) -> Vec<u8> {
        [(0, self.layout.low_end), (HIGH_RAM_START, self.layout.high_len)].into_iter().filter(|&(_, len)| len != 0)
            .flat_map(|(start, len)| [&start.to_le_bytes()[..], &len.to_le_bytes(), &E820_RAM.to_le_bytes()].concat()).collect()
    }
}

/// The firmware's side of the machine: its flash and its configuration device.
pub(crate) struct Firmware {
    board: Board,
    code_len: u64,
    /// The ECAM window the ACPI tables describe.
    ecam: u64,
    pub variables: PFlash,
    pub config: FwCfg,
}

impl Firmware {
    pub fn new(board: Board, spec: &FirmwareSpec<'_>) -> Result<Self, VmmError> {
        spec.check()?;
        let variables = PFlash::new(spec.variables.clone()).ok_or(VmmError::Config("the variable store is not whole flash blocks"))?;
        let mut config = FwCfg::new();
        let cpus = (board.vcpus as u16).to_le_bytes();
        config.set(CPU_COUNT, cpus.to_vec());
        config.set(MAX_CPUS, cpus.to_vec());
        config.set(RAM_SIZE, board.layout.total().to_le_bytes().to_vec());
        config.set(UUID, spec.system.uuid.to_vec());
        config.set_file(MEMORY_MAP_FILE, board.memory_map());
        let [anchor, tables] = spec.system.tables();
        config.set_file(smbios::ANCHOR_FILE, anchor);
        config.set_file(smbios::TABLES_FILE, tables);
        let mut this = Self { board, code_len: spec.code.len() as u64, ecam: ECAM_BASE, variables, config };
        this.write_acpi();
        Ok(this)
    }

    /// One to load a saved state into.
    pub fn blank(board: Board) -> Self {
        Self { board, code_len: 0, ecam: ECAM_BASE, variables: PFlash::blank(), config: FwCfg::new() }
    }

    pub fn connect(&mut self, mem: &mut GuestMemory) {
        self.config.connect(mem);
    }

    pub fn code_range(&self) -> Range<u64> {
        FLASH_END - self.code_len..FLASH_END
    }

    fn write_acpi(&mut self) {
        let files = self.board.acpi(self.ecam);
        self.config.set_file(acpi::RSDP_FILE, files.rsdp);
        self.config.set_file(acpi::TABLES_FILE, files.tables);
        self.config.set_file(acpi::LOADER_FILE, files.loader);
    }

    /// A write to the configuration ports, with the ECAM window where it is now. While the
    /// firmware moves the window it is off, and the tables stay as they are.
    pub fn config_write(&mut self, port: u16, size: u8, value: u32, ecam: Option<u64>) {
        if let Some(ecam) = ecam.filter(|&ecam| ecam != self.ecam) {
            self.ecam = ecam;
            self.write_acpi();
        }
        self.config.pio_write(port, size, value);
    }

    /// The offset into the variables. The code is not behind exits.
    fn variable_offset(&self, gpa: u64) -> Option<u64> {
        let len = self.variables.contents().len() as u64;
        gpa.checked_sub(self.code_range().start - len).filter(|&offset| offset < len)
    }

    pub fn flash_read(&self, gpa: u64, size: u8) -> u64 {
        self.variable_offset(gpa).map_or(u64::MAX, |offset| self.variables.read(offset, size))
    }

    pub fn flash_write(&mut self, gpa: u64, size: u8, value: u64) {
        if let Some(offset) = self.variable_offset(gpa) {
            self.variables.write(offset, size, value);
        }
    }
}

impl SaveState for Firmware {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.code_len.save(out)?;
        self.ecam.save(out)?;
        self.variables.save(out)?;
        self.config.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.code_len.load(r)?;
        self.ecam.load(r)?;
        self.variables.load(r)?;
        self.config.load(r)?;
        let flash = self.code_len.checked_add(self.variables.contents().len() as u64);
        if self.code_len == 0 || self.code_len % PAGE != 0 || flash.is_none_or(|len| len > FLASH_WINDOW.end - FLASH_WINDOW.start) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

/// The guest's disk: chosen partitions of a host disk, with every write kept in `overlay`.
pub fn partition_disk<B, D>(host: B, overlay: D, lba_size: u32, partitions: &[Exposed]) -> Result<Box<dyn BlockBackend>, VgptError>
where B: BlockBackend + 'static, D: BlockBackend + 'static {
    let disk = CowDisk::new(VirtualGpt::new(host, lba_size, partitions)?, overlay, BLOCK_4K).ok_or(VgptError::Geometry)?;
    Ok(Box::new(disk))
}

/// A machine with the devices Windows brings drivers for, started through UEFI firmware.
///
/// Step it with [`LinuxMachine::run_vcpu_once`] until [`LinuxMachine::has_framebuffer_slot`],
/// and only then hand the vCPUs to threads with [`LinuxMachine::into_smp`]: a slot can be added
/// only while the machine has the hypervisor to itself. After an earlier hand-over the display
/// works as far as the hypervisor can decode the guest's drawing instructions.
///
/// A guest that asks for a reset needs a new machine, with the variables of this one.
pub struct WindowsMachine {
    pub machine: LinuxMachine,
}

impl WindowsMachine {
    /// A device passed to the backend by assignment appears beside the others.
    pub fn new(backend: &mut dyn HypervisorBackend, spec: FirmwareSpec<'_>, inbox: InboxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        if inbox.rtc.is_none() || inbox.hyperv.is_none() {
            return Err(VmmError::Config("Windows needs a real-time clock and the Hyper-V interface"));
        }
        Ok(Self { machine: LinuxMachine::with_firmware(backend, spec, inbox, notify)? })
    }

    /// Restores a clone. `inbox` names the devices the saved machine had. The firmware, its
    /// variables and the display come with the state.
    pub fn restore(backend: &mut dyn HypervisorBackend, state: &MachineState, inbox: InboxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        if !LinuxMachine::saved_with_firmware(state)? {
            return Err(SnapError::Layout.into());
        }
        Ok(Self { machine: LinuxMachine::restore_with_inbox(backend, state, LinuxDevices::default(), inbox, notify)? })
    }
}

#[cfg(test)]
mod tests;
