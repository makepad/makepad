// SPDX-License-Identifier: MIT OR Apache-2.0
//! Each Venus context has a private recycling pool. Its BAR pins and
//! private GPU mappings share a single VM budget.

use crate::devhub_node::devhub_vm::Machine;
use crate::pal_hypervisor::PalHypervisor;
#[cfg(target_arch = "aarch64")]
use apple_agx::{AgxMmio, GfxRtkitTransport, UatMemory};
#[cfg(target_arch = "aarch64")]
use makepad_os_hal_agx::{AgxBackend, AgxScanoutTarget};
#[cfg(target_arch = "aarch64")]
use makepad_os_agx_isa::{AgxIsaBackend, gpu_exec as exec};
#[cfg(target_arch = "aarch64")]
use makepad_agent_vm::vmm::arm64::pci::{Stage2, Stage2Shm, GRANULE};
#[cfg(target_arch = "x86_64")]
use makepad_os_nv::{NvTransport, gpu_exec::{exec, NvGuestFactory}};
#[cfg(target_arch = "x86_64")]
const GRANULE: u64 = 4096;

use exec::{Fault, GpuContext, GpuError as ExecError, IsaBackend};
use makepad_agent_vm::vmm::{
    HypervisorBackend, VmFrames, vsock_bridge::VsockBridge,
    venus::VenusBackend,
    virtio_gpu::{GpuError, PinnedFrames, SharedBlob, VirtioGpu, VirtioGpuBackend},
};
use makepad_os_core::{abi::VA_HHDM_BASE, hv::HvSharedFrame};
use std::io;
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}};

struct Provider {
    healthy: Box<dyn Fn() -> bool + Send + Sync>,
    venus: Box<dyn Fn(Arc<dyn VmFrames>, u64, Arc<AtomicU64>) -> VenusBackend + Send + Sync>,
    faulted: Arc<AtomicBool>,
    probe: OnceLock<Result<(), String>>,
}

impl Provider {
    fn available(&self) -> bool {
        !self.faulted.load(Ordering::Acquire) && !self.probe.get().is_some_and(Result::is_err)
            && (self.healthy)()
    }

    /// Opening a render node does not require the guest to create a Vulkan
    /// context. Exercise the real channel, pin allocator and teardown on
    /// the first disposable clone before advertising the provider.
    fn verify(&self, venus: &mut VenusBackend, vm: &dyn VmFrames, used: &AtomicU64) -> io::Result<()> {
        self.probe.get_or_init(|| {
            venus.create_context(1).map_err(|e| format!("Venus context probe: {e:?}"))?;
            let result = venus.create_blob(1, 1, 0, GRANULE).map(drop);
            venus.unref(1, 1);
            venus.destroy_context(1);
            result.map_err(|e| format!("Venus pin probe: {e:?}"))?;
            if self.faulted.load(Ordering::Acquire) || vm.faulted() || used.load(Ordering::Acquire) != 0 {
                return Err("Venus probe did not release its channel and pins".into());
            }
            Ok(())
        }).clone().map_err(io::Error::other)
    }
}

// Each board publishes the opener only after the hardware backend is ready.
static PROVIDER: Mutex<Option<Arc<Provider>>> = Mutex::new(None);

fn provider() -> Option<Arc<Provider>> {
    let provider = PROVIDER.try_lock().ok()?.clone()?;
    provider.available().then_some(provider)
}

pub fn healthy() -> bool { provider().is_some() }

/// Called by the board after opening its backend. Probe both guest roots
/// once and release them before publishing the opener to the lease pool.
#[cfg(target_arch = "aarch64")]
pub(crate) fn register<M, R, T, S>(agx: &AgxBackend<M,R,T,S>)
where
    M: AgxMmio + Send + 'static, R: UatMemory + Send + 'static,
    T: GfxRtkitTransport + Send + 'static, S: AgxScanoutTarget + 'static,
{
    let probe = match agx.guest_factory(1 << 30)() {
        Ok(probe) => probe,
        Err(e) => { eprintln!("[devhub] AGX guest probe: {e:?}"); return; }
    };
    let healthy = probe.guest_health();
    let open = probe.shared_guest_factory();
    if Box::new(probe).destroy().quarantined_bytes != 0 { return; }
    install(healthy, move |cap, used, take, lost| {
        let ctx = open(cap, used)?.with_shared_memory(take, lost);
        Ok((ctx, Arc::new(AgxIsaBackend)))
    });
}

/// Install the opener on the boot path. Actual channel allocation, including
/// the first probe, runs on the lease worker without the HAL adapter lock.
#[cfg(target_arch = "x86_64")]
pub fn register_nv<T: NvTransport + 'static>(factory: NvGuestFactory<'static, T>) {
    let open = Arc::new(factory);
    let status = open.clone();
    install(move || status.healthy(), move |cap, used, take, lost| {
        let ctx = open.open(cap, used)?.with_shared_memory(take, lost);
        let isa = ctx.isa_backend();
        Ok((ctx, isa))
    });
}

type Pinned = (Vec<u64>, Box<dyn Fn(u64, &mut [u8]) -> bool + Send>, Box<dyn Fn(u64, &[u8]) -> bool + Send>);
type Take = Box<dyn FnMut(u64) -> Option<Pinned> + Send>;

fn install<C: GpuContext + 'static>(
    healthy: impl Fn() -> bool + Send + Sync + 'static,
    open: impl Fn(u64, Arc<AtomicU64>, Take, Arc<AtomicBool>) -> Result<(C, Arc<dyn IsaBackend>), ExecError>
        + Send + Sync + 'static,
) {
    let open = Arc::new(open);
    let faulted = Arc::new(AtomicBool::new(false));
    let lost = faulted.clone();
    let venus = move |vm: Arc<dyn VmFrames>, cap: u64, used: Arc<AtomicU64>| {
        let open = open.clone();
        let lost = lost.clone();
        VenusBackend::new_shared_with_granule(GRANULE, move |_, allocation| {
            if lost.load(Ordering::Acquire) { return Err(ExecError::ContextLost(Fault::Lost)); }
            let pool = Arc::new(FramePool { vm: vm.clone(), cap, used: used.clone(), free: Mutex::default() });
            let hold = pool.clone();
            let take: Take = Box::new(move |len| {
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
            });
            let (ctx, isa) = open(cap, used.clone(), take, lost.clone()).inspect_err(|e| {
                if matches!(e, ExecError::ContextLost(_)) { lost.store(true, Ordering::Release); }
            })?;
            Ok((ctx, isa, Arc::new(move |size| pool.allocate(size))))
        })
    };
    *PROVIDER.lock().unwrap() = Some(Arc::new(Provider {
        healthy: Box::new(healthy), venus: Box::new(venus), faulted, probe: OnceLock::new(),
    }));
}

struct FramePool {
    vm: Arc<dyn VmFrames>,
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
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]) {
        let pin = &self.pins[index];
        // SAFETY: the PAL supplied and we validated this aligned direct map.
        // Frames owns the pin and keeps its VM alive for the entire borrow.
        // Only atomic views of the shared bytes exist, even during reuse.
        (pin, unsafe { &*(pin.host_va as *const [AtomicU32; GRANULE as usize / 4]) })
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        let mut free = self.pool.free.lock().unwrap();
        if free.is_empty() {
            std::mem::swap(&mut *free, &mut self.pins);
        } else {
            free.append(&mut self.pins);
        }
    }
}

impl FramePool {
    fn allocate(self: &Arc<Self>, size: u64) -> Result<SharedBlob, GpuError> {
        if size == 0 || !size.is_multiple_of(GRANULE) { return Err(GpuError::InvalidParameter); }
        if size > self.cap { return Err(GpuError::OutOfMemory); }
        let count = (size / GRANULE) as usize;
        let mut frames = Frames { pool: self.clone(), pins: Vec::new() };
        frames.pins.try_reserve_exact(count).map_err(|_| GpuError::OutOfMemory)?;
        {
            let mut free = self.free.lock().unwrap();
            if self.vm.faulted() { return Err(GpuError::ContextLost); }
            let start = free.len().saturating_sub(count);
            frames.pins.extend(free.drain(start..));
        }
        for i in 0..frames.count() {
            for word in frames.frame(i).1 { word.store(0, Ordering::Relaxed); }
        }
        while frames.pins.len() < count {
            self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |n|
                n.checked_add(GRANULE).filter(|&v| v <= self.cap)).map_err(|_| GpuError::OutOfMemory)?;
            let Ok(frame) = self.vm.allocate() else {
                self.used.fetch_sub(GRANULE, Ordering::AcqRel);
                return Err(GpuError::OutOfMemory);
            };
            if frame.len != GRANULE || frame.ipa != 0 || frame.pa == 0 || frame.pa % GRANULE != 0
                || VA_HHDM_BASE.checked_add(frame.pa) != Some(frame.host_va) || frame.token == 0
            {
                self.vm.record_fault(-22);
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
            if self.vm.free(pin).is_ok() {
                self.used.fetch_sub(GRANULE, Ordering::AcqRel);
            } else {
                // A failed revoke keeps the kernel pin until VM destruction.
                self.vm.record_fault(-5);
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
struct PalStage2 {
    vm: Arc<dyn VmFrames>,
    faulted: Arc<AtomicBool>,
}

#[cfg(target_arch = "aarch64")]
impl Stage2 for PalStage2 {
    fn map_wb_rw_xn(&mut self, ipa: u64, frame: &HvSharedFrame) -> Result<(), GpuError> {
        if self.vm.faulted() { return Err(GpuError::ContextLost); }
        self.vm.import(ipa, frame).map_err(|_| GpuError::InvalidParameter)
    }

    fn unmap(&mut self, ipa: u64, len: u64) {
        if let Err(e) = self.vm.revoke(ipa, len) {
            self.faulted.store(true, Ordering::Release);
            self.vm.record_fault(-5);
            eprintln!("[devhub] Stage-2 revoke failed: {e:?}");
        }
    }

    fn shootdown(&mut self) {} // REVOKE completes the broadcast synchronously.
}

pub fn attach_venus(hv: &mut dyn HypervisorBackend, machine: &mut Machine,
    bridge: &VsockBridge, cap: u64) -> io::Result<()> {
    let provider = provider().ok_or_else(|| io::Error::other("guest GPU provider unavailable"))?;
    let vm = PalHypervisor::frame_owner(hv).ok_or_else(|| io::Error::other("missing PAL frame provider"))?;
    let used = Arc::new(AtomicU64::new(0));
    let wake = bridge.notifier();
    let mut venus = (provider.venus)(vm.clone(), cap, used.clone());
    provider.verify(&mut venus, &*vm, &used)?;
    let venus = venus.with_wake(Arc::new(move || wake.notify()));
    #[cfg(target_arch = "aarch64")]
    let mapper = Box::new(Stage2Shm::new(PalStage2 { vm, faulted: provider.faulted.clone() }));
    #[cfg(target_arch = "x86_64")]
    let mapper = machine.gpu_mapper(hv).map_err(|e| io::Error::other(format!("GPU aperture: {e:?}")))?;
    let gpu = VirtioGpu::with_shared_budget(Box::new(venus), mapper, cap, used);
    #[cfg(target_arch = "aarch64")]
    let result = machine.attach_gpu(hv, gpu);
    #[cfg(target_arch = "x86_64")]
    let result = machine.attach_gpu_device(hv, gpu);
    result.map_err(|e| io::Error::other(format!("attach Venus: {e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_vmm::{MockHypervisor, VmmError};

    #[derive(Default)]
    struct BadIssuer(AtomicBool);

    impl VmFrames for BadIssuer {
        fn allocate(&self) -> Result<HvSharedFrame, VmmError> {
            Ok(HvSharedFrame { token: 1, pa: GRANULE, host_va: GRANULE, ipa: 0, len: GRANULE })
        }
        fn import(&self, _: u64, _: &HvSharedFrame) -> Result<(), VmmError> { panic!("imported a forged pin") }
        fn revoke(&self, _: u64, _: u64) -> Result<(), VmmError> { panic!("revoked a forged pin") }
        fn free(&self, _: &HvSharedFrame) -> Result<(), VmmError> { panic!("freed a forged pin") }
        fn faulted(&self) -> bool { self.0.load(Ordering::Acquire) }
        fn record_fault(&self, rc: i32) {
            assert_eq!(rc, -22);
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn only_pal_owned_direct_maps_reach_the_gpu() {
        let vm = Arc::new(BadIssuer::default());
        let mut hv = MockHypervisor::new(1);
        hv.frames = Some(vm.clone());
        assert!(PalHypervisor::frame_owner(&hv).is_none());
        let pool = Arc::new(FramePool { vm: vm.clone(), cap: 2 * GRANULE, used: Arc::default(), free: Mutex::default() });
        assert!(matches!(pool.allocate(GRANULE - 1), Err(GpuError::InvalidParameter)));
        assert!(matches!(pool.allocate(3 * GRANULE), Err(GpuError::OutOfMemory)));
        assert_eq!(pool.used.load(Ordering::Acquire), 0);
        assert!(matches!(pool.allocate(GRANULE), Err(GpuError::ContextLost)));
        assert!(vm.faulted());
        assert!(matches!(pool.allocate(GRANULE), Err(GpuError::ContextLost)));
        assert_eq!(pool.used.load(Ordering::Acquire), GRANULE, "untrusted allocation stays charged until teardown");
    }

    #[test]
    fn probe_must_release_every_byte_before_publishing_the_device() {
        let vm = BadIssuer::default();
        for remaining in [0, GRANULE] {
            let provider = Provider {
                healthy: Box::new(|| true), venus: Box::new(|_, cap, _| VenusBackend::soft(cap)),
                faulted: Arc::default(), probe: OnceLock::new(),
            };
            let used = Arc::new(AtomicU64::new(remaining));
            let mut venus = (provider.venus)(Arc::new(BadIssuer::default()), 1 << 20, used.clone());
            assert_eq!(provider.verify(&mut venus, &vm, &used).is_ok(), remaining == 0);
            assert_eq!(provider.available(), remaining == 0);
            // The probe context has been destroyed. Reusing its ID must
            // succeed, and the cached probe must leave the new context alone.
            venus.create_context(1).unwrap();
            used.store(0, Ordering::Release);
            assert_eq!(provider.verify(&mut venus, &vm, &used).is_ok(), remaining == 0);
            assert!(venus.create_context(1).is_err());
            venus.destroy_context(1);
            provider.faulted.store(true, Ordering::Release);
            assert!(!provider.available());
        }
    }
}
