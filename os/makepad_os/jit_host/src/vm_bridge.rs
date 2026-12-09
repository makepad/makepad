//! The host side of a Linux guest VM in the JIT image (plan §3.2):
//!
//! - [`PalHypervisor`]: `makepad_os_vmm::HypervisorBackend` over the KernelPalTable v6 entries
//!   (`vm_create`, `vm_map_mem`, `vm_vcpu_ctl`, `vm_vcpu_run`, `vm_inject_irq`, `vm_destroy`).
//! - [`PalStoreIo`]: whole-block store I/O for `StoreExtentBackend` disks (`/vm/*.img`).
//! - The clipboard hook: the window manager's clipboard as the VM's [`ClipboardHost`], and every
//!   host copy (`mkp_wm_clipboard_set`) handed to each running VM's `ClipboardBridge`.
//!
//! [`probe`] brings this host side up once at boot and tears it down: on hardware without SVM
//! or VMX it reports the hypervisor absent and passes.
//!
//! The only `unsafe` here is the guest RAM window: see [`PalRam`].

use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::hv::{
    HvCaps, IrqInject, VcpuRegs, VcpuRunState, VcpuSregs, VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS, VCPU_CTL_KICK, VCPU_CTL_QUERY_CAPS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS,
    VM_MEM_READ, VM_MEM_WRITE,
};
use makepad_os_vmm::virtio_blk::{StoreExtentBackend, StoreExtentIo};
use makepad_os_vmm::vsock_clip::{ClipboardBridge, ClipboardHost, ClipboardPolicy, MIME_TEXT};
use makepad_os_vmm::{HvBackendKind, HypervisorBackend, RamBacking, VmmError};
use std::sync::{Arc, Mutex, Weak};

use crate::wm_bridge::clipboard_bridge;

/// The store extent a VM's root image is installed as.
pub const VM_ROOTFS_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVMRT1");

fn hv(rc: i32) -> Result<(), VmmError> {
    if rc < 0 { Err(VmmError::Hv(rc)) } else { Ok(()) }
}

/// One VM's kernel handle; `vm_destroy` when the last user (the backend or a RAM window) goes.
struct VmHandle {
    pal: &'static KernelPalTable,
    id: u32,
}

impl Drop for VmHandle {
    fn drop(&mut self) {
        let _ = (self.pal.vm_destroy)(self.id);
    }
}

pub struct PalHypervisor {
    vm: Arc<VmHandle>,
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
        Ok(Self { vm: Arc::new(VmHandle { pal, id }) })
    }

    fn ctl<T>(&self, vcpu: u32, op: u32, arg: Option<&mut T>) -> Result<(), VmmError> {
        let (ptr, len) = match arg {
            Some(arg) => ((arg as *mut T).cast::<u8>(), std::mem::size_of::<T>()),
            None => (std::ptr::null_mut(), 0),
        };
        hv((self.vm.pal.vm_vcpu_ctl)(self.vm.id, vcpu, op, ptr, len))
    }
}

impl HypervisorBackend for PalHypervisor {
    fn caps(&mut self) -> Result<HvCaps, VmmError> {
        Self::query_caps(self.vm.pal)
    }

    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
        let size = usize::try_from(len).map_err(|_| VmmError::Hv(-12))?;
        let mut va = 0u64;
        hv((self.vm.pal.vm_map_mem)(self.vm.id, gpa, len, flags, &mut va))?;
        if va == 0 {
            return Err(VmmError::Hv(-12));
        }
        Ok(Box::new(PalRam { _vm: self.vm.clone(), ptr: va as *mut u8, len: size }))
    }

    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        self.ctl::<u8>(vcpu_id, VCPU_CTL_CREATE, None)
    }

    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError> {
        let mut regs = VcpuRegs::default();
        self.ctl(vcpu_id, VCPU_CTL_GET_REGS, Some(&mut regs))?;
        Ok(regs)
    }

    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError> {
        self.ctl(vcpu_id, VCPU_CTL_SET_REGS, Some(&mut regs.clone()))
    }

    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError> {
        let mut sregs = VcpuSregs::default();
        self.ctl(vcpu_id, VCPU_CTL_GET_SREGS, Some(&mut sregs))?;
        Ok(sregs)
    }

    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError> {
        self.ctl(vcpu_id, VCPU_CTL_SET_SREGS, Some(&mut sregs.clone()))
    }

    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError> {
        hv((self.vm.pal.vm_vcpu_run)(self.vm.id, vcpu_id, run))
    }

    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError> {
        hv((self.vm.pal.vm_inject_irq)(self.vm.id, vcpu_id, irq))
    }

    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        self.ctl::<u8>(vcpu_id, VCPU_CTL_KICK, None)
    }
}

/// A VM's guest RAM as the VMM sees it.
///
/// The window `[ptr, ptr + len)` is what `vm_map_mem` returned: kernel-owned frames mapped
/// read-write, never unmapped while the VM exists (`vm_unmap` and `vm_protect` refuse
/// `GuestRam` VMAs), and the VM exists as long as `_vm` does. The guest writes the same frames
/// only while one of this VM's vCPUs is in guest mode; the VMM enters guest mode only from the
/// thread that owns this backing (the VMM thread runs every vCPU in turn), so no slice from here
/// is alive while the guest runs.
struct PalRam {
    _vm: Arc<VmHandle>,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the window is plain memory owned by the VM handle the backing holds; it moves with
// the VMM to its thread and is used there alone (see above).
unsafe impl Send for PalRam {}

impl RamBacking for PalRam {
    fn bytes(&self) -> &[u8] {
        // SAFETY: a live, mapped, read-write window of `len` bytes (see `PalRam`).
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above; `&mut self` makes this the only slice.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

/// Store blocks through the PAL, for a `StoreExtentBackend` disk.
pub struct PalStoreIo {
    pal: &'static KernelPalTable,
}

impl StoreExtentIo for PalStoreIo {
    fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
        (self.pal.store_read_ext)(lba, dst.as_mut_ptr(), dst.len()) == 0
    }

    fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool {
        (self.pal.store_write_ext)(lba, src.as_ptr(), src.len(), u32::from(flush)) == 0
    }
}

/// The store extent `extent_id` as a disk; `None` when the store has no such extent.
pub fn open_store_disk(pal: &'static KernelPalTable, extent_id: u64) -> Option<StoreExtentBackend<PalStoreIo>> {
    let (mut lba, mut blocks, mut byte_len) = (0u64, 0u64, 0u64);
    if (pal.store_find_extent)(extent_id, &mut lba, &mut blocks, &mut byte_len) != 0 {
        return None;
    }
    StoreExtentBackend::new(PalStoreIo { pal }, lba, blocks, byte_len)
}

/// The window manager's clipboard (slot 0) as a VM sees it: UTF-8 text.
pub struct WmClipboardHost;

impl ClipboardHost for WmClipboardHost {
    fn read(&self) -> Vec<(String, Vec<u8>)> {
        let len = clipboard_bridge::clipboard_read(0, 0, true, &mut []);
        let Ok(len) = usize::try_from(len) else { return Vec::new() };
        let mut data = vec![0u8; len];
        let read = clipboard_bridge::clipboard_read(0, 0, true, &mut data);
        match usize::try_from(read) {
            Ok(n) if n == len && std::str::from_utf8(&data).is_ok() && n > 0 => vec![(MIME_TEXT.to_string(), data)],
            _ => Vec::new(),
        }
    }

    fn write(&self, entries: &[(String, Vec<u8>)]) {
        let text = entries.iter().find(|(mime, _)| mime == MIME_TEXT).map_or(&[][..], |(_, data)| data.as_slice());
        let _ = clipboard_bridge::clipboard_set(0, text);
    }
}

/// The clipboard bridges of the running VMs; a VM's bridge leaves when the VM drops it.
static VM_CLIPBOARDS: Mutex<Vec<Weak<ClipboardBridge>>> = Mutex::new(Vec::new());

fn vm_clipboards() -> std::sync::MutexGuard<'static, Vec<Weak<ClipboardBridge>>> {
    VM_CLIPBOARDS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A clipboard bridge for one VM over the window manager's clipboard, fed every host copy.
pub fn attach_clipboard(policy: ClipboardPolicy) -> Arc<ClipboardBridge> {
    let bridge = Arc::new(ClipboardBridge::new(Arc::new(WmClipboardHost), policy));
    let mut list = vm_clipboards();
    list.retain(|weak| weak.strong_count() > 0);
    list.push(Arc::downgrade(&bridge));
    bridge
}

/// The window manager's clipboard changed (`mkp_wm_clipboard_set`): text copies go to each
/// running VM, as its policy allows. Cheap with no VM: one lock, an empty list.
pub fn host_clipboard_changed(slot: u32, data: &[u8]) {
    if slot != 0 || std::str::from_utf8(data).is_err() {
        return;
    }
    let bridges: Vec<Arc<ClipboardBridge>> = vm_clipboards().iter().filter_map(Weak::upgrade).collect();
    for bridge in bridges {
        bridge.host_copied(vec![(MIME_TEXT.to_string(), data.to_vec())]);
    }
}

/// Brings one VM's host side up and down: the hypervisor's caps, a VM with 2 MiB of zeroed
/// RAM and vCPU 0, the root image disk if the store holds one, and a host copy reaching the
/// VM's clipboard bridge. Without a hypervisor it reports that and passes.
pub fn probe(pal: &'static KernelPalTable) -> Result<String, String> {
    let caps = match PalHypervisor::query_caps(pal) {
        Ok(caps) => caps,
        Err(VmmError::Hv(-38)) => return Ok("no hardware hypervisor on this machine (-ENOSYS)".to_string()),
        Err(err) => return Err(format!("the hypervisor's caps: {err:?}")),
    };
    let engine = match HvBackendKind::from_u32(caps.backend) {
        HvBackendKind::AmdSvm => "SVM+NPT",
        HvBackendKind::IntelVmx => "VMX+EPT",
        HvBackendKind::Arm64El2 => "EL2",
        HvBackendKind::None => return Ok("the hypervisor reports no engine".to_string()),
    };
    let mut vm = PalHypervisor::create(pal).map_err(|e| format!("vm_create: {e:?}"))?;
    let ram = vm.map_ram(0, 2 << 20, VM_MEM_READ | VM_MEM_WRITE).map_err(|e| format!("vm_map_mem: {e:?}"))?;
    if ram.bytes().len() != 2 << 20 || ram.bytes().iter().any(|&b| b != 0) {
        return Err("guest RAM is not 2 MiB of zeros".to_string());
    }
    vm.create_vcpu(0).map_err(|e| format!("vCPU 0: {e:?}"))?;
    let regs = vm.get_regs(0).map_err(|e| format!("vCPU 0 regs: {e:?}"))?;
    drop(ram);
    drop(vm);
    let disk = match open_store_disk(pal, VM_ROOTFS_EXTENT_ID) {
        Some(disk) => format!("root image {} MiB", makepad_os_vmm::virtio_blk::BlockBackend::len(&disk) >> 20),
        None => "no root image in the store".to_string(),
    };
    let clipboard = attach_clipboard(ClipboardPolicy::HostToGuestOnly);
    host_clipboard_changed(0, b"vm probe");
    if clipboard.stats().pushed_to_guest != 1 {
        return Err("a host copy did not reach the VM's clipboard bridge".to_string());
    }
    Ok(format!("{engine}, {} vCPUs max, VM created and destroyed, rip {:#x}, {disk}", caps.max_vcpus, regs.rip))
}
