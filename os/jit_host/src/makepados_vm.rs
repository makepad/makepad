// SPDX-License-Identifier: MIT OR Apache-2.0
//! The VM owns the PAL pins. Each Venus context has a private recycling
//! pool and charges the same VM budget as its two AGX address spaces.

use super::{arm, BuildGuest, GuestOwner, GIB};
use apple_agx::{AgxMmio, GfxRtkitTransport, UatMemory};
use makepad_os_hal_agx::{AgxBackend, AgxScanoutTarget};
use makepad_agent_vm::makepados_vm::ArmBuildVm;
use makepad_agent_vm::vmm::{
    arm64::pci::{Stage2, Stage2Shm, GRANULE},
    venus::VenusBackend,
    virtio_gpu::{GpuError, PinnedFrames, SharedBlob, VirtioGpu},
};
use makepad_os_agx_isa::{AgxIsaBackend, gpu_exec::{GpuContext, GpuError as ExecError}};
use makepad_os_core::{abi::{KernelPalTable, VA_HHDM_BASE}, hv::*};
use std::io;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}};

struct Provider {
    healthy: Box<dyn Fn() -> bool + Send + Sync>,
    venus: Box<dyn Fn(Arc<arm::Handle>, u64, Arc<AtomicU64>) -> VenusBackend + Send + Sync>,
    faulted: Arc<AtomicBool>,
}

// Only weak references to the registered device survive outside a guest.
static PROVIDER: Mutex<Option<Arc<Provider>>> = Mutex::new(None);

fn provider() -> Option<Arc<Provider>> {
    let provider = PROVIDER.try_lock().ok()?.clone()?;
    (!provider.faulted.load(Ordering::Acquire) && (provider.healthy)()).then_some(provider)
}

pub(super) fn healthy() -> bool { provider().is_some() }

/// Called by the board after opening its backend. Probe both guest roots
/// once and release them before publishing the opener to the lease pool.
pub fn register<M, R, T, S>(agx: &AgxBackend<M,R,T,S>)
where
    M: AgxMmio + Send + 'static, R: UatMemory + Send + 'static,
    T: GfxRtkitTransport + Send + 'static, S: AgxScanoutTarget + 'static,
{
    let probe = match agx.guest_factory(GIB)() {
        Ok(probe) => probe,
        Err(e) => { eprintln!("[devhub] AGX guest probe: {e:?}"); return; }
    };
    let healthy = probe.guest_health();
    let open = Arc::new(probe.shared_guest_factory());
    if Box::new(probe).destroy().quarantined_bytes != 0 { return; }
    let faulted = Arc::new(AtomicBool::new(false));
    let lost = faulted.clone();
    let venus = move |vm: Arc<arm::Handle>, cap: u64, used: Arc<AtomicU64>| {
        let open = open.clone();
        let lost = lost.clone();
        VenusBackend::new_shared(move |_, allocation| {
            if lost.load(Ordering::Acquire) { return Err(ExecError::ContextLost(makepad_os_agx_isa::gpu_exec::Fault::Lost)); }
            let ctx = open(cap, used.clone()).inspect_err(|e| {
                if matches!(e, ExecError::ContextLost(_)) { lost.store(true, Ordering::Release); }
            })?;
            let pool = Arc::new(FramePool { vm: vm.clone(), cap, used: used.clone(), free: Mutex::default() });
            let hold = pool.clone();
            let ctx = ctx.with_shared_memory(move |len| {
                // Keep even retired frames in this context until its queue
                // is destroyed. A quarantined queue retains this closure.
                let _pool = &hold;
                let blob = allocation.take(len)?;
                let mut pages = Vec::new();
                pages.try_reserve_exact((blob.len() / GRANULE) as usize).ok()?;
                for at in (0..blob.len()).step_by(GRANULE as usize) {
                    pages.push(blob.frame(at).ok()?.pa);
                }
                let reader = blob.clone();
                Some((pages, Box::new(move |at, dst| reader.read(at, dst).is_ok()),
                    Box::new(move |at, src| blob.write(at, src).is_ok())))
            }, lost.clone());
            Ok((ctx, Arc::new(AgxIsaBackend), Arc::new(move |size| pool.allocate(size))))
        })
    };
    *PROVIDER.lock().unwrap() = Some(Arc::new(Provider { healthy: Box::new(healthy), venus: Box::new(venus), faulted }));
}

struct FramePool {
    vm: Arc<arm::Handle>,
    cap: u64,
    used: Arc<AtomicU64>,
    free: Mutex<Vec<HvSharedFrame>>,
}

struct Frames {
    pool: Arc<FramePool>,
    pins: Vec<HvSharedFrame>,
}

impl PinnedFrames for Frames {
    fn count(&self) -> usize { self.pins.len() }
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32; GRANULE as usize / 4]) {
        let pin = &self.pins[index];
        // SAFETY: the PAL supplied and we validated this aligned direct map.
        // Frames owns the pin and keeps its VM alive for the entire borrow.
        // Only atomic views of the shared bytes exist, even during reuse.
        (pin, unsafe { &*(pin.host_va as *const [AtomicU32; GRANULE as usize / 4]) })
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        self.pool.free.lock().unwrap().append(&mut self.pins);
    }
}

impl FramePool {
    fn allocate(self: &Arc<Self>, size: u64) -> Result<SharedBlob, GpuError> {
        if size > self.cap { return Err(GpuError::OutOfMemory); }
        let count = (size / GRANULE) as usize;
        let mut frames = Frames { pool: self.clone(), pins: Vec::new() };
        frames.pins.try_reserve_exact(count).map_err(|_| GpuError::OutOfMemory)?;
        {
            let mut free = self.free.lock().unwrap();
            if self.vm.fault.load(Ordering::Acquire) != 0 { return Err(GpuError::ContextLost); }
            let start = free.len().saturating_sub(count);
            frames.pins.extend(free.drain(start..));
        }
        for i in 0..frames.count() {
            for word in frames.frame(i).1 { word.store(0, Ordering::Relaxed); }
        }
        while frames.pins.len() < count {
            self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |n|
                n.checked_add(GRANULE).filter(|&v| v <= self.cap)).map_err(|_| GpuError::OutOfMemory)?;
            let mut frame = HvSharedFrame::default();
            if self.vm.ctl(0, VCPU_CTL_ALLOC_FRAME, &mut frame).is_err() {
                self.used.fetch_sub(GRANULE, Ordering::AcqRel);
                return Err(GpuError::OutOfMemory);
            }
            if frame.len != GRANULE || frame.pa == 0 || frame.pa % GRANULE != 0
                || VA_HHDM_BASE.checked_add(frame.pa) != Some(frame.host_va) || frame.token == 0
            {
                self.vm.fault.store(-22, Ordering::Release);
                return Err(GpuError::ContextLost);
            }
            frames.pins.push(frame);
        }
        SharedBlob::pinned(frames)
    }
}

impl Drop for FramePool {
    fn drop(&mut self) {
        for pin in self.free.get_mut().unwrap() {
            if self.vm.ctl(0, VCPU_CTL_FREE_FRAME, pin).is_ok() {
                self.used.fetch_sub(GRANULE, Ordering::AcqRel);
            } else {
                // A failed revoke keeps the kernel pin until VM destruction.
                self.vm.fault.store(-5, Ordering::Release);
            }
        }
    }
}

struct PalStage2 {
    vm: Arc<arm::Handle>,
    faulted: Arc<AtomicBool>,
}

impl Stage2 for PalStage2 {
    fn map_wb_rw_xn(&mut self, ipa: u64, frame: &HvSharedFrame) -> Result<(), GpuError> {
        if self.vm.fault.load(Ordering::Acquire) != 0 { return Err(GpuError::ContextLost); }
        self.vm.ctl(0, VCPU_CTL_IMPORT_FRAME, &mut HvSharedFrame { ipa, ..*frame })
            .map_err(|_| GpuError::InvalidParameter)
    }

    fn unmap(&mut self, ipa: u64, len: u64) {
        let mut revoke = HvSharedFrame { ipa, len, ..Default::default() };
        if let Err(e) = self.vm.ctl(0, VCPU_CTL_REVOKE_FRAMES, &mut revoke) {
            self.faulted.store(true, Ordering::Release);
            self.vm.fault.store(-5, Ordering::Release);
            eprintln!("[devhub] Stage-2 revoke failed: {e:?}");
        }
    }

    fn shootdown(&mut self) {} // REVOKE completes the broadcast synchronously.
}

impl GuestOwner for ArmBuildVm {
    fn stop(&mut self) -> Option<String> { None } // Drop kicks and joins the vCPU.
}

pub(super) fn boot_venus(pal: &'static KernelPalTable, guest: BuildGuest, kernel: &[u8],
    initrd: Option<&[u8]>, cap: u64) -> io::Result<ArmBuildVm> {
    let provider = provider().ok_or_else(|| io::Error::other("AGX guest provider unavailable"))?;
    let (hv, kick) = arm::create(pal).map_err(|e| io::Error::other(format!("vm_create: {e:?}")))?;
    let vm = hv.0.clone();
    guest.boot_arm(Box::new(hv), kernel, initrd, kick, Some(Box::new(move |bridge| {
        let used = Arc::new(AtomicU64::new(0));
        let wake = bridge.notifier();
        let venus = (provider.venus)(vm.clone(), cap, used.clone()).with_wake(Arc::new(move || wake.notify()));
        let stage2 = PalStage2 { vm, faulted: provider.faulted.clone() };
        VirtioGpu::with_shared_budget(Box::new(venus), Box::new(Stage2Shm::new(stage2)), cap, used)
    })))
}
