//! The host side of a Linux guest VM in the JIT image (plan §3.2):
//!
//! - [`PalHypervisor`]: `makepad_os_vmm::HypervisorBackend` over the KernelPalTable v6
//!   hypervisor and v15 snapshot entries.
//! - [`PalStoreIo`]: whole-block store I/O for `StoreExtentBackend` disks (`/vm/*.img`).
//! - The clipboard hook: the window manager's clipboard as the VM's [`ClipboardHost`], and every
//!   host copy (`mkp_wm_clipboard_set`) handed to each running VM's `ClipboardBridge`.
//!
//! [`probe`] brings this host side up once at boot and tears it down: on hardware without SVM
//! or VMX it reports the hypervisor absent and passes.

use crate::pal_hypervisor::PalHypervisor;
use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::hv::{VM_MEM_READ, VM_MEM_WRITE};
use makepad_os_vmm::virtio_blk::{BlockBackend, StoreExtentBackend, StoreExtentIo};
use makepad_os_vmm::vsock_clip::{ClipboardBridge, ClipboardHost, ClipboardPolicy, MIME_TEXT};
use makepad_os_vmm::{HvBackendKind, HypervisorFactory, VmmError};
use std::sync::{Arc, Mutex, Weak};

use crate::wm_bridge::clipboard_bridge;

/// The store extent a VM's root image is installed as.
pub const VM_ROOTFS_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVMRT1");
/// The writable build output disk.
pub const VM_TARGET_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVMTG1");

fn factory(pal: &'static KernelPalTable) -> HypervisorFactory {
    Box::new(move || Ok(Box::new(PalHypervisor::create(pal)?)))
}

/// Each call to the registered factory creates an independent VM.
pub fn register_hypervisor(pal: &'static KernelPalTable) {
    makepad_os_vmm::register_hypervisor(factory(pal));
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
/// RAM and vCPU 0, two clones, the root and target disks if present, and a host copy reaching the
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
    let mut vm = factory(pal)().map_err(|e| format!("vm_create: {e:?}"))?;
    let ram = vm.map_ram(0, 2 << 20, VM_MEM_READ | VM_MEM_WRITE).map_err(|e| format!("vm_map_mem: {e:?}"))?;
    if ram.len() != 2 << 20 {
        return Err("wrong size for 2 MiB of guest RAM".to_string());
    }
    let mut page = [0u8; 4096];
    for at in (0..ram.len()).step_by(page.len()) {
        ram.read(at, &mut page);
        if page.iter().any(|&b| b != 0) {
            return Err("guest RAM is not zeroed".to_string());
        }
    }
    ram.write(7, &[1, 2, 3, 4]);
    ram.fill(8, 2, 5);
    ram.read(6, &mut page[..6]);
    if page[..6] != [0, 1, 5, 5, 4, 0] {
        return Err("guest RAM partial writes damaged adjacent bytes".to_string());
    }
    vm.create_vcpu(0).map_err(|e| format!("vCPU 0: {e:?}"))?;
    let mut vcpu = vm.take_vcpu(0).map_err(|e| format!("take vCPU 0: {e:?}"))?;
    if vm.take_vcpu(0).is_ok() || vm.get_regs(0).is_ok() {
        return Err("vCPU 0 still accessible through the original backend".to_string());
    }
    if !matches!(vm.freeze(), Err(VmmError::Hv(-16))) {
        return Err("freeze accepted outstanding VM handles".to_string());
    }
    ram.read(7, &mut page[..4]);
    if page[..4] != [1, 5, 5, 4] {
        return Err("failed freeze invalidated live guest RAM".to_string());
    }
    drop(ram);
    let regs = vcpu.get_regs().map_err(|e| format!("vCPU 0 regs: {e:?}"))?;
    drop(vcpu);

    let gpa = 1u64 << 32;
    let len = 3 * 4096;
    let mut origin = factory(pal)().map_err(|e| format!("template VM: {e:?}"))?;
    let ram = origin.map_ram(gpa, len, VM_MEM_READ | VM_MEM_WRITE).map_err(|e| format!("template RAM: {e:?}"))?;
    ram.write(4094, &[1, 2, 3, 4]);
    drop(ram);
    origin.create_vcpu(0).map_err(|e| format!("template vCPU: {e:?}"))?;
    let xstate = origin.get_xstate(0).map_err(|e| format!("template xstate: {e:?}"))?;
    let template = origin.freeze().map_err(|e| format!("vm_freeze: {e:?}"))?;
    let mut a = template.spawn().map_err(|e| format!("vm_clone A: {e:?}"))?;
    let mut b = template.spawn().map_err(|e| format!("vm_clone B: {e:?}"))?;
    drop(template);
    if a.attach_ram(gpa, len - 4096).is_ok() || a.attach_ram(0, len).is_ok() {
        return Err("clone accepted a mismatched memory slot".to_string());
    }
    a.create_vcpu(0).map_err(|e| format!("clone vCPU: {e:?}"))?;
    a.set_xstate(0, &xstate).map_err(|e| format!("clone set xstate: {e:?}"))?;
    if a.get_xstate(0).map_err(|e| format!("clone get xstate: {e:?}"))? != xstate {
        return Err("clone xstate changed on restore".to_string());
    }
    let first = a.attach_ram(gpa, len).map_err(|e| format!("attach A: {e:?}"))?;
    let second = b.attach_ram(gpa, len).map_err(|e| format!("attach B: {e:?}"))?;
    drop((a, b));
    first.write(4095, &[6, 7]);
    first.fill(4097, 4097, 8);
    first.read(4094, &mut page[..4]);
    second.read(4094, &mut page[4..8]);
    first.read(8193, &mut page[8..9]);
    if page[..9] != [1, 6, 7, 8, 1, 2, 3, 4, 8] {
        return Err("clone RAM access lost isolation or crossed the wrong page".to_string());
    }
    drop((first, second));
    let disk = |name: &str, extent| match open_store_disk(pal, extent) {
        Some(disk) => format!("{name} {} MiB", disk.len() >> 20),
        None => format!("no {name} in the store"),
    };
    let root = disk("root image", VM_ROOTFS_EXTENT_ID);
    let target = disk("target disk", VM_TARGET_EXTENT_ID);
    let clipboard = attach_clipboard(ClipboardPolicy::HostToGuestOnly);
    host_clipboard_changed(0, b"vm probe");
    if clipboard.stats().pushed_to_guest != 1 {
        return Err("a host copy did not reach the VM's clipboard bridge".to_string());
    }
    register_hypervisor(pal);
    Ok(format!("{engine}, {} vCPUs max, VM created and destroyed, rip {:#x}, {root}, {target}", caps.max_vcpus, regs.rip))
}
