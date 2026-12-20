//! Kernel PAL hypervisor and snapshot adapter shared by the console guest and VM diagnostics.
use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::hv::{
    guest_ram_fill, guest_ram_read, guest_ram_write, HvCaps, IrqInject, VcpuRegs, VcpuRunState, VcpuSregs, VcpuXstate, HV_MAX_VCPUS_PER_VM,
    VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS, VCPU_CTL_GET_XSTATE, VCPU_CTL_KICK, VCPU_CTL_QUERY_CAPS,
    VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS, VCPU_CTL_SET_XSTATE,
};
use makepad_os_vmm::{HypervisorBackend, RamBacking, VcpuHandle, VmTemplate, VmmError};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;

fn hv(rc: i32) -> Result<(), VmmError> {
    if rc < 0 { Err(VmmError::Hv(rc)) } else { Ok(()) }
}

/// The backend, RAM windows, vCPUs and kickers all keep this VM alive.
struct VmHandle {
    pal: &'static KernelPalTable,
    id: u32,
    destroy: extern "C" fn(u32) -> i32,
    ram_error: AtomicI32,
}

impl Drop for VmHandle {
    fn drop(&mut self) {
        let _ = (self.destroy)(self.id);
    }
}

impl VmHandle {
    // RamBacking has no error return. Stop the VM on the first failed transfer
    // and surface its errno to every vCPU, including those already running.
    fn fail_ram(&self, rc: i32) {
        if self.ram_error.compare_exchange(0, rc, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            eprintln!("guest RAM access failed: {rc}");
            for id in 0..HV_MAX_VCPUS_PER_VM {
                let _ = self.kick(id as u32);
            }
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

struct PalVcpu {
    vm: Arc<VmHandle>,
    id: u32,
}

impl VcpuHandle for PalVcpu {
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
        hv(self.vm.ram_error.load(Ordering::Acquire))?;
        hv((self.vm.pal.vm_vcpu_run)(self.vm.id, self.id, run))?;
        hv(self.vm.ram_error.load(Ordering::Acquire))
    }

    fn inject_irq(&mut self, irq: &IrqInject) -> Result<(), VmmError> {
        hv((self.vm.pal.vm_inject_irq)(self.vm.id, self.id, irq))
    }

    fn kicker(&self) -> Box<dyn Fn() + Send + Sync> {
        let vm = self.vm.clone();
        let id = self.id;
        Box::new(move || {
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
}

impl PalHypervisor {
    /// What the kernel's hypervisor offers (`-ENOSYS` without SVM / VMX).
    pub fn query_caps(pal: &'static KernelPalTable) -> Result<HvCaps, VmmError> {
        let mut caps = HvCaps::default();
        hv((pal.vm_vcpu_ctl)(0, 0, VCPU_CTL_QUERY_CAPS, (&mut caps as *mut HvCaps).cast(), std::mem::size_of::<HvCaps>()))?;
        Ok(caps)
    }

    /// A new, empty VM (`-EPERM` from a Hard-RT thread).
    pub fn create(pal: &'static KernelPalTable) -> Result<Self, VmmError> {
        let mut id = 0u32;
        hv((pal.vm_create)(0, &mut id))?;
        Ok(Self::new(pal, id, RamSlots::Mapped(Vec::new())))
    }

    fn new(pal: &'static KernelPalTable, id: u32, slots: RamSlots) -> Self {
        let vm = Arc::new(VmHandle { pal, id, destroy: pal.vm_destroy, ram_error: AtomicI32::new(0) });
        Self { vm, slots, vcpus: [const { None }; HV_MAX_VCPUS_PER_VM], taken: 0 }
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
    fn caps(&mut self) -> Result<HvCaps, VmmError> {
        Self::query_caps(self.vm.pal)
    }

    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
        let RamSlots::Mapped(slots) = &mut self.slots else { return Err(VmmError::Hv(-22)) };
        let size = usize::try_from(len).map_err(|_| VmmError::Hv(-12))?;
        if size == 0 || size > isize::MAX as usize || !size.is_multiple_of(std::mem::size_of::<AtomicU64>()) {
            return Err(VmmError::Hv(-22));
        }
        let mut va = 0u64;
        hv((self.vm.pal.vm_map_mem)(self.vm.id, gpa, len, flags, &mut va))?;
        let base = usize::try_from(va).map_err(|_| VmmError::Hv(-12))?;
        if base == 0 || !base.is_multiple_of(std::mem::align_of::<AtomicU64>()) || base.checked_add(size).is_none() {
            return Err(VmmError::Hv(-12));
        }
        slots.push((gpa, len));
        Ok(Box::new(PalRam { vm: self.vm.clone(), view: RamView::Mapped(base), len: size }))
    }

    fn attach_ram(&mut self, gpa: u64, len: u64) -> Result<Box<dyn RamBacking>, VmmError> {
        let RamSlots::Inherited(slots) = &self.slots else { return Err(VmmError::Hv(-22)) };
        if !slots.contains(&(gpa, len)) {
            return Err(VmmError::Hv(-22));
        }
        Ok(Box::new(PalRam { vm: self.vm.clone(), view: RamView::Clone(gpa), len: len as usize }))
    }

    fn freeze(self: Box<Self>) -> Result<Arc<dyn VmTemplate>, VmmError> {
        let Self { vm, slots, vcpus, .. } = *self;
        let slots = match slots {
            RamSlots::Mapped(slots) => slots.into(),
            RamSlots::Inherited(slots) => slots,
        };
        // Release untaken vCPUs. Any remaining owner could still use a host
        // mapping or run a vCPU after vm_freeze removes the VM's host views.
        drop(vcpus);
        let mut vm = Arc::try_unwrap(vm).map_err(|_| VmmError::Hv(-16))?;
        hv(vm.ram_error.load(Ordering::Acquire))?;
        let mut id = 0;
        hv((vm.pal.vm_freeze)(vm.id, &mut id))?;
        vm.id = id;
        vm.destroy = vm.pal.vm_template_drop;
        Ok(Arc::new(PalTemplate { vm, slots }))
    }

    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        let index = self.index(vcpu_id)?;
        self.vm.ctl::<u8>(vcpu_id, VCPU_CTL_CREATE, None)?;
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

/// Only the original VM has a host mapping. A clone's GPA follows the
/// kernel's current nested leaf, including copies made by a guest write.
enum RamView<M> {
    Mapped(M),
    Clone(u64),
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
            RamView::Clone(gpa) => RamView::Clone(gpa + offset as u64),
        }
    }

    fn write_clone(&self, gpa: u64, src: &[u8]) -> bool {
        let rc = (self.vm.pal.vm_mem_write)(self.vm.id, gpa, src.as_ptr(), src.len());
        if rc < 0 {
            self.vm.fail_ram(rc);
            return false;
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
            RamView::Clone(gpa) => {
                let rc = (self.vm.pal.vm_mem_read)(self.vm.id, gpa, dst.as_mut_ptr(), dst.len());
                if rc < 0 {
                    dst.fill(0);
                    self.vm.fail_ram(rc);
                }
            }
        }
    }

    fn write(&self, offset: usize, src: &[u8]) {
        match self.access(offset, src.len()) {
            RamView::Mapped(words) => guest_ram_write(words, offset, src),
            RamView::Clone(gpa) => { self.write_clone(gpa, src); }
        }
    }

    fn fill(&self, offset: usize, len: usize, byte: u8) {
        match self.access(offset, len) {
            RamView::Mapped(words) => guest_ram_fill(words, offset, len, byte),
            RamView::Clone(gpa) => {
                let block = [byte; 4096];
                for at in (0..len).step_by(block.len()) {
                    let n = (len - at).min(block.len());
                    if !self.write_clone(gpa + at as u64, &block[..n]) { break; }
                }
            }
        }
    }
}
