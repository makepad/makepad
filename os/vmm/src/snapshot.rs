//! Versioned, little-endian state for an in-memory VM template. RAM stays with the
//! hypervisor. The bytes are meaningful only with that template on the same host boot
//! (the guest reads the host TSC). Host handles and Rust memory layouts never go on wire.
//!
//! A CRC-32 over everything after it guards the state: a damaged snapshot is refused
//! before any of it is used. It is no defence against someone who can write the bytes.

use crate::guest_mem::RamLayout;
use crate::virtio_mmio::DeviceSlot;
use makepad_os_core::abi::crc32_ieee;
use makepad_os_core::hv::{
    xstate_format_known,
    IrqInject, VcpuDtable, VcpuRegs, VcpuRegsArm64, VcpuRunState, VcpuSegment, VcpuSregs, VcpuXstate,
    HV_ABI_VERSION, HV_MAX_VCPUS_PER_VM, IRQ_KIND_EXCEPTION, IRQ_KIND_INTR, IRQ_KIND_NMI,
};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapError {
    Truncated,
    Version,
    /// The bytes are not the ones that were saved.
    Checksum,
    Layout,
    Busy,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineState {
    pub bytes: Vec<u8>,
    pub layout: RamLayout,
    pub vcpus: u32,
}

/// An EL2 template uses contiguous RAM and the host boot's virtual-counter epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmMachineState {
    pub bytes: Vec<u8>,
    pub ram_bytes: u64,
    pub vcpus: u32,
    pub counter_hz: u64,
}

/// Load into a freshly constructed target so its host resources stay local. Discard
/// the target on error. The containing record owns the version and length check.
pub trait SaveState {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError>;
    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError>;
}

pub struct StateReader<'a> {
    rest: &'a [u8],
}

impl<'a> StateReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], SnapError> {
        let (bytes, rest) = self.rest.split_at_checked(n).ok_or(SnapError::Truncated)?;
        self.rest = rest;
        Ok(bytes)
    }

    pub fn read<T: Default + SaveState>(&mut self) -> Result<T, SnapError> {
        let mut value = T::default();
        value.load(self)?;
        Ok(value)
    }

    /// Every element must encode at least one byte. Check the device limit and
    /// available input before the caller can use a guest-supplied count.
    pub fn count(&mut self, max: usize) -> Result<usize, SnapError> {
        let n = self.read::<u32>()? as usize;
        if n > max {
            return Err(SnapError::Invalid);
        }
        if n > self.rest.len() {
            return Err(SnapError::Truncated);
        }
        Ok(n)
    }

    pub fn bytes(&mut self, max: usize) -> Result<&'a [u8], SnapError> {
        let n = self.count(max)?;
        self.take(n)
    }

    pub fn deque(&mut self, max: usize) -> Result<VecDeque<u8>, SnapError> {
        Ok(VecDeque::from(self.bytes(max)?.to_vec()))
    }

    pub fn finish(self) -> Result<(), SnapError> {
        if self.rest.is_empty() { Ok(()) } else { Err(SnapError::Invalid) }
    }
}

pub(crate) fn save_count(out: &mut Vec<u8>, n: usize) -> Result<(), SnapError> {
    u32::try_from(n).map_err(|_| SnapError::Busy)?.save(out)
}

pub(crate) fn save_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), SnapError> {
    save_count(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

pub(crate) fn save_deque(out: &mut Vec<u8>, bytes: &VecDeque<u8>) -> Result<(), SnapError> {
    save_count(out, bytes.len())?;
    let (a, b) = bytes.as_slices();
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    Ok(())
}

macro_rules! integer {
    ($t:ty) => {
        impl SaveState for $t {
            fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
                out.extend_from_slice(&self.to_le_bytes());
                Ok(())
            }

            fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
                let mut bytes = [0; size_of::<$t>()];
                bytes.copy_from_slice(r.take(size_of::<$t>())?);
                *self = Self::from_le_bytes(bytes);
                Ok(())
            }
        }
    };
}

integer!(u8);
integer!(u16);
integer!(u32);
integer!(u64);

impl SaveState for bool {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        u8::from(*self).save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        *self = match r.read::<u8>()? {
            0 => false,
            1 => true,
            _ => return Err(SnapError::Invalid),
        };
        Ok(())
    }
}

impl<T: SaveState + Default> SaveState for Option<T> {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.is_some().save(out)?;
        if let Some(value) = self {
            value.save(out)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        *self = if r.read::<bool>()? { Some(r.read()?) } else { None };
        Ok(())
    }
}

impl<T: SaveState, const N: usize> SaveState for [T; N] {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        for value in self {
            value.save(out)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        for value in self {
            value.load(r)?;
        }
        Ok(())
    }
}

// One field list defines both directions. Never transmute a repr(C) record.
macro_rules! state_fields {
    ($name:ident { $($field:ident),+ $(,)? }) => {
        impl $crate::snapshot::SaveState for $name {
            fn save(&self, out: &mut Vec<u8>) -> Result<(), $crate::snapshot::SnapError> {
                $($crate::snapshot::SaveState::save(&self.$field, out)?;)+
                Ok(())
            }

            fn load(&mut self, r: &mut $crate::snapshot::StateReader<'_>) -> Result<(), $crate::snapshot::SnapError> {
                $($crate::snapshot::SaveState::load(&mut self.$field, r)?;)+
                Ok(())
            }
        }
    };
}
pub(crate) use state_fields;

state_fields!(RamLayout { low_end, high_len });
state_fields!(VcpuRegs { rax, rbx, rcx, rdx, rsi, rdi, rsp, rbp, r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags });
state_fields!(VcpuRegsArm64 {
    x, sp_el0, pc, pstate, sp_el1, elr_el1, spsr_el1, sctlr_el1, ttbr0_el1, ttbr1_el1,
    tcr_el1, mair_el1, amair_el1, vbar_el1, contextidr_el1, cpacr_el1, esr_el1, far_el1,
    afsr0_el1, afsr1_el1, par_el1, tpidr_el0, tpidrro_el0, tpidr_el1, cntkctl_el1,
    cntv_ctl_el0, cntv_cval_el0, csselr_el1, mdscr_el1, mpidr_el1, fpcr, fpsr, q,
});
state_fields!(VcpuSegment { base, limit, selector, attrib });
state_fields!(VcpuDtable { base, limit, _pad });
state_fields!(VcpuSregs {
    cs, ds, es, fs, gs, ss, tr, ldt, gdt, idt, cr0, cr2, cr3, cr4, cr8, efer, apic_base,
    pat, star, lstar, cstar, sfmask, kernel_gs_base, sysenter_cs, sysenter_esp, sysenter_eip,
});
state_fields!(VcpuRunState {
    exit_reason, access_size, complete_pending, request_irq_window, ready_for_irq, gpa_or_port,
    data, data_hi, raw_exit_code, raw_exit_info1, raw_exit_info2, guest_rip,
});
state_fields!(IrqInject { vector, kind, has_error_code, _pad, error_code });

impl SaveState for VcpuXstate {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        out.extend_from_slice(&self.fxsave);
        self.dr6.save(out)?;
        self.dr7.save(out)?;
        self.interrupt_shadow.save(out)?;
        self.pending_len.save(out)?;
        self._pad.save(out)?;
        self.pending.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.fxsave.copy_from_slice(r.take(512)?);
        self.dr6.load(r)?;
        self.dr7.load(r)?;
        self.interrupt_shadow.load(r)?;
        self.pending_len.load(r)?;
        self._pad.load(r)?;
        if !xstate_format_known(self) {
            return Err(SnapError::Version);
        }
        self.pending.load(r)?;
        let pending = self.pending.get(..usize::from(self.pending_len)).ok_or(SnapError::Invalid)?;
        if pending.iter().any(|irq| !matches!(irq.kind, IRQ_KIND_INTR | IRQ_KIND_NMI | IRQ_KIND_EXCEPTION) || irq.has_error_code > 1) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

const MAGIC: &[u8; 8] = b"MKOSVMM\0";
const ARM_MAGIC: &[u8; 8] = b"MKOSARM\0";
const VERSION: u32 = 3;
const LENGTH_OFFSET: usize = MAGIC.len() + size_of::<u32>();
const CHECKSUM_OFFSET: usize = LENGTH_OFFSET + size_of::<u64>();
const BODY_OFFSET: usize = CHECKSUM_OFFSET + size_of::<u32>();

#[derive(Clone, Copy)]
pub(crate) struct Header {
    pub backend: u32,
    pub vcpus: u32,
    pub layout: RamLayout,
    pub slots: u32,
    pub now_ns: u64,
}

state_fields!(Header { backend, vcpus, layout, slots, now_ns });

#[derive(Clone, Copy, Default)]
pub(crate) struct ArmHeader {
    pub vcpus: u32,
    pub ram_bytes: u64,
    pub slots: u32,
    pub counter_hz: u64,
    pub now_ns: u64,
    /// The guest's [`Version`](crate::arm64::gic::Version) of the GIC.
    pub gic: u32,
}

state_fields!(ArmHeader { vcpus, ram_bytes, slots, counter_hz, now_ns, gic });

fn begin(magic: &[u8; 8], header: &impl SaveState) -> Result<Vec<u8>, SnapError> {
    let mut out = magic.to_vec();
    VERSION.save(&mut out)?;
    0u64.save(&mut out)?; // length and checksum, once they are known
    0u32.save(&mut out)?;
    HV_ABI_VERSION.save(&mut out)?;
    header.save(&mut out)?;
    Ok(out)
}

impl ArmHeader {
    pub fn begin(&self) -> Result<Vec<u8>, SnapError> {
        begin(ARM_MAGIC, self)
    }

    pub fn finish(self, mut bytes: Vec<u8>) -> Result<ArmMachineState, SnapError> {
        seal(&mut bytes)?;
        Ok(ArmMachineState { bytes, ram_bytes: self.ram_bytes, vcpus: self.vcpus, counter_hz: self.counter_hz })
    }
}

impl Header {
    pub fn begin(&self) -> Result<Vec<u8>, SnapError> {
        begin(MAGIC, self)
    }

    pub fn finish(self, mut bytes: Vec<u8>) -> Result<MachineState, SnapError> {
        seal(&mut bytes)?;
        Ok(MachineState { bytes, layout: self.layout, vcpus: self.vcpus })
    }
}

/// Fills in the length and the checksum.
pub(crate) fn seal(bytes: &mut [u8]) -> Result<(), SnapError> {
    let len = bytes.len() as u64;
    let checksum = crc32_ieee(bytes.get(BODY_OFFSET..).ok_or(SnapError::Truncated)?);
    bytes[LENGTH_OFFSET..CHECKSUM_OFFSET].copy_from_slice(&len.to_le_bytes());
    bytes[CHECKSUM_OFFSET..BODY_OFFSET].copy_from_slice(&checksum.to_le_bytes());
    Ok(())
}

impl<'a> StateReader<'a> {
    fn snapshot(bytes: &'a [u8], magic: &[u8; 8]) -> Result<Self, SnapError> {
        let mut r = Self::new(bytes);
        if r.take(magic.len())? != magic {
            return Err(SnapError::Invalid);
        }
        if r.read::<u32>()? != VERSION {
            return Err(SnapError::Version);
        }
        let total = r.read::<u64>()?;
        if total > bytes.len() as u64 {
            return Err(SnapError::Truncated);
        }
        if total != bytes.len() as u64 {
            return Err(SnapError::Invalid);
        }
        if r.read::<u32>()? != crc32_ieee(r.rest) {
            return Err(SnapError::Checksum);
        }
        if r.read::<u32>()? != HV_ABI_VERSION {
            return Err(SnapError::Version);
        }
        Ok(r)
    }
}

impl ArmMachineState {
    pub(crate) fn reader(&self) -> Result<(ArmHeader, StateReader<'_>), SnapError> {
        let mut r = StateReader::snapshot(&self.bytes, ARM_MAGIC)?;
        let h: ArmHeader = r.read()?;
        if h.vcpus != self.vcpus || !(1..=HV_MAX_VCPUS_PER_VM).contains(&(h.vcpus as usize))
            || h.counter_hz == 0 || h.counter_hz != self.counter_hz
            || h.ram_bytes != self.ram_bytes || RamLayout::for_ram_bytes(h.ram_bytes).total() != h.ram_bytes {
            return Err(SnapError::Layout);
        }
        Ok((h, r))
    }
}

impl MachineState {
    pub(crate) fn reader(&self) -> Result<(Header, StateReader<'_>), SnapError> {
        let mut r = StateReader::snapshot(&self.bytes, MAGIC)?;
        let mut header = Header { backend: 0, vcpus: 0, layout: self.layout, slots: 0, now_ns: 0 };
        header.load(&mut r)?;
        if header.slots & (1 << DeviceSlot::Net as u32) != 0 {
            return Err(SnapError::Invalid);
        }
        let ram = self.layout.low_end.checked_add(self.layout.high_len).ok_or(SnapError::Layout)?;
        if header.layout != self.layout || self.layout != RamLayout::for_ram_bytes(ram)
            || header.vcpus != self.vcpus || !(1..=HV_MAX_VCPUS_PER_VM).contains(&(self.vcpus as usize)) {
            return Err(SnapError::Layout);
        }
        Ok((header, r))
    }
}

#[cfg(test)]
pub(crate) fn round_trip<T: SaveState>(source: &T, target: &mut T) {
    let mut before = Vec::new();
    source.save(&mut before).unwrap();
    let mut reader = StateReader::new(&before);
    target.load(&mut reader).unwrap();
    reader.finish().unwrap();
    let mut after = Vec::new();
    target.save(&mut after).unwrap();
    assert_eq!(before, after);
}
