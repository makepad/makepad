// SPDX-License-Identifier: MIT OR Apache-2.0
//! PAL adapter shared by the console, VM diagnostics and DevHub workers.
use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::hv::{
    HvBackendKind, HvMemRange, HvRamStats, HV_FEAT_DEMAND_RAM, VCPU_CTL_DISCARD_RAM, VCPU_CTL_RAM_STATS, VM_MEM_DEMAND, HvSharedFrame, HV_FEAT_SHARED_FRAME, VCPU_CTL_ALLOC_FRAME, VCPU_CTL_IMPORT_FRAME,
    VCPU_CTL_REVOKE_FRAMES, VCPU_CTL_FREE_FRAME, VcpuRegsArm64, VCPU_CTL_GET_REGS_ARM64, VCPU_CTL_SET_REGS_ARM64,
    guest_ram_fill, guest_ram_read, guest_ram_write, HvCaps, IrqInject, VcpuRegs, VcpuRunState, VcpuSregs, VcpuXstate, HV_MAX_MEM_SLOT_BYTES, HV_MAX_VCPUS_PER_VM,
    VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS, VCPU_CTL_GET_XSTATE, VCPU_CTL_KICK, VCPU_CTL_QUERY_CAPS,
    VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS, VCPU_CTL_SET_XSTATE,
};
use makepad_os_vmm::{HypervisorBackend, RamBacking, RamControl, VcpuHandle, VmFrames, VmTemplate, VmmError};
use std::sync::atomic::{fence, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
#[path = "pal_hypervisor/pci.rs"]
mod pci;

fn hv(rc: i32) -> Result<(), VmmError> {
    if rc < 0 { Err(VmmError::Hv(rc)) } else { Ok(()) }
}

const _: () = assert!(HV_MAX_VCPUS_PER_VM <= u32::BITS as usize);

/// Tells when guests gave RAM back to the host. A page that goes back between a reading of a
/// guest's RAM and one of the host's free RAM is in both. Neither side ever waits for the other.
pub struct Reclaims { begun: AtomicU64, ended: AtomicU64 }

/// Every guest's, on this host.
pub static RECLAIMS: Reclaims = Reclaims::new();

impl Reclaims {
    pub const fn new() -> Self { Self { begun: AtomicU64::new(0), ended: AtomicU64::new(0) } }

    /// Runs `reclaim`, which gives guest RAM back to the host.
    pub fn during<O>(&self, reclaim: impl FnOnce() -> O) -> O {
        self.begun.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let out = reclaim();
        self.ended.fetch_add(1, Ordering::SeqCst);
        out
    }

    /// What `sample` read, unless RAM went back meanwhile.
    pub fn sample<O>(&self, sample: impl FnOnce() -> O) -> Option<O> {
        // In this order: equal counts say that none ran when `ended` was read.
        let ended = self.ended.load(Ordering::SeqCst);
        if self.begun.load(Ordering::SeqCst) != ended { return None; }
        let out = sample();
        fence(Ordering::SeqCst);
        (self.begun.load(Ordering::SeqCst) == ended).then_some(out)
    }
}

/// RAM windows, frame pins and vCPUs all keep this VM alive.
struct VmHandle {
    pal: &'static KernelPalTable,
    id: u32,
    destroy: extern "C" fn(u32) -> i32,
    created: AtomicU32,
    fault: AtomicI32,
}

impl Drop for VmHandle {
    fn drop(&mut self) {
        let _ = (self.destroy)(self.id);
    }
}

impl VmHandle {
    // Stop the VM on the first failed RAM transfer or revoke. A vCPU
    // entering the kernel after the kick checks the fault again on exit.
    fn record_fault(&self, rc: i32) {
        if rc >= 0 || self.fault.compare_exchange(0, rc, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        eprintln!("guest PAL fault: {rc}");
        let mut ids = self.created.load(Ordering::Acquire);
        while ids != 0 {
            let _ = self.kick(ids.trailing_zeros());
            ids &= ids - 1;
        }
    }

    fn ctl<T>(&self, vcpu: u32, op: u32, arg: Option<&mut T>) -> Result<(), VmmError> {
        let (ptr, len) = match arg {
            Some(arg) => ((arg as *mut T).cast::<u8>(), std::mem::size_of::<T>()),
            None => (std::ptr::null_mut(), 0),
        };
        hv((self.pal.vm_vcpu_ctl)(self.id, vcpu, op, ptr, len))
    }

    fn kick(&self, vcpu: u32) -> Result<(), VmmError> {
        self.ctl::<u8>(vcpu, VCPU_CTL_KICK, None)
    }
}

impl VmFrames for VmHandle {
    fn allocate(&self) -> Result<HvSharedFrame, VmmError> {
        hv(self.fault.load(Ordering::Acquire))?;
        let mut pin = HvSharedFrame::default();
        self.ctl(0, VCPU_CTL_ALLOC_FRAME, Some(&mut pin))?;
        Ok(pin)
    }

    fn import(&self, gpa: u64, pin: &HvSharedFrame) -> Result<(), VmmError> {
        hv(self.fault.load(Ordering::Acquire))?;
        let mut frame = HvSharedFrame { ipa: gpa, ..*pin };
        self.ctl(0, VCPU_CTL_IMPORT_FRAME, Some(&mut frame))
    }

    // Teardown stays available after faults, including a failed import.
    fn revoke(&self, gpa: u64, len: u64) -> Result<(), VmmError> {
        let mut span = HvSharedFrame { ipa: gpa, len, ..Default::default() };
        self.ctl(0, VCPU_CTL_REVOKE_FRAMES, Some(&mut span))
    }

    fn free(&self, pin: &HvSharedFrame) -> Result<(), VmmError> {
        let mut frame = *pin;
        self.ctl(0, VCPU_CTL_FREE_FRAME, Some(&mut frame))
    }

    fn faulted(&self) -> bool { self.fault.load(Ordering::Acquire) != 0 }
    fn record_fault(&self, rc: i32) { self.record_fault(rc) }
}

impl RamControl for VmHandle {
    fn page_size(&self) -> u64 { self.pal.page_size }

    fn discard(&self, ranges: &[HvMemRange]) -> Result<(), VmmError> {
        hv(self.fault.load(Ordering::Acquire))?;
        // The control op only reads the records.
        hv(RECLAIMS.during(|| (self.pal.vm_vcpu_ctl)(self.id, 0, VCPU_CTL_DISCARD_RAM, ranges.as_ptr().cast_mut().cast(), std::mem::size_of_val(ranges))))
    }

    fn stats(&self) -> Result<HvRamStats, VmmError> {
        let mut stats = HvRamStats::default();
        self.ctl(0, VCPU_CTL_RAM_STATS, Some(&mut stats))?;
        Ok(stats)
    }
}

struct PalVcpu {
    vm: Arc<VmHandle>,
    id: u32,
}

impl VcpuHandle for PalVcpu {
    fn get_regs_arm64(&mut self) -> Result<VcpuRegsArm64, VmmError> {
        let mut regs = VcpuRegsArm64::default();
        self.vm.ctl(self.id, VCPU_CTL_GET_REGS_ARM64, Some(&mut regs))?;
        Ok(regs)
    }

    fn set_regs_arm64(&mut self, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
        let mut regs = *regs;
        self.vm.ctl(self.id, VCPU_CTL_SET_REGS_ARM64, Some(&mut regs))
    }

    fn get_regs(&mut self) -> Result<VcpuRegs, VmmError> {
        let mut regs = VcpuRegs::default();
        self.vm.ctl(self.id, VCPU_CTL_GET_REGS, Some(&mut regs))?;
        Ok(regs)
    }

    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), VmmError> {
        let mut regs = *regs;
        self.vm.ctl(self.id, VCPU_CTL_SET_REGS, Some(&mut regs))
    }

    fn get_sregs(&mut self) -> Result<VcpuSregs, VmmError> {
        let mut sregs = VcpuSregs::default();
        self.vm.ctl(self.id, VCPU_CTL_GET_SREGS, Some(&mut sregs))?;
        Ok(sregs)
    }

    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), VmmError> {
        let mut sregs = *sregs;
        self.vm.ctl(self.id, VCPU_CTL_SET_SREGS, Some(&mut sregs))
    }

    fn get_xstate(&mut self) -> Result<VcpuXstate, VmmError> {
        let mut xstate = VcpuXstate::default();
        self.vm.ctl(self.id, VCPU_CTL_GET_XSTATE, Some(&mut xstate))?;
        Ok(xstate)
    }

    fn set_xstate(&mut self, xstate: &VcpuXstate) -> Result<(), VmmError> {
        let mut xstate = *xstate;
        self.vm.ctl(self.id, VCPU_CTL_SET_XSTATE, Some(&mut xstate))
    }

    fn run(&mut self, run: &mut VcpuRunState) -> Result<(), VmmError> {
        hv(self.vm.fault.load(Ordering::Acquire))?;
        hv((self.vm.pal.vm_vcpu_run)(self.vm.id, self.id, run))?;
        hv(self.vm.fault.load(Ordering::Acquire))
    }

    fn inject_irq(&mut self, irq: &IrqInject) -> Result<(), VmmError> {
        hv((self.vm.pal.vm_inject_irq)(self.vm.id, self.id, irq))
    }

    fn kicker(&self) -> Box<dyn Fn() + Send + Sync> {
        let vm = Arc::downgrade(&self.vm);
        let id = self.id;
        Box::new(move || {
            let Some(vm) = vm.upgrade() else { return };
            if let Err(err) = vm.kick(id) {
                eprintln!("vCPU {id} kick failed: {err:?}");
            }
        })
    }
}

/// Remember exact (GPA, length) pairs so a restore cannot attach a forged slot.
enum RamSlots {
    Mapped(Vec<(u64, u64)>),
    Inherited(Arc<[(u64, u64)]>),
}

struct PalTemplate {
    vm: VmHandle,
    slots: Arc<[(u64, u64)]>,
}

impl VmTemplate for PalTemplate {
    fn spawn(&self) -> Result<Box<dyn HypervisorBackend + Send>, VmmError> {
        let mut id = 0;
        hv((self.vm.pal.vm_clone)(self.vm.id, &mut id))?;
        Ok(Box::new(PalHypervisor::new(self.vm.pal, id, RamSlots::Inherited(self.slots.clone()))))
    }
}

pub struct PalHypervisor {
    vm: Arc<VmHandle>,
    slots: RamSlots,
    vcpus: [Option<PalVcpu>; HV_MAX_VCPUS_PER_VM],
    taken: u32,
    #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
    mode: pci::hardware::Mode,
}

impl PalHypervisor {
    /// Discover the running backend before allocating any machine resources.
    pub fn query_caps(pal: &'static KernelPalTable) -> Result<HvCaps, VmmError> {
        let mut caps = HvCaps::default();
        hv((pal.vm_vcpu_ctl)(0, 0, VCPU_CTL_QUERY_CAPS, (&mut caps as *mut HvCaps).cast(), std::mem::size_of::<HvCaps>()))?;
        Ok(caps)
    }

    pub fn supports_frames(pal: &'static KernelPalTable) -> bool {
        pal.version >= 15 && Self::query_caps(pal).is_ok_and(|caps| {
            caps.features & HV_FEAT_SHARED_FRAME != 0 && match HvBackendKind::from_u32(caps.backend) {
                HvBackendKind::Arm64El2 => cfg!(target_arch = "aarch64") && pal.page_size == 16384,
                HvBackendKind::AmdSvm | HvBackendKind::IntelVmx => cfg!(target_arch = "x86_64") && pal.page_size == 4096,
                HvBackendKind::None => false,
            }
        })
    }

    /// Check the concrete frame issuer before interpreting a direct map.
    pub fn frame_owner(hv: &dyn HypervisorBackend) -> Option<Arc<dyn VmFrames>> {
        let owner = hv.shared_frames()?;
        let issuer: &dyn std::any::Any = &*owner;
        issuer.is::<VmHandle>().then_some(owner)
    }

    /// A new, empty VM (`-EPERM` from a Hard-RT thread).
    pub fn create(pal: &'static KernelPalTable) -> Result<Self, VmmError> {
        if cfg!(target_arch = "aarch64") && pal.version < 15 { return Err(VmmError::Hv(-38)); }
        let mut id = 0u32;
        hv((pal.vm_create)(0, &mut id))?;
        Ok(Self::new(pal, id, RamSlots::Mapped(Vec::new())))
    }

    fn new(pal: &'static KernelPalTable, id: u32, slots: RamSlots) -> Self {
        let vm = Arc::new(VmHandle { pal, id, destroy: pal.vm_destroy, created: AtomicU32::new(0), fault: AtomicI32::new(0) });
        Self {
            vm, slots, vcpus: [const { None }; HV_MAX_VCPUS_PER_VM], taken: 0,
            #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
            mode: pci::hardware::Mode::Ordinary,
        }
    }

    fn index(&self, id: u32) -> Result<usize, VmmError> {
        if id as usize >= self.vcpus.len() {
            return Err(VmmError::Hv(-22));
        }
        if self.taken & (1 << id) != 0 {
            return Err(VmmError::Hv(-16));
        }
        Ok(id as usize)
    }

    fn vcpu(&mut self, id: u32) -> Result<&mut PalVcpu, VmmError> {
        let index = self.index(id)?;
        self.vcpus[index].as_mut().ok_or(VmmError::Hv(-22))
    }
}

impl HypervisorBackend for PalHypervisor {
    #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
    fn take_pci(&mut self, notify: Arc<makepad_os_vmm::vsock_bridge::Notify>)
        -> Result<Option<Box<dyn makepad_os_vmm::pci::AssignedDevice>>, VmmError> {
        self.take_reserved(notify)
    }

    fn shared_frames(&self) -> Option<Arc<dyn VmFrames>> {
        #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
        if !matches!(self.mode, pci::hardware::Mode::Ordinary) { return None; }
        Self::supports_frames(self.vm.pal).then(|| self.vm.clone() as Arc<dyn VmFrames>)
    }

    fn ram_control(&self) -> Option<Arc<dyn RamControl>> {
        // An assigned device reaches RAM without a fault, so its VM needs all of it present.
        #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
        if !matches!(self.mode, pci::hardware::Mode::Ordinary) { return None; }
        Self::query_caps(self.vm.pal).is_ok_and(|caps| caps.features & HV_FEAT_DEMAND_RAM != 0)
            .then(|| self.vm.clone() as Arc<dyn RamControl>)
    }

    fn get_regs_arm64(&mut self, id: u32) -> Result<VcpuRegsArm64, VmmError> {
        self.vcpu(id)?.get_regs_arm64()
    }

    fn set_regs_arm64(&mut self, id: u32, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
        self.vcpu(id)?.set_regs_arm64(regs)
    }

    fn caps(&mut self) -> Result<HvCaps, VmmError> {
        Self::query_caps(self.vm.pal)
    }

    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
        hv(self.vm.fault.load(Ordering::Acquire))?;
        let RamSlots::Mapped(slots) = &mut self.slots else { return Err(VmmError::Hv(-22)) };
        let size = usize::try_from(len).map_err(|_| VmmError::Hv(-12))?;
        if size == 0 || size > isize::MAX as usize || gpa.checked_add(len).is_none()
            || !(gpa | len).is_multiple_of(self.vm.pal.page_size)
        {
            return Err(VmmError::Hv(-22));
        }
        let mut va = 0u64;
        let view = if cfg!(target_arch = "aarch64") {
            // The PAL allocates one buddy block per slot, but none for demand RAM, which
            // takes slots as large as they go: a VM has few. The VMM sees adjacent slots
            // as one span via vm_mem_read / vm_mem_write.
            let mut offset = 0;
            while offset < len {
                let left = len - offset;
                let mut bytes = if flags & VM_MEM_DEMAND != 0 { left.min(HV_MAX_MEM_SLOT_BYTES) } else { (1u64 << left.ilog2()).min(1 << 30) };
                loop {
                    let rc = (self.vm.pal.vm_map_mem)(self.vm.id, gpa + offset, bytes, flags, &mut va);
                    if rc != -12 || bytes <= self.vm.pal.page_size {
                        // PAL has no unmap. A partially installed span must
                        // never run or become part of a frozen template.
                        if offset != 0 && rc < 0 { self.vm.record_fault(rc); }
                        hv(rc)?;
                        break;
                    }
                    bytes = (bytes / 2).next_multiple_of(self.vm.pal.page_size);
                }
                offset += bytes;
            }
            RamView::Guest(gpa)
        } else {
            hv((self.vm.pal.vm_map_mem)(self.vm.id, gpa, len, flags, &mut va))?;
            if flags & VM_MEM_DEMAND != 0 {
                slots.push((gpa, len));
                return Ok(Box::new(PalRam { vm: self.vm.clone(), view: RamView::Guest(gpa), len: size }));
            }
            let base = usize::try_from(va).map_err(|_| VmmError::Hv(-12))?;
            if base == 0 || !base.is_multiple_of(std::mem::align_of::<AtomicU64>()) || base.checked_add(size).is_none() {
                self.vm.record_fault(-12);
                return Err(VmmError::Hv(-12));
            }
            RamView::Mapped(base)
        };
        slots.push((gpa, len));
        Ok(Box::new(PalRam { vm: self.vm.clone(), view, len: size }))
    }

    fn attach_ram(&mut self, gpa: u64, len: u64) -> Result<Box<dyn RamBacking>, VmmError> {
        let RamSlots::Inherited(slots) = &self.slots else { return Err(VmmError::Hv(-22)) };
        if !slots.contains(&(gpa, len)) {
            return Err(VmmError::Hv(-22));
        }
        Ok(Box::new(PalRam { vm: self.vm.clone(), view: RamView::Guest(gpa), len: len as usize }))
    }

    fn freeze(self: Box<Self>) -> Result<Arc<dyn VmTemplate>, VmmError> {
        #[cfg(all(not(test), target_arch = "x86_64", feature = "gpu-pci"))]
        if !matches!(self.mode, pci::hardware::Mode::Ordinary) { return Err(VmmError::Hv(-16)); }
        let Self { vm, slots, vcpus, .. } = *self;
        let slots = match slots {
            RamSlots::Mapped(slots) => slots.into(),
            RamSlots::Inherited(slots) => slots,
        };
        // Release untaken vCPUs. Any remaining owner could still use a host
        // mapping or run a vCPU after vm_freeze removes the VM's host views.
        drop(vcpus);
        let mut vm = Arc::try_unwrap(vm).map_err(|_| VmmError::Hv(-16))?;
        hv(vm.fault.load(Ordering::Acquire))?;
        let mut id = 0;
        hv((vm.pal.vm_freeze)(vm.id, &mut id))?;
        vm.id = id;
        vm.destroy = vm.pal.vm_template_drop;
        Ok(Arc::new(PalTemplate { vm, slots }))
    }

    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        let index = self.index(vcpu_id)?;
        hv(self.vm.fault.load(Ordering::Acquire))?;
        self.vm.ctl::<u8>(vcpu_id, VCPU_CTL_CREATE, None)?;
        self.vm.created.fetch_or(1 << vcpu_id, Ordering::Release);
        self.vcpus[index] = Some(PalVcpu { vm: self.vm.clone(), id: vcpu_id });
        Ok(())
    }

    fn take_vcpu(&mut self, vcpu_id: u32) -> Result<Box<dyn VcpuHandle>, VmmError> {
        let index = self.index(vcpu_id)?;
        let vcpu = self.vcpus[index].take().ok_or(VmmError::Hv(-22))?;
        self.taken |= 1 << vcpu_id;
        Ok(Box::new(vcpu))
    }

    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError> {
        self.vcpu(vcpu_id)?.get_regs()
    }

    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_regs(regs)
    }

    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError> {
        self.vcpu(vcpu_id)?.get_sregs()
    }

    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_sregs(sregs)
    }

    fn get_xstate(&mut self, vcpu_id: u32) -> Result<VcpuXstate, VmmError> {
        self.vcpu(vcpu_id)?.get_xstate()
    }

    fn set_xstate(&mut self, vcpu_id: u32, xstate: &VcpuXstate) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_xstate(xstate)
    }

    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.run(run)
    }

    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.inject_irq(irq)
    }

    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        let vcpu = self.vcpu(vcpu_id)?;
        vcpu.vm.kick(vcpu.id)
    }
}

/// Only an original x86 VM without demand RAM has a host mapping. A clone's GPA follows the
/// kernel's current nested leaf, including copies made by a guest write.
enum RamView<M> {
    Mapped(M),
    Guest(u64),
}

struct PalRam {
    vm: Arc<VmHandle>,
    view: RamView<usize>,
    len: usize,
}

impl PalRam {
    fn access(&self, offset: usize, len: usize) -> RamView<&[AtomicU64]> {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        match self.view {
            RamView::Mapped(base) => {
                // SAFETY: map_ram checked the length, alignment and address range.
                // Our VmHandle reference excludes both freeze and destruction.
                let words = unsafe { std::slice::from_raw_parts(base as *const AtomicU64, self.len / std::mem::size_of::<AtomicU64>()) };
                RamView::Mapped(words)
            }
            RamView::Guest(gpa) => RamView::Guest(gpa + offset as u64),
        }
    }

    fn write_guest(&self, mut gpa: u64, src: &[u8]) -> bool {
        // The ARM PAL uses kernel scratch. Keep each transfer to one page.
        for part in src.chunks(self.vm.pal.page_size as usize) {
            let rc = (self.vm.pal.vm_mem_write)(self.vm.id, gpa, part.as_ptr(), part.len());
            if rc < 0 {
                self.vm.record_fault(rc);
                return false;
            }
            gpa += part.len() as u64;
        }
        true
    }
}

impl RamBacking for PalRam {
    fn len(&self) -> usize {
        self.len
    }

    fn read(&self, offset: usize, dst: &mut [u8]) {
        match self.access(offset, dst.len()) {
            RamView::Mapped(words) => guest_ram_read(words, offset, dst),
            RamView::Guest(mut gpa) => {
                for part in dst.chunks_mut(self.vm.pal.page_size as usize) {
                    let rc = (self.vm.pal.vm_mem_read)(self.vm.id, gpa, part.as_mut_ptr(), part.len());
                    if rc < 0 {
                        dst.fill(0);
                        self.vm.record_fault(rc);
                        return;
                    }
                    gpa += part.len() as u64;
                }
            }
        }
    }

    fn write(&self, offset: usize, src: &[u8]) {
        match self.access(offset, src.len()) {
            RamView::Mapped(words) => guest_ram_write(words, offset, src),
            RamView::Guest(gpa) => { self.write_guest(gpa, src); }
        }
    }

    fn fill(&self, offset: usize, len: usize, byte: u8) {
        match self.access(offset, len) {
            RamView::Mapped(words) => guest_ram_fill(words, offset, len, byte),
            RamView::Guest(gpa) => {
                let block = [byte; 4096];
                for at in (0..len).step_by(block.len()) {
                    let n = (len - at).min(block.len());
                    if !self.write_guest(gpa + at as u64, &block[..n]) { break; }
                }
            }
        }
    }
}
