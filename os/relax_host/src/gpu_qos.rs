//! Where each [`GpuClass`] goes on this host's hardware queues.

#[cfg(any(all(feature = "gpu-pci", target_arch = "x86_64"), all(feature = "gpu-apple-agx", target_arch = "aarch64")))]
use crate::qos::GpuClass;
use crate::qos::GpuQosArbiter;

/// The MEC queue for compute of `class`, and whether it reserves CUs against the low queue.
/// Graphics classes return `None`: their compute stays in order with CP GFX RB0.
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub const fn amd_mec_route(class: GpuClass) -> Option<(makepad_os_amd::MecPriority, bool)> {
    use makepad_os_amd::MecPriority::{High, Low};
    match class {
        GpuClass::CompositorRt | GpuClass::InteractiveUi => None,
        GpuClass::RealtimeAi => Some((High, true)),
        GpuClass::InteractiveAi => Some((High, false)),
        GpuClass::BackgroundAi | GpuClass::GuestVm => Some((Low, false)),
    }
}

/// The AGX firmware priority tier of `class`.
#[cfg(all(feature = "gpu-apple-agx", target_arch = "aarch64"))]
pub const fn agx_work_class(class: GpuClass) -> apple_agx::ring::WorkClass {
    use apple_agx::ring::WorkClass;
    match class {
        GpuClass::CompositorRt => WorkClass::Compositor,
        GpuClass::InteractiveUi => WorkClass::InteractiveUi,
        GpuClass::RealtimeAi => WorkClass::RealtimeAi,
        GpuClass::InteractiveAi => WorkClass::InteractiveAi,
        GpuClass::BackgroundAi | GpuClass::GuestVm => WorkClass::Background,
    }
}

/// Applies one compositor pacing sample to every arbiter: the UI is moving and its next frame
/// is due at `deadline_ns` (0: unknown). Atomics only.
#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
#[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "one step per arbiter: the machine's GPUs"))]
pub fn notify_compositor_motion<'a>(arbiters: impl Iterator<Item = &'a GpuQosArbiter>, now_ns: u64, deadline_ns: u64) {
    for qos in arbiters {
        qos.compositor_motion(now_ns);
        if deadline_ns != 0 {
            qos.compositor_deadline(deadline_ns);
        }
    }
}

/// Balance the arbiter even when a backend unwinds during command validation.
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
pub(crate) fn submit(qos: &GpuQosArbiter, class: GpuClass, now_ns: u64, run: impl FnOnce()) {
    struct Active<'a>(&'a GpuQosArbiter, GpuClass);
    impl Drop for Active<'_> {
        fn drop(&mut self) { self.0.end(self.1); }
    }
    qos.begin(class, now_ns);
    let _active = Active(qos, class);
    run();
}
