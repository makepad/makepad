//! MakepadOS's resident JIT image.
//!
//! The kernel loads this static executable at 1 GiB, builds its first thread (a demand-paged
//! stack, the image's thread-local block behind FS) and calls `_start` with its
//! `KernelPalTable`, in ring 0 and in the kernel's own address space. Everything the prebuilt
//! Linux std and the Relax compiler ask of a C library is answered by makepad-os-std-shim on
//! that table.
//!
//! The image proves itself on a live machine, in steps the gate reads from the serial log.
//! Always: std itself (threads, locks, clocks, unwinding, thread-locals), and Relax's std
//! sources read back from the store and checked against the digest this compiler was built
//! with. Then, by what the store holds:
//!
//! - one program (`/apps/hello_live` alone): it is compiled from source on the device and run;
//! - the services (`/apps/counter_srv` and the others): three domains on one resident
//!   compiler (`domains`), a hostile one among them that is contained and torn down; a
//!   source patch from the network applied to the running programs (`patch_srv`); and, after
//!   the kernel was hot-swapped under it, the patched program compiled again from the store;
//! - the network stack (`/apps/makepad_net`): a domain that serves the C library's sockets
//!   (`net_bridge`), a test program that uses them through std (TCP to and from the host, TLS
//!   1.3 and the TLS 1.2 compatibility suite against OpenSSL), the stack patched live, and 20
//!   crashing domains that leave the free memory exactly where it was;
//! - the window manager (`/apps/makepad_wm`): its domain composes the windows of two apps on
//!   the screen (`wm_bridge`), input from the virtio-input device reaches the app it is meant
//!   for, a crashing app's window goes and its memory with it, and an app patched live shows
//!   its new colour on the screen;
//! - `/vm/verify`: a Linux guest VM's host side on the hypervisor (`vm_bridge`);
//! - `/s4a/verify`: the window manager composing on the GPU (`gpu_wm_main`); `/s4b/verify`:
//!   every GPU app on a hardware channel and in a GPU address space of its own, a hostile GPU
//!   domain contained by the GPU's page tables (`gpu_iso_main`);
//! - source drivers (`/drivers`): the ones that match the machine's hardware compiled ahead of
//!   time at O3 and kept compiled in the store across boots, one loaded at run time for a
//!   device that appears, and the signing policy's refusal (`driver_mgr`).
//! - none of these: the app the store's sources hold, compiled on the device and cached across
//!   boots (`app_boot`): `makepad-dso` from the commercial pack on ARM64, `makepad-app-wm` on
//!   x86_64.
#![no_main]

// Additional Linux ABI references in the linked desktop devhub code. Only this
// freestanding image owns these symbols. Like std_shim, it has one process
// group, no children, no host interface list, and no Unix terminal control.
#[cfg(not(test))]
mod resident_abi {
    use std::ffi::c_void;

    const ENOSYS: i32 = 38;
    const ECHILD: i32 = 10;

    fn fail(code: i32) -> i32 {
        // SAFETY: the shim returns the calling thread's writable errno slot.
        unsafe { super::shim::__errno_location().write(code); }
        -1
    }

    #[no_mangle]
    extern "C" fn getgid() -> u32 { 0 }
    #[no_mangle]
    extern "C" fn getpgrp() -> i32 { std::process::id() as i32 }
    #[no_mangle]
    extern "C" fn wait4(_: i32, _: *mut i32, _: i32, _: *mut c_void) -> i32 { fail(ECHILD) }
    #[no_mangle]
    extern "C" fn unshare(_: i32) -> i32 { fail(ENOSYS) }
    #[no_mangle]
    extern "C" fn setrlimit(_: i32, _: *const c_void) -> i32 { fail(ENOSYS) }
    #[no_mangle]
    extern "C" fn tcdrain(_: i32) -> i32 { fail(ENOSYS) }
    #[no_mangle]
    extern "C" fn tcflush(_: i32, _: i32) -> i32 { fail(ENOSYS) }
    #[no_mangle]
    extern "C" fn getifaddrs(_: *mut *mut c_void) -> i32 { fail(ENOSYS) }
    #[no_mangle]
    extern "C" fn freeifaddrs(_: *mut c_void) {}
}

#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
mod cx_guest;
mod app_boot;
use makepad_os_relax_host::ui_watchdog;
#[cfg(feature = "vm-host")]
use makepad_os_relax_host::pal_hypervisor;
#[cfg(feature = "vm-host")]
pub use makepad_os_relax_host::devhub_node::devhub_vm;
#[path = "domain_host.rs"]
mod wm_domains;

// app_boot calls these after publishing both the warm and cold JIT units.
mod domain_host {
    use super::{Arc, KernelPalTable};
    use relax_compiler::jit::HydrateGate;
    pub static PAL: std::sync::OnceLock<&'static KernelPalTable> = std::sync::OnceLock::new();

    /// The privileged WM's child-app domains.
    pub fn register(hydrate: Arc<HydrateGate>) {
        #[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
        if let (Some(pal), Some(registry)) = (PAL.get(), super::GPU_REGISTRY.get()) {
            if registry.primary_nvidia().is_some_and(|gpu| gpu.identity.owns_gop_fb) {
                super::register_display_backends(pal, registry);
            }
        }
        super::wm_domains::register(hydrate);
    }

    /// The fleet node, under any booted app, when the image is provisioned for it.
    pub fn start_devhub(hydrate: fn() -> Arc<HydrateGate>) {
        let Some(pal) = PAL.get() else { return };
        let pal = *pal;
        #[cfg(feature = "vm-host")]
        let vm: super::devhub_vm::Factory = Box::new(move || {
            Ok(Box::new(super::pal_hypervisor::PalHypervisor::create(pal)?))
        });
        if let Err(e) = makepad_os_relax_host::devhub_node::start(pal, hydrate, #[cfg(feature = "vm-host")] vm) {
            eprintln!("[devhub] skipped: {e}");
        }
    }
}
#[cfg(feature = "selftest")]
mod domains;
#[cfg(feature = "selftest")]
mod driver_mgr;
#[cfg(feature = "selftest")]
mod driver_pal;
#[cfg(all(feature = "selftest", feature = "gpu-mali"))]
mod dso_host;
pub mod fs_bridge;
#[cfg(makepad_os)]
mod game_bridge;
#[cfg(all(feature = "selftest", feature = "gpu-pci", target_arch = "x86_64"))]
use makepad_os_relax_host::{hal_amd, hal_intel};
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
use makepad_os_relax_host::{gpu_mgr::OsCompositeBackend, gpu_registry::{Driver, GpuRegistry}};
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
use makepad_os_relax_host::gpu_registry::GPU_REGISTRY;
#[cfg(target_arch = "x86_64")]
mod hal_nv;
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", any(feature = "gpu-apple-agx", feature = "gpu-mali"))))]
use makepad_os_relax_host::host_net;
#[cfg(all(target_arch = "x86_64", feature = "cpu-gop"))]
mod gop_desklink;
#[cfg(feature = "selftest")]
mod ipc;
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", any(feature = "gpu-apple-agx", feature = "gpu-mali"))))]
mod net_bridge;
#[cfg(target_arch = "x86_64")]
mod nv_bridge;
mod patch_srv;
mod provided_host;
mod self_update;
mod service_host;
pub mod usb_bridge;
mod usb_gadget_bridge;
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
mod vm_bridge;
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
mod wm_bridge;

use makepad_os_core::abi::{KernelPalTable, VA_JIT_RX_BASE, VA_RT_CODE_RX_BASE};
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
use makepad_os_core::abi::{PciDeviceDesc, BOOT_FLAG_KVM, DMA_FLAG_CACHE_WC};
use makepad_os_std_shim as shim;
#[cfg(feature = "selftest")]
use relax_compiler::jit::{FnKey, Unit};
#[cfg(feature = "selftest")]
use relax_compiler::owner;
#[cfg(feature = "selftest")]
use relax_compiler::program::DefId;
use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(feature = "selftest")]
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// Probe the target std at compile time. An empty Vec has a dangling aligned pointer,
// zero capacity and zero length. Only the capacity niche is initialized in None.
// A change to that niche's offset must fail const evaluation, never guess a new one.
const fn vec_layout() -> ([u8; 3], u64) {
    use std::mem::{ManuallyDrop, MaybeUninit, transmute};
    // SAFETY: all three words of an empty String/Vec are initialized. Their dangling
    // pointers carry no provenance. None's other words remain MaybeUninit throughout.
    let (s, v, ns, nv) = unsafe {
        (transmute::<String, [usize; 3]>(String::new()),
         transmute::<Vec<u64>, [usize; 3]>(Vec::new()),
         transmute::<ManuallyDrop<Option<String>>, [MaybeUninit<usize>; 3]>(ManuallyDrop::new(None)),
         transmute::<ManuallyDrop<Option<Vec<u64>>>, [MaybeUninit<usize>; 3]>(ManuallyDrop::new(None)))
    };
    let ptr = if s[1] == 1 { 1 } else { 2 };
    assert!(v[ptr] == 8 && s[ptr] == 1 && s[0] == 0 && v[0] == 0);
    // SAFETY: rustc uses the capacity at word zero for the niche. Const evaluation
    // rejects either read if the word becomes uninitialized.
    let none = unsafe { ns[0].assume_init() };
    assert!(none == unsafe { nv[0].assume_init() } && none > isize::MAX as usize);
    ([ptr as u8, 0, (3 - ptr) as u8], none as u64)
}

#[used]
#[link_section = "mkp_jit_id"]
static JIT_IDENTITY: makepad_os_core::jit_identity::MkpJitIdentity = {
    use makepad_os_core::jit_identity::*;
    use relax_compiler::{cache_epoch, codegen_id};
    const VEC: ([u8; 3], u64) = vec_layout();
    assert!(cache_epoch::MAKEPADOS_PAL_VERSION == makepad_os_core::abi::KERNEL_PAL_VERSION);
    assert!(std::mem::size_of::<relax_api::Entry>() == ENTRY_SIZE);
    assert!(std::mem::size_of::<relax_api::EntryMetadata>() == METADATA_SIZE);
    MkpJitIdentity {
        magic: MKP_JIT_ID_MAGIC,
        version: MKP_JIT_ID_VERSION,
        pal_version: makepad_os_core::abi::KERNEL_PAL_VERSION,
        arch_id: if cfg!(target_arch = "aarch64") { ARCH_AARCH64 } else { ARCH_X86_64 },
        store_format_version: cache_epoch::STORE_FORMAT_VERSION,
        borrowck_version: relax_compiler::cache::BORROWCK_VERSION,
        front_layout_epoch: cache_epoch::FRONT_LAYOUT_EPOCH,
        cfg_relax: codegen_id::CFG_RELAX as u8,
        vec_words: VEC.0,
        entry_size: ENTRY_SIZE as u16,
        metadata_size: METADATA_SIZE as u16,
        vec_none_word: VEC.1,
        relax_front_id: codegen_id::FRONT_ID_FULL.to_le_bytes(),
        correctness_id: codegen_id::CORRECTNESS_ID.to_le_bytes(),
        pod_layout_hash: codegen_id::POD_LAYOUT_HASH_FULL.to_le_bytes(),
        std_digest: relax_compiler::std_source::DIGEST,
        rustc_version: codegen_id::RUSTC_VERSION,
        crates: &provided_host::PROVIDED,
        // Match provided_host::register_native_macros. Relax excludes its base set.
        macro_sets: &[MkpMacroSet {
            name: makepad_run_native_macros::SET.name,
            stamp: makepad_run_native_macros::SET.stamp.to_le_bytes(),
        }],
    }
};

/// The versions of the kernel's interfaces this image was built against, for a kernel to check
/// before it starts it.
#[used]
#[link_section = "mkp_jit_compat"]
static JIT_COMPAT: [u8; makepad_os_core::self_update::CompatTuple::SECTION_SIZE] = makepad_os_core::self_update::CompatTuple {
    pal_version: makepad_os_core::abi::KERNEL_PAL_VERSION,
    handoff_version: 0,
    video_version: 0,
    hv_version: if cfg!(feature = "vm-host") { makepad_os_core::hv::HV_ABI_VERSION } else { 0 },
}.to_section();

type InitFn = unsafe extern "C" fn(i32, *const *const u8, *const *const u8);

extern "C" {
    static __init_array_start: [InitFn; 0];
    static __init_array_end: [InitFn; 0];
}

/// The image's entry. The C library layer comes up first (the table, the environment, the
/// store's files); then the constructors run with the arguments a Linux process start gives
/// them, which is how std learns its `args`; then the image's own work.
///
/// # Safety
/// Called once by the kernel, on the image's first thread, with its own table.
#[no_mangle]
pub unsafe extern "C" fn _start(pal: *const KernelPalTable) -> ! {
    shim::init(pal);
    let mut init = (&raw const __init_array_start) as *const InitFn;
    let end = (&raw const __init_array_end) as *const InitFn;
    while init < end {
        (*init)(1, shim::argv(), shim::environ_ptr());
        init = init.add(1);
    }
    let table: &'static KernelPalTable = &*pal;
    let passed = std::panic::catch_unwind(|| jit_main(table)).unwrap_or(false);
    let _ = std::io::stdout().flush();
    if !passed && table.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 {
        println!("[jit] bare-metal resident stopped; retaining diagnostic console");
        let _ = std::io::stdout().flush();
        loop { std::thread::park(); }
    }
    shim::exit(if passed { 0 } else { 1 })
}

/// On the disk of the Slice 3B gate: run the NVIDIA driver against `makepad-kvm --mock-nv`
/// (`nv_bridge::HW_VERIFY` instead: against a real GPU).
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const NV_VERIFY: &str = "/s3b/verify";

/// On the disk of the Slice 3F gate: MKPSASS1 kernels in the store, command buffers and graphs,
/// a framebuffer shader and the GPU as a domain resource, against `makepad-kvm --mock-nv`.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S3F_VERIFY: &str = "/s3f/verify";

/// On the RAM-disk store of the Slice 3D gate: the image was booted by the UEFI loader on a
/// q35 machine (OVMF), with the store in RAM rather than on a VirtIO disk.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const UEFI_VERIFY: &str = "/s3d/uefi_verify";

/// On the disk of the Slice 4A gate: the window manager composing on the GPU of
/// `makepad-kvm --mock-nv`, with CPU and GPU apps.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S4A_VERIFY: &str = "/s4a/verify";

/// On the disk of the hypervisor gate: a Linux VM's host side brought up and down
/// (`vm_bridge::probe`).
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const VM_VERIFY: &str = "/vm/verify";

/// On the disk of the Slice 4B gate: each GPU app on a channel and in a GPU address space of
/// its own, a hostile GPU domain, and a live patch with no hold on the GPU.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S4B_VERIFY: &str = "/s4b/verify";

/// On the disk of the Slice 6A gate: the 3D engine's objects, scissored clears and a swap
/// chain read while it is drawn, against `makepad-kvm --mock-nv`.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S6A_VERIFY: &str = "/s6a/verify";
/// On the disk of the Slice 6B gate: draw shaders from their containers (`/s6b/*.gfx`), drawn
/// against `makepad-kvm --mock-nv` and compared with the frames a CPU worked out.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S6B_VERIFY: &str = "/s6b/verify";
/// On the disk of the Slice 6C gate: makepad-hal inside the image, and its channel backend
/// drawing a UI scene and a mesh for three sessions against `makepad-kvm --mock-nv`.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
const S6C_VERIFY: &str = "/s6c/verify";
/// On the disk of an AMD Embedded / discrete Radeon bring-up image: runs live AMD hardware
/// bring-up (PCIe BARs, IP Discovery, VM_CONTEXT0, SDMA0 + GFX fences, DCN probe, and HAL frame).
#[cfg(feature = "selftest")]
const AMD_VERIFY: &str = "/amd/verify";

/// On the disk of an Intel Gen12 / Xe-HPG / Xe-LPG / Xe2 bring-up image: runs live Intel hardware
/// bring-up (PCIe BAR0 GTTMMADR, Forcewake, GMD_ID, GGTT + PPGTT, RCS0/BCS0/CCS0 fences, Display probe, and HAL frame).
#[cfg(feature = "selftest")]
const INTEL_VERIFY: &str = "/intel/verify";

#[cfg(all(feature = "gpu-pci", not(target_arch = "aarch64")))]
fn register_pci_gpus(pal: &'static KernelPalTable) {
    use makepad_platform::makepad_script::shader_compile::register_global_draw_dialect;
    let registry = GPU_REGISTRY.get_or_init(|| Arc::new(GpuRegistry::discover(pal)));
    let mut dialects = std::collections::BTreeSet::new();
    for adapter in &registry.adapters {
        let dialect = adapter.identity.dialect;
        if !dialects.insert(dialect) { continue }
        match adapter.driver {
            Driver::Amd(arch) => register_amd_dialect(dialect, arch),
            Driver::Intel(arch) => register_intel_dialect(dialect, arch),
            Driver::Nvidia => {
                register_global_draw_dialect(dialect, makepad_os_nv::gfx_bin::NvDrawBinary::compile_dialect);
                // The channel's public factory requires a booted GSP. Board bring-up
                // registers it and replaces the cold SASS compiler with the cache.
                continue;
            }
            Driver::Unsupported => continue,
        }
    }
    // AUTO tries factories in registration order. Preserve the boot channel
    // when it owns GOP, registering the other factories after board bring-up.
    if !registry.primary_nvidia().is_some_and(|gpu| gpu.identity.owns_gop_fb) {
        register_display_backends(pal, registry);
    }
}

#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
fn register_display_backends(pal: &'static KernelPalTable, registry: &Arc<GpuRegistry>) {
    let mut backends = std::collections::BTreeSet::new();
    for adapter in &registry.adapters {
        if !matches!(adapter.driver, Driver::Amd(_) | Driver::Intel(_)) { continue }
        let backend = adapter.driver.backend();
        if backends.insert(backend) {
            let registry = registry.clone();
            makepad_hal::Hal::global().register_backend(backend, Box::new(move |_| {
                let composite = OsCompositeBackend::open_live(pal, registry.clone())?;
                if let Ok(mut displays) = composite.displays.try_lock() {
                    nv_bridge::attach_primary_display(&mut displays);
                }
                Ok(Box::new(composite))
            }));
        }
    }
}

#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
fn register_intel_dialect(dialect: u32, arch: makepad_os_intel_isa::isa::IntelArch) {
    let compiler: makepad_platform::makepad_script::shader_compile::DrawDialectCompiler = match arch
    {
        makepad_os_intel_isa::isa::IntelArch::Gen12XeLp => {
            makepad_os_intel_isa::binary::IntelDrawBinary::compile_dialect_gen12
        }
        makepad_os_intel_isa::isa::IntelArch::XeHpg => {
            makepad_os_intel_isa::binary::IntelDrawBinary::compile_dialect_xe_hpg
        }
        makepad_os_intel_isa::isa::IntelArch::Xe2 => {
            makepad_os_intel_isa::binary::IntelDrawBinary::compile_dialect_xe2
        }
    };
    makepad_platform::makepad_script::shader_compile::register_global_draw_dialect(
        dialect,
        compiler,
    );
}

#[cfg(all(feature = "selftest", feature = "gpu-pci", not(target_arch = "aarch64")))]
fn intel_verify_main(pal: &'static KernelPalTable) -> bool {
    let ok = step("intel_hardware_bringup_ok", || {
        let Some((_, desc, arch)) = hal_intel::find_intel_gpu(pal) else {
            return Err("no Intel PCI display controller (0x8086) present".into());
        };
        let hal = makepad_hal::Hal::global();
        hal_intel::LiveIntelBackend::register_if_present(hal, pal);
        register_intel_dialect(makepad_hal::dialect::INTEL_XE, arch);
        let info = hal.open(&makepad_hal::OpenReq {
            backend: makepad_hal::backend_id::INTEL,
            app_key: 0x8086_0001,
            flags: 0,
            dpi_hint: 1.0,
            parent: 0,
        });
        ensure(
            info.session != 0
                && info.backend == makepad_hal::backend_id::INTEL
                && info.dialect == makepad_hal::dialect::INTEL_XE,
            || {
                format!(
                    "Intel HAL open failed: session={} backend={} dialect={}",
                    info.session, info.backend, info.dialect
                )
            },
        )?;
        let win = makepad_hal::Id::new(0, 1);
        let mut cw = makepad_hal::buffers::CmdWriter::new(info.session);
        cw.window_create(
            win,
            makepad_hal::window_kind::NORMAL,
            makepad_hal::Id::NONE,
            [0.0, 0.0, info.max_window[0] as f32, info.max_window[1] as f32],
            false,
        );
        cw.frame_begin(1, makepad_hal::FrameMeta::default());
        let mut load = [makepad_hal::pass_load::DONT_CARE; 5];
        load[0] = makepad_hal::pass_load::CLEAR;
        let mut clear = [[0.0; 4]; 4];
        clear[0] = [0.04, 0.16, 0.28, 1.0];
        cw.pass(makepad_hal::Pass {
            kind: makepad_hal::pass_kind::DRAW,
            color: [makepad_hal::Id::NONE; 4],
            depth: makepad_hal::Id::NONE,
            load,
            clear,
            clear_depth: 1.0,
            samples: 1,
            dpi: 1.0,
            viewport: [0.0, 0.0, info.max_window[0] as f32, info.max_window[1] as f32],
            ..Default::default()
        });
        cw.frame_end(win, makepad_hal::target::WINDOW);
        hal.submit(&cw.buf());
        let st = hal_intel::stats();
        let _ = hal.close(info.session);
        Ok(format!(
            "pci={:04x}:{:04x} arch={arch:?} device={} frames={} flips={} errors={}",
            desc.vendor_id,
            desc.device_id,
            info.device_name(),
            st.frames,
            st.flips,
            st.errors
        ))
    });
    if ok {
        println!(
            "MAKEPADOS_INTEL_VERIFY_PASS: pci=ok forcewake=ok gmd_id=ok ggtt=ok ppgtt=ok rcs_bcs=ok hal_intel=ok"
        );
    }
    ok
}

#[cfg(all(feature = "gpu-pci", not(target_arch = "aarch64")))]
fn register_amd_dialect(dialect: u32, arch: makepad_os_amd_isa::isa::AmdArch) {
    let compiler: makepad_platform::makepad_script::shader_compile::DrawDialectCompiler = match arch {
        makepad_os_amd_isa::isa::AmdArch::Gfx9Vega => {
            makepad_os_amd_isa::binary::AmdDrawBinary::compile_dialect_gfx9
        }
        makepad_os_amd_isa::isa::AmdArch::Gfx10_3Rdna2 => {
            makepad_os_amd_isa::binary::AmdDrawBinary::compile_dialect_gfx10_3
        }
        makepad_os_amd_isa::isa::AmdArch::Gfx11Rdna3 => {
            makepad_os_amd_isa::binary::AmdDrawBinary::compile_dialect_gfx11
        }
    };
    makepad_platform::makepad_script::shader_compile::register_global_draw_dialect(
        dialect,
        compiler,
    );
}

#[cfg(all(feature = "selftest", feature = "gpu-pci", not(target_arch = "aarch64")))]
fn amd_verify_main(pal: &'static KernelPalTable) -> bool {
    let ok = step("amd_hardware_bringup_ok", || {
        let Some((_, desc, arch)) = hal_amd::find_amd_gpu(pal) else {
            return Err("no AMD PCI display controller (0x1002) present".into());
        };
        let hal = makepad_hal::Hal::global();
        hal_amd::LiveAmdBackend::register_if_present(hal, pal);
        register_amd_dialect(makepad_hal::dialect::AMDGPU, arch);
        let info = hal.open(&makepad_hal::OpenReq {
            backend: makepad_hal::backend_id::AMD,
            app_key: 0xA4D0,
            flags: 0,
            dpi_hint: 1.0,
            parent: 0,
        });
        ensure(
            info.session != 0
                && info.backend == makepad_hal::backend_id::AMD
                && info.dialect == makepad_hal::dialect::AMDGPU,
            || format!("AMD HAL open failed: session={} backend={} dialect={}", info.session, info.backend, info.dialect),
        )?;
        let win = makepad_hal::Id::new(0, 1);
        let mut cw = makepad_hal::buffers::CmdWriter::new(info.session);
        cw.window_create(
            win,
            makepad_hal::window_kind::NORMAL,
            makepad_hal::Id::NONE,
            [0.0, 0.0, info.max_window[0] as f32, info.max_window[1] as f32],
            false,
        );
        cw.frame_begin(1, makepad_hal::FrameMeta::default());
        let mut load = [makepad_hal::pass_load::DONT_CARE; 5];
        load[0] = makepad_hal::pass_load::CLEAR;
        let mut clear = [[0.0; 4]; 4];
        clear[0] = [0.05, 0.12, 0.24, 1.0];
        cw.pass(makepad_hal::Pass {
            kind: makepad_hal::pass_kind::DRAW,
            color: [makepad_hal::Id::NONE; 4],
            depth: makepad_hal::Id::NONE,
            load,
            clear,
            clear_depth: 1.0,
            samples: 1,
            dpi: 1.0,
            viewport: [0.0, 0.0, info.max_window[0] as f32, info.max_window[1] as f32],
            ..Default::default()
        });
        cw.frame_end(win, makepad_hal::target::WINDOW);
        hal.submit(&cw.buf());
        let st = hal_amd::stats();
        let _ = hal.close(info.session);
        Ok(format!(
            "pci={:04x}:{:04x} arch={arch:?} device={} frames={} flips={} errors={}",
            desc.vendor_id, desc.device_id, info.device_name(), st.frames, st.flips, st.errors
        ))
    });
    if ok {
        println!("MAKEPADOS_AMD_VERIFY_PASS: pci=ok discovery=ok vm0=ok sdma=ok gfx=ok hal_amd=ok");
    }
    ok
}

/// Keep verification stores on their own framebuffer paths during the std checks.
fn app_boot_target_hint(pal: &'static KernelPalTable) -> Option<app_boot::AppTarget> {
    #[cfg(feature = "selftest")]
    {
        let markers = [
            AMD_VERIFY, INTEL_VERIFY, driver_mgr::DRIVERS_ROOT,
            #[cfg(feature = "gpu-mali")] dso_host::MALI_VERIFY,
            #[cfg(feature = "gpu-mali")] dso_host::DSO_APP_DIR,
            domains::COUNTER_ROOT, APP_SOURCE,
        ];
        if markers.iter().any(|p| Path::new(p).exists()) {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        {
            let markers = [
                driver_mgr::LIVE_MARKER, UEFI_VERIFY, VM_VERIFY, "/s6e/verify", "/s6d/verify", S6C_VERIFY, S6B_VERIFY,
                S6A_VERIFY, S4B_VERIFY, S4A_VERIFY, S3F_VERIFY, NV_VERIFY, nv_bridge::HW_VERIFY,
                domains::DESKLINK_ROOT, domains::WM_ROOT, domains::NET_ROOT,
            ];
            if markers.iter().any(|p| Path::new(p).exists()) {
                return None;
            }
        }
    }
    app_boot::AppTarget::for_store(pal)
}

fn jit_main(pal: &'static KernelPalTable) -> bool {
    let overlap = cfg!(all(target_arch = "aarch64", feature = "gpu-mali",
        not(any(feature = "selftest", feature = "kernel-aot")))) && pal.cpu_count > 1;
    let clock_us = || if overlap { (pal.monotonic_ns)() / 1000 } else { 0 };
    let host_at = clock_us();
    let elapsed_us = || clock_us().saturating_sub(host_at);
    // Before anything can read the codegen identity: the first read fixes the macro sets.
    provided_host::register_native_macros();
    if let Err(why) = usb_bridge::init(pal) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    usb_gadget_bridge::init(pal);
    makepad_os_relax_host::wifi_host::start(pal, usb_bridge::PalUsbHost);
    #[cfg(makepad_os)]
    game_bridge::init();
    println!(
        "makepad-jit: resident Relax image at {:#x}, {} KiB; {} cores, {} MiB of RAM",
        pal.jit_image_base,
        pal.jit_image_len >> 10,
        pal.cpu_count,
        pal.total_ram_bytes >> 20
    );
    let registered = elapsed_us();
    fs_bridge::mount_boot_home_if_present(pal);
    let home = elapsed_us();
    // On the resident Mali image the first /src stat mounts both Git
    // trees. USB discovery and the runtime checks do not read either tree.
    // Kernel build requests and verification stores keep their original order.
    let sources = if overlap {
        std::thread::Builder::new().name("boot-sources".into()).spawn(move || {
            if pal.version >= 10 {
                use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
                (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
            }
            let start = Instant::now();
            let _kept = relax_compiler::zone_alloc::kept();
            shim::ensure_git_mount();
            start.elapsed().as_micros()
        }).map_err(|e| println!("[jit-boot] mounting sources on first access ({e})")).ok()
    } else { None };
    let spawned = elapsed_us();
    // What can replace a bad image comes first: nothing below may keep it from starting.
    // A trial boot of a self-updated kernel starts its health gate; else a pending update runs.
    self_update::on_startup(pal);
    let update = elapsed_us();
    // Authenticated Ethernet OTA, on an image provisioned with an OTA key.
    makepad_os_relax_host::devhub_node::ota_net::start(pal);
    let ota = elapsed_us();
    // A disk that answers slowly or not at all holds up its own mount only.
    let usb_disks = std::thread::Builder::new().name("usb-disks".into()).spawn(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        fs_bridge::mount_usb_disks();
    });
    if let Err(e) = usb_disks { println!("[fs] USB disks are not mounted: {e}"); }
    let usb = elapsed_us();
    let check_tls = || step("jit_host_std_tls_ok", std_tls);
    let early_std = sources.as_ref().map(|_| {
        let ok = check_tls();
        let checked = elapsed_us();
        // The native tables are image data. Their Once also gates the ABI
        // descriptor on both the serial and the overlapped boot paths.
        if ok { provided_host::register_provided_host_crates(); }
        let provided = elapsed_us();
        if ok {
            app_boot::splash_init(pal, makepad_os_core::boot_splash::milestone::RUNTIME, "Starting runtime...");
            app_boot::prepare_relax(pal);
        }
        (ok, checked, provided)
    });
    let ready = elapsed_us();
    // Target selection is the first /src read. Finish the mount here so
    // both manifest probes and the pool seal see the same source generation.
    let mount = sources.map(|worker| worker.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
    let mounted = elapsed_us();
    let app_target = app_boot_target_hint(pal);
    if app_target.is_some() && !early_std.is_some_and(|(ok, ..)| ok) {
        app_boot::splash_init(pal, makepad_os_core::boot_splash::milestone::RUNTIME, "Starting runtime...");
    }
    // On app boots the verifier touches the unwind tables after first present.
    let std_ok = if !cfg!(feature = "selftest") && app_target.is_some() {
        early_std.map_or_else(check_tls, |(ok, ..)| ok)
    } else {
        check_std_runtime()
    };
    // Verification markers always check the digest here. The app boot handles its warm/cold decision.
    #[cfg(feature = "selftest")]
    let digest_ok = app_target.is_some() || app_boot::ensure_std_verified();
    if app_target.is_some() && !std_ok {
        app_boot::splash_fail(pal, "Runtime TLS/unwind self-check failed");
    }
    #[cfg(all(feature = "gpu-pci", not(target_arch = "aarch64")))]
    {
        #[cfg(feature = "selftest")]
        {
            if Path::new(AMD_VERIFY).exists() {
                return std_ok && digest_ok && amd_verify_main(pal);
            }
            if Path::new(INTEL_VERIFY).exists() {
                return std_ok && digest_ok && intel_verify_main(pal);
            }
        }
        // An explicitly selected software image must not offer a physical GPU to AUTO.
        if !cfg!(feature = "cpu-gop") || app_target.is_none() {
            register_pci_gpus(pal);
        }
    }
    let audio = elapsed_us();
    makepad_os_audio_host::init(pal, wm_domains::audio_stalled);
    // (a thread the app detached may have opened a decoder after its main had returned)
    relax_compiler::domain::set_block_goes(|base| { makepad_os_relax_host::hwdec_bridge::reap_owner(base); });
    if let (Some((_, checked, provided)), Some(mount)) = (early_std, mount) {
        let total = elapsed_us();
        println!("[boot-prof] host-us: start={host_at} register={registered} home={} spawn={} update={} ota={} usb={} std={} provided={} environment={} git_parallel={mount} git_wait={} target_splash={} audio={} total={total}",
            home - registered, spawned - home, update - spawned, ota - update, usb - ota, checked - usb, provided - checked,
            ready - provided, mounted - ready, audio - mounted, total - audio);
    }
    #[cfg(target_arch = "x86_64")]
    if Path::new(nv_bridge::HW_VERIFY).exists() {
        nv_bridge::run_hw_trial_if_selected(pal);
    }
    #[cfg(feature = "selftest")]
    {
        #[cfg(feature = "gpu-mali")]
        if Path::new(dso_host::MALI_VERIFY).exists() {
            let mali_ok = dso_host::mali_verify_main(pal);
            return std_ok && digest_ok && mali_ok;
        }
        #[cfg(feature = "gpu-mali")]
        if Path::new(dso_host::DSO_APP_DIR).exists() {
            return std_ok && digest_ok && dso_host::dso_app_main(pal);
        }
        #[cfg(target_arch = "x86_64")]
        {
            if Path::new(UEFI_VERIFY).exists() {
                return std_ok && digest_ok && uefi_verify_main(pal);
            }
            if Path::new(VM_VERIFY).exists() {
                return std_ok && digest_ok && step("vm_bridge_host_side", move || vm_bridge::probe(pal));
            }
            if Path::new("/s6e/verify").exists() {
                return std_ok && digest_ok && cx_guest::run(pal);
            }
            if Path::new("/s6d/verify").exists() {
                return std_ok && digest_ok && nv_bridge::s6d_main(pal);
            }
            if Path::new(S6C_VERIFY).exists() {
                return std_ok && digest_ok && s6c_main(pal);
            }
            if Path::new(S6B_VERIFY).exists() {
                return std_ok && digest_ok && nv_bridge::s6b_main(pal);
            }
            if Path::new(S6A_VERIFY).exists() {
                return std_ok && digest_ok && nv_bridge::s6a_main(pal);
            }
            if Path::new(S4B_VERIFY).exists() {
                return std_ok && digest_ok && gpu_iso_main(pal);
            }
            if Path::new(S4A_VERIFY).exists() {
                return std_ok && digest_ok && gpu_wm_main(pal);
            }
            if Path::new(S3F_VERIFY).exists() {
                return std_ok && digest_ok && nv_bridge::s3f_main(pal);
            }
            if Path::new(NV_VERIFY).exists() || Path::new(nv_bridge::HW_VERIFY).exists() {
                return std_ok && digest_ok && nv_bridge::nv_main(pal, Path::new(nv_bridge::HW_VERIFY).exists());
            }
        }
        #[cfg(target_arch = "x86_64")]
        if Path::new(driver_mgr::LIVE_MARKER).exists() {
            return std_ok && digest_ok && driver_mgr::live_main(pal);
        }
        // Only the KVM gate may load its privileged test drivers on x86.
        #[cfg(target_arch = "x86_64")]
        let driver_gate = pal.boot_flags & BOOT_FLAG_KVM != 0;
        #[cfg(not(target_arch = "x86_64"))]
        let driver_gate = true;
        if driver_gate && Path::new(driver_mgr::DRIVERS_ROOT).exists() {
            return std_ok && digest_ok && driver_mgr::gate_main(pal);
        }
        #[cfg(target_arch = "x86_64")]
        {
            if Path::new(domains::DESKLINK_ROOT).exists() {
                return std_ok && digest_ok && desklink_main(pal);
            }
            if Path::new(domains::WM_ROOT).exists() {
                return std_ok && digest_ok && wm_main(pal);
            }
            if Path::new(domains::NET_ROOT).exists() {
                return std_ok && digest_ok && net_main(pal);
            }
        }
        if Path::new(domains::COUNTER_ROOT).exists() {
            return std_ok && digest_ok && services_main(pal);
        }
    }
    // no test marker: the app the store's sources hold (the DSO from the commercial pack on
    // ARM64, the WM on x86_64), through the cached JIT boot
    if let Some(target) = app_target {
        let _ = domain_host::PAL.set(pal);
        return std_ok && app_boot::boot_cached_jit_app(pal, target);
    }
    #[cfg(feature = "selftest")]
    {
        #[cfg(all(target_arch = "aarch64", feature = "gpu-mali"))]
        if !Path::new(APP_SOURCE).exists() {
            return std_ok && digest_ok && dso_host::mali_verify_main(pal);
        }
        let app_ok = step("jit_compile_and_run_first_app_ok", || compile_and_run_first_app(pal));
        let rt_ipis = (pal.rt_core_ipi_count)();
        if rt_ipis != 0 {
            println!("[FAIL] the realtime core took {rt_ipis} interrupts from other cores");
        }
        let passed = std_ok && digest_ok && app_ok && rt_ipis == 0;
        if passed {
            println!("MAKEPADOS_SLICE1B_PASS: jit_elf=ok std_digest=ok hello_live=42 unwind=ok tls=ok rt_no_ipi=ok");
        }
        passed
    }
    #[cfg(not(feature = "selftest"))]
    {
        println!("[FAIL] makepad-jit: no bootable app in /src (rebuild with --features selftest for bring-up harnesses)");
        false
    }
}

/// Runs one step; a panic in it is that step's failure, not the image's.
fn step(name: &str, run: impl FnOnce() -> Result<String, String> + std::panic::UnwindSafe) -> bool {
    let started = Instant::now();
    let result = std::panic::catch_unwind(run).unwrap_or_else(|payload| Err(format!("panicked: {}", panic_text(&*payload))));
    match result {
        Ok(detail) => {
            println!("[PASS] {name} ({detail}, {} ms)", started.elapsed().as_millis());
            true
        }
        Err(why) => {
            println!("[FAIL] {name}: {why}");
            false
        }
    }
}

pub(crate) fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "a payload that is no string".to_string()
    }
}

fn ensure(holds: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if holds {
        Ok(())
    } else {
        Err(what())
    }
}

#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
mod x86_s6c {
use super::*;

/// makepad-hal's core inside the image, with no desktop under it: a Hal of the step's own opens
/// a session on the headless backend, takes a batch with a window and a frame, and its pump
/// answers the frame.
fn s6c_hal_headless_session() -> Result<String, String> {
    use makepad_hal::buffers::{CmdWriter, EventStore};
    use makepad_hal::types::{backend_id, target, window_kind, FrameMeta, Id, OpenReq};
    let hal = makepad_hal::Hal::new();
    let info = hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key: 0x6c, flags: 0, dpi_hint: 1.0, parent: 0 });
    ensure(info.session != 0 && info.backend == backend_id::HEADLESS, || format!("the headless open answered session {} on backend {}", info.session, info.backend))?;
    let window = Id::new(0, 1);
    let mut w = CmdWriter::new(info.session);
    w.window_create(window, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 64.0, 48.0], false);
    w.frame_begin(1, FrameMeta::default());
    w.frame_end(window, target::WINDOW);
    hal.submit(&w.buf());
    let mut store = EventStore::new(info.session, 16, 256);
    let (mut events, mut frames) = (0u32, 0u32);
    loop {
        let mut buf = store.buf();
        let n = hal.pump(0, &mut buf);
        if n == 0 {
            break;
        }
        events += n;
        frames += store.reader(n, buf.arena_len).filter(|e| format!("{:?}", e.1).starts_with("FrameDone")).count() as u32;
    }
    ensure(frames == 1, || format!("the pump answered {frames} FrameDone events of {events}, not one"))?;
    let stats = hal.with_world(|world| world.session(info.session).map(|s| s.stats));
    let stats = stats.ok_or("the session is not in the Hal's tables")?;
    ensure(stats.frames == 1 && stats.bad_args == 0 && stats.unknown_cmds == 0, || format!("frames {} bad_args {} unknown {}", stats.frames, stats.bad_args, stats.unknown_cmds))?;
    ensure(hal.close(info.session), || "the session did not close".to_string())?;
    hal.before_exit();
    Ok(format!("session {} on the headless backend: 1 frame, {events} events", info.session))
}

// =============================================================================================
// Slice 6C: makepad-hal's channel backend, driven the way three apps drive it
// =============================================================================================

/// The gate's disk: `/s6c/<name>.scene` is a scene with the frames it must give (the format is
/// with `S6cScene` in `os/platforms/x86_64/nv/src/mock_3d.rs`), `/s6c/<name>.gfx` a draw container.
const S6C_DIR: &str = "/s6c";
/// Containers the loader refuses: an unknown uniform block, a changed header, a global store,
/// a register past the program's count, a program without its final exit. Each has a right
/// checksum, so the refusal is the checks', not the checksum's.
const S6C_HOSTILE: [&str; 6] = ["bad_block", "bad_header", "bad_stg", "bad_register", "bad_exit", "bad_branch"];
/// A container the loader takes whose vertex program never ends.
pub(crate) const S6C_RUNAWAY: &str = "loop";
/// How long a session of the gate waits for an answer.
const S6C_ANSWER_MS: u64 = 60_000;
pub(crate) const S6C_NO_BUFFER: u32 = u32::MAX;
/// Frames the two healthy sessions draw after the third one's channel stopped.
const S6C_FRAMES_AFTER_FAULT: usize = 8;

#[derive(Clone)]
pub(crate) struct S6cDraw {
    pipeline: u32,
    vb: u32,
    pub(crate) ib: u32,
    pub(crate) index: [u32; 2],
    /// The instance buffer (`S6C_NO_BUFFER`: none), its first row and its rows.
    pub(crate) inst: [u32; 3],
    pub(crate) ranges: Vec<[u32; 2]>,
    flags: u32,
    scissor: Option<[u32; 4]>,
    textures: Vec<u32>,
    /// The draw call's, the list's, the shader's own and the scope uniforms.
    blocks: [Vec<u8>; 4],
}

pub(crate) struct S6cFrame {
    pass_block: Vec<u8>,
    pub(crate) draws: Vec<S6cDraw>,
    /// What the frame must be: tight RGBA rows.
    want: Vec<u8>,
}

pub(crate) struct S6cScene {
    w: u32,
    h: u32,
    depth: Option<f32>,
    clear: [f32; 4],
    pub(crate) pipelines: Vec<Vec<u8>>,
    textures: Vec<(u32, u32, Vec<u8>)>,
    buffers: Vec<(u32, Vec<u8>)>,
    pub(crate) frames: Vec<S6cFrame>,
}

struct S6cReader<'a>(&'a [u8]);

impl<'a> S6cReader<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err(format!("the file ends inside {what}"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u32s<const N: usize>(&mut self, what: &str) -> Result<[u32; N], String> {
        let mut out = [0u32; N];
        for (v, b) in out.iter_mut().zip(self.take(4 * N, what)?.chunks_exact(4)) {
            *v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        Ok(out)
    }
    fn blob(&mut self, what: &str) -> Result<Vec<u8>, String> {
        let [n] = self.u32s(what)?;
        Ok(self.take(n as usize, what)?.to_vec())
    }
}

fn s6c_parse(bytes: &[u8]) -> Result<S6cScene, String> {
    let mut r = S6cReader(bytes);
    ensure(r.take(8, "its magic")? == b"S6CSCENE", || "not an S6CSCENE file".to_string())?;
    let [w, h, frames, pipelines, textures, buffers] = r.u32s("its header")?;
    let [has_depth, clear_depth] = r.u32s("its header")?;
    let clear = r.u32s::<4>("its header")?.map(f32::from_bits);
    ensure((1..=1024).contains(&w) && (1..=1024).contains(&h) && (1..=16).contains(&frames) && pipelines <= 16 && textures <= 64 && buffers <= 64, || format!("a scene of {w}x{h}, {frames} frames, {pipelines} pipelines, {textures} textures and {buffers} buffers"))?;
    let mut scene = S6cScene { w, h, depth: (has_depth != 0).then_some(f32::from_bits(clear_depth)), clear, pipelines: Vec::new(), textures: Vec::new(), buffers: Vec::new(), frames: Vec::new() };
    for _ in 0..pipelines {
        scene.pipelines.push(r.blob("a pipeline")?);
    }
    for _ in 0..textures {
        let [tw, th] = r.u32s("a texture")?;
        ensure((1..=1024).contains(&tw) && (1..=1024).contains(&th), || format!("a {tw}x{th} texture"))?;
        scene.textures.push((tw, th, r.take(4 * (tw * th) as usize, "a texture")?.to_vec()));
    }
    for _ in 0..buffers {
        let [kind] = r.u32s("a buffer")?;
        scene.buffers.push((kind, r.blob("a buffer")?));
    }
    for _ in 0..frames {
        let pass_block = r.blob("a pass's uniforms")?;
        let [count] = r.u32s("a frame")?;
        let mut draws = Vec::new();
        for _ in 0..count {
            let [pipeline, vb, ib, first, indices, inst, row, rows, flags, ranges, texs, scissored] = r.u32s("a draw")?;
            let scissor = r.u32s::<4>("a draw")?;
            let mut d = S6cDraw { pipeline, vb, ib, index: [first, indices], inst: [inst, row, rows], ranges: Vec::new(), flags, scissor: (scissored != 0).then_some(scissor), textures: Vec::new(), blocks: Default::default() };
            for _ in 0..ranges {
                d.ranges.push(r.u32s("a draw's runs")?);
            }
            for _ in 0..texs {
                let [texture] = r.u32s("a draw's textures")?;
                d.textures.push(texture);
            }
            for block in &mut d.blocks {
                *block = r.blob("a draw's uniforms")?;
            }
            let buffer = |k: u32| k < buffers || k == S6C_NO_BUFFER;
            ensure(pipeline < pipelines && vb < buffers && ib < buffers && buffer(inst) && d.textures.iter().all(|t| *t < textures), || "a draw that names what the scene has not".to_string())?;
            draws.push(d);
        }
        let want = r.take(4 * (w * h) as usize, "a frame")?.to_vec();
        scene.frames.push(S6cFrame { pass_block, draws, want });
    }
    ensure(r.0.is_empty(), || format!("{} bytes after the last frame", r.0.len()))?;
    Ok(scene)
}

pub(crate) fn s6c_read(name: &str, ext: &str) -> Result<Vec<u8>, String> {
    let path = format!("{S6C_DIR}/{name}.{ext}");
    std::fs::read(&path).map_err(|err| format!("{path}: {err}"))
}

pub(crate) fn s6c_scene(name: &str) -> Result<S6cScene, String> {
    s6c_parse(&s6c_read(name, "scene")?).map_err(|err| format!("{name}.scene: {err}"))
}

/// The pixels where two frames of tight RGBA rows differ, as (x, y).
fn s6c_differ(got: &[u8], want: &[u8], w: u32) -> Vec<(u32, u32)> {
    let texels = got.chunks_exact(4).zip(want.chunks_exact(4)).enumerate();
    texels.filter(|(_, (g, t))| g != t).map(|(at, _)| (at as u32 % w, at as u32 / w)).collect()
}

/// An id of a session of the gate: the scene's index, first generation.
pub(crate) fn s6c_id(index: u32) -> makepad_hal::types::Id {
    makepad_hal::types::Id::new(index, 1)
}

/// A session of the gate: an app's side of the HAL (commands in, events out), on the channel
/// backend, drawing one scene.
pub(crate) struct S6cApp {
    pub(crate) sid: u32,
    name: &'static str,
    pub(crate) store: makepad_hal::buffers::EventStore,
    /// Frames submitted, and the `FrameDone` events that answered them.
    frame: u64,
    pub(crate) frames_done: u64,
    pub(crate) ready: Vec<makepad_hal::types::Id>,
    pub(crate) failed: Vec<makepad_hal::types::Id>,
    atlas_alias: Option<makepad_hal::types::Id>,
}

impl S6cApp {
    pub(crate) fn window_flood(&mut self, hal: &makepad_hal::Hal) -> Result<(), String> {
        use makepad_hal::buffers::CmdWriter;
        use makepad_hal::types::{format, pass_kind, pass_load, target, usage, Attr, FrameMeta, Pass};
        let before = hal_nv::session_info(self.sid).ok_or("missing frame counters")?;
        let mut batch = CmdWriter::new(self.sid);
        let offscreen = s6c_id(21);
        batch.texture_create(offscreen, usage::RENDER_TARGET, format::RGBA8, 1, 1, [1, 1], Attr::default());
        let mut pass = Pass { kind: pass_kind::DRAW, samples: 1, dpi: 1.0, ..Default::default() };
        pass.load[0] = pass_load::CLEAR;
        // Put a persistent texture pass in the middle of a burst of four frames.
        for n in 0..4 {
            self.frame += 1;
            batch.frame_begin(self.frame, FrameMeta::default());
            if n == 1 {
                let mut texture_pass = pass;
                texture_pass.color[0] = offscreen;
                batch.pass(texture_pass);
            }
            batch.pass(pass);
            batch.frame_end(s6c_id(0), target::WINDOW);
        }
        hal.submit(&batch.buf());
        let want = self.frame;
        self.pump(hal, "four frame answers", |app| app.frames_done == want)?;
        let after = hal_nv::session_info(self.sid).ok_or("missing frame counters")?;
        ensure(after.superseded_frames == before.superseded_frames + 2 && after.frames_shown == before.frames_shown + 2, ||
            format!("a mixed frame and the last pure window frame should be shown: {before:?} -> {after:?}"))
    }

    pub(crate) fn refuse_containers(&mut self, hal: &makepad_hal::Hal, ui: &S6cScene) -> Result<String, String> {
        use makepad_hal::buffers::CmdWriter;
        use makepad_hal::types::{dialect, Attr, PipelineDesc};
        for (k, name) in S6C_HOSTILE.iter().enumerate() {
            let id = s6c_id(32 + k as u32);
            let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &s6c_read(name, "gfx")?, &[], &[]);
            let mut w = CmdWriter::new(self.sid);
            w.pipeline_create(id, dialect::SASS, Attr::default(), &blob);
            hal.submit(&w.buf());
            self.pump(hal, "answer to a hostile container", |app| app.failed.contains(&id) || app.ready.contains(&id))?;
            ensure(self.failed.contains(&id) && !self.ready.contains(&id), || format!("{name}.gfx was taken as a pipeline"))?;
        }
        self.exact(hal, ui, 0)?;
        let info = hal_nv::session_info(self.sid).ok_or("the backend lost the UI session")?;
        ensure(info.fault.is_none(), || format!("the UI session after the refusals: {info:?}"))?;
        Ok(format!("{} containers with right checksums ({}) each answered PipelineFailed by the loader; the session's next frame is exact", S6C_HOSTILE.len(), S6C_HOSTILE.join(", ")))
    }

    /// Opens a session and gives it the scene: a window, the depth target, textures, buffers
    /// and pipelines (every one from `pipeline` when that is given).
    pub(crate) fn open(hal: &makepad_hal::Hal, scene: &S6cScene, name: &'static str, key: u64, pipeline: Option<&[u8]>) -> Result<S6cApp, String> {
        use makepad_hal::buffers::{CmdWriter, EventStore};
        use makepad_hal::types::{backend_id, dialect, format, usage, window_kind, Attr, Id, OpenReq, PipelineDesc};
        let info = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, app_key: key, flags: 0, dpi_hint: 1.0, parent: 0 });
        ensure(info.session != 0 && info.backend == backend_id::NVCHANNEL && info.dialect == dialect::SASS, || format!("{name}: the open answered session {} on backend {} with dialect {}", info.session, info.backend, info.dialect))?;
        let mut w = CmdWriter::new(info.session);
        w.window_create(s6c_id(0), window_kind::NORMAL, Id::NONE, [0.0, 0.0, scene.w as f32, scene.h as f32], false);
        if scene.depth.is_some() {
            w.texture_create(s6c_id(0), usage::RENDER_TARGET, format::DEPTH32F, scene.w, scene.h, [1, 1], Attr::default());
        }
        for (k, (tw, th, rgba)) in scene.textures.iter().enumerate() {
            let id = s6c_id(1 + k as u32);
            w.texture_create(id, usage::SAMPLED, format::RGBA8, *tw, *th, [1, 1], Attr::default());
            w.texture_update_owned(id, 0, [0, 0, *tw, *th], 0, rgba.clone());
        }
        for (k, (kind, bytes)) in scene.buffers.iter().enumerate() {
            let id = s6c_id(k as u32);
            w.buffer_create(id, *kind as u16, bytes.len() as u64, Attr::default());
            w.buffer_update_owned(id, 0, bytes.clone());
        }
        for (k, container) in scene.pipelines.iter().enumerate() {
            let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), pipeline.unwrap_or(container), &[], &[]);
            w.pipeline_create(s6c_id(k as u32), dialect::SASS, Attr::default(), &blob);
        }
        hal.submit(&w.buf());
        Ok(S6cApp { sid: info.session, name, store: EventStore::new(info.session, 64, 4096), frame: 0, frames_done: 0, ready: Vec::new(), failed: Vec::new(), atlas_alias: None })
    }

    /// Pumps the session's events until `until` holds.
    pub(crate) fn pump(&mut self, hal: &makepad_hal::Hal, what: &str, until: impl Fn(&S6cApp) -> bool) -> Result<(), String> {
        use makepad_hal::events::HalEvent;
        let started = Instant::now();
        while !until(self) {
            if started.elapsed() > Duration::from_millis(S6C_ANSWER_MS) {
                return Err(format!("{}: no {what} after {S6C_ANSWER_MS} ms ({} of {} frames answered; backend {:?})", self.name, self.frames_done, self.frame, hal_nv::stats()));
            }
            let mut buf = self.store.buf();
            let n = hal.pump(20_000_000, &mut buf);
            for (_, event) in self.store.reader(n, buf.arena_len) {
                match event {
                    HalEvent::FrameDone { .. } => self.frames_done += 1,
                    HalEvent::PipelineReady { pipeline } => self.ready.push(pipeline),
                    HalEvent::PipelineFailed { pipeline, .. } => self.failed.push(pipeline),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// One frame of the scene as a HAL packet: one pass onto the window (and the depth target),
    /// cleared, with the frame's draws. Returns when its `FrameDone` came.
    fn draw(&mut self, hal: &makepad_hal::Hal, scene: &S6cScene, k: usize) -> Result<(), String> {
        self.submit_frame(hal, scene, k);
        let want = self.frame;
        self.pump(hal, "FrameDone", |app| app.frames_done >= want)
    }

    pub(crate) fn submit_frame(&mut self, hal: &makepad_hal::Hal, scene: &S6cScene, k: usize) {
        use makepad_hal::buffers::CmdWriter;
        use makepad_hal::types::{pass_kind, pass_load, target, Draw, FrameMeta, Id, Inst, Pass, Range};
        let f = &scene.frames[k];
        self.frame += 1;
        let mut w = CmdWriter::new(self.sid);
        w.frame_begin(self.frame, FrameMeta::default());
        let uniforms = w.put_uniform_bytes(&f.pass_block);
        let mut load = [pass_load::DONT_CARE; 5];
        load[0] = pass_load::CLEAR;
        if scene.depth.is_some() {
            load[4] = pass_load::CLEAR;
        }
        let mut clear = [[0.0; 4]; 4];
        clear[0] = scene.clear;
        w.pass(Pass {
            kind: pass_kind::DRAW,
            color: [Id::NONE; 4],
            depth: if scene.depth.is_some() { s6c_id(0) } else { Id::NONE },
            load,
            clear,
            clear_depth: scene.depth.unwrap_or(1.0),
            viewport: [0.0, 0.0, scene.w as f32, scene.h as f32],
            dpi: 1.0,
            samples: 1,
            uniforms,
            ..Default::default()
        });
        for d in &f.draws {
            let textures: Vec<Id> = d.textures.iter().map(|t| if *t == 0 { self.atlas_alias.unwrap_or(s6c_id(1)) } else { s6c_id(1 + t) }).collect();
            let tex = w.put_ids(&textures);
            let inst_ranges = w.put_pairs(&d.ranges);
            let uniforms = [0, 1, 2, 3].map(|b| w.put_uniform_bytes(&d.blocks[b]));
            w.draw(Draw {
                storage_buffers: Range::default(),
                pipeline: s6c_id(d.pipeline),
                vb: s6c_id(d.vb),
                ib: s6c_id(d.ib),
                index: d.index,
                inst: if d.inst[0] == S6C_NO_BUFFER { Inst::none(d.inst[2]) } else { Inst::buffer(s6c_id(d.inst[0]), d.inst[1], d.inst[2]) },
                inst_ranges,
                uniforms,
                ubufs: [Id::NONE; 4],
                tex,
                pick_tex: Range::default(),
                scissor: d.scissor.map_or([f32::NAN; 4], |s| s.map(|v| v as f32)),
                flags: d.flags,
                ..Default::default()
            });
        }
        w.frame_end(s6c_id(0), target::WINDOW);
        hal.submit(&w.buf());
    }

    /// The window's newest completed frame, read by the host.
    fn pixels(&self, hal: &makepad_hal::Hal, scene: &S6cScene) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + Duration::from_millis(S6C_ANSWER_MS);
        let px = loop {
            let seen = hal_nv::stats().jobs_done;
            if let Some(pixels) = hal.window_pixels(self.sid, Some(s6c_id(0))) {
                break pixels;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure(!left.is_zero() && hal.wait_until(left, |_| hal_nv::stats().jobs_done != seen), || format!("{}: readback of its completed frame timed out", self.name))?;
        };
        ensure((px.w, px.h) == (scene.w, scene.h) && px.rgba.len() == 4 * (scene.w * scene.h) as usize, || format!("{}: a {}x{} frame of {} bytes for a {}x{} scene", self.name, px.w, px.h, px.rgba.len(), scene.w, scene.h))?;
        Ok(px.rgba)
    }

    /// Draws frame `k` and compares what the window shows with the CPU's frame, byte for byte.
    pub(crate) fn exact(&mut self, hal: &makepad_hal::Hal, scene: &S6cScene, k: usize) -> Result<(), String> {
        self.draw(hal, scene, k)?;
        let (got, want) = (self.pixels(hal, scene)?, &scene.frames[k].want);
        let differ = s6c_differ(&got, want, scene.w);
        match differ.first() {
            None => Ok(()),
            Some(&(x, y)) => {
                let at = 4 * (y * scene.w + x) as usize;
                Err(format!("{} frame {} (scene frame {k}): {} pixels differ from the CPU's, the first at ({x}, {y}): {:?}, not {:?}", self.name, self.frame, differ.len(), &got[at..at + 4], &want[at..at + 4]))
            }
        }
    }
}

/// What the steps of the gate share.
#[derive(Default)]
struct S6cGate {
    hal: Option<Arc<makepad_hal::Hal>>,
    ui: Option<S6cScene>,
    mesh: Option<S6cScene>,
    /// The UI session, the mesh session and the one whose program never ends.
    a: Option<S6cApp>,
    b: Option<S6cApp>,
    c: Option<S6cApp>,
    /// What was live on the device before the first session.
    baseline: [usize; 5],
}

impl S6cGate {
    fn ui_scene(&mut self, pal: &'static KernelPalTable) -> Result<String, String> {
        self.baseline = nv_bridge::s6c_boot(pal)?;
        let hal = makepad_hal::Hal::new();
        hal_nv::Direct3dChannel::register(&hal);
        let ui = s6c_scene("ui")?;
        let f = ui.frames.first().ok_or("ui.scene has no frame")?;
        let (draws, blended, scissored, runs) = (f.draws.len(), f.draws.iter().filter(|d| d.flags & makepad_hal::types::Draw::BLEND != 0).count(), f.draws.iter().filter(|d| d.scissor.is_some()).count(), f.draws.iter().map(|d| d.ranges.len().max(1)).sum::<usize>());
        ensure(draws >= 12 && ui.textures.len() >= 2 && blended > 0 && scissored > 0, || format!("ui.scene has {draws} draws, {} textures, {blended} blended and {scissored} scissored draws", ui.textures.len()))?;
        let detail = format!("{draws} draws ({blended} blended, {scissored} scissored, {runs} runs of instance rows) of {} textures onto {}x{}", ui.textures.len(), ui.w, ui.h);
        self.a = Some(S6cApp::open(&hal, &ui, "ui", 0x6C01, None)?);
        (self.hal, self.ui) = (Some(hal), Some(ui));
        let S6cGate { hal: Some(hal), ui: Some(ui), a: Some(a), .. } = self else { return Err("the gate lost its session".into()) };
        a.exact(hal, ui, 0)?;
        Ok(format!("session {} through the HAL: {detail}, all {} texels the CPU's bytes", a.sid, ui.w * ui.h))
    }

    fn mesh_scene(&mut self) -> Result<String, String> {
        let hal = self.hal.as_ref().ok_or("the HAL is not up")?;
        let mesh = s6c_scene("mesh")?;
        ensure(mesh.depth.is_some() && mesh.frames.len() >= 3, || format!("mesh.scene has {} frames and depth {:?}", mesh.frames.len(), mesh.depth))?;
        let mut b = S6cApp::open(hal, &mesh, "mesh", 0x6C02, None)?;
        let drawn = (0..mesh.frames.len()).try_for_each(|k| b.exact(hal, &mesh, k));
        let detail = format!("session {}: an indexed, depth-tested mesh of {} indices from {} angles onto {}x{} with a DEPTH32F target, every frame the CPU's bytes", b.sid, mesh.frames[0].draws.iter().map(|d| d.index[1]).sum::<u32>(), mesh.frames.len(), mesh.w, mesh.h);
        (self.b, self.mesh) = (Some(b), Some(mesh));
        drawn.map(|()| detail)
    }

    fn perturbation(&mut self) -> Result<String, String> {
        let S6cGate { hal: Some(hal), ui: Some(ui), a: Some(a), .. } = self else { return Err("the UI session is not up".into()) };
        let at = (ui.w / 2 + 1, ui.h / 3);
        nv_bridge::s6c_poke_front(hal_nv::owner_of(a.sid), at.0, at.1)?;
        let differ = s6c_differ(&a.pixels(hal, ui)?, &ui.frames[0].want, ui.w);
        ensure(differ == [at], || format!("one bit of texel {at:?} changed, and the comparison found {} differing pixels (first {:?})", differ.len(), differ.first()))?;
        Ok(format!("one bit of texel ({}, {}) of the shown frame changed in VRAM: the comparison names that pixel and no other", at.0, at.1))
    }

    /// One more exact frame for each of the two healthy sessions, `n` times over.
    fn both_exact(&mut self, n: usize) -> Result<(), String> {
        let S6cGate { hal: Some(hal), ui: Some(ui), mesh: Some(mesh), a: Some(a), b: Some(b), .. } = self else { return Err("the two sessions are not up".into()) };
        for k in 0..n {
            a.exact(hal, ui, 0)?;
            b.exact(hal, mesh, k % mesh.frames.len())?;
        }
        Ok(())
    }

    /// The two healthy sessions as the backend sees them, each checked against what its app
    /// counted: every frame answered, shown and flipped once, no fault.
    fn both_info(&self) -> Result<[hal_nv::SessionInfo; 2], String> {
        let (Some(a), Some(b)) = (&self.a, &self.b) else { return Err("the two sessions are not up".into()) };
        let mut out = [hal_nv::SessionInfo::default(); 2];
        for (slot, app) in out.iter_mut().zip([a, b]) {
            let info = hal_nv::session_info(app.sid).ok_or_else(|| format!("{}: the backend has no such session", app.name))?;
            ensure(info.fault.is_none() && info.chid.is_some(), || format!("{}: {info:?}", app.name))?;
            ensure(info.flips == app.frame && info.frames_shown == app.frame && info.frames_done == app.frame && app.frames_done == app.frame, || format!("{}: {} frames drawn, {} FrameDone events; the backend counts {info:?}", app.name, app.frame, app.frames_done))?;
            *slot = info;
        }
        Ok(out)
    }

    fn two_sessions(&mut self) -> Result<String, String> {
        self.both_exact(4)?;
        let [a, b] = self.both_info()?;
        ensure(a.chid != b.chid && a.owner != b.owner, || format!("the two sessions share a channel: {a:?} and {b:?}"))?;
        Ok(format!("two sessions on two channels of their own (chid {} and chid {}), frames interleaved and every one exact; flips = frames shown = FrameDone: {} and {}", a.chid.unwrap_or(0), b.chid.unwrap_or(0), a.flips, b.flips))
    }

    fn no_wait(&mut self) -> Result<String, String> {
        s6c_jobs_settled()?;
        hal_nv::check_worker()?;
        nv_bridge::s6c_raw_progress(|| self.both_exact(1))?;
        let s = hal_nv::stats();
        let frames = self.a.as_ref().map_or(0, |a| a.frame) + self.b.as_ref().map_or(0, |b| b.frame);
        ensure(s.waits_under_lock == 0, || format!("{} fence waits entered under the HAL's lock: {s:?}", s.waits_under_lock))?;
        let bridge_waits = s.waits_under_bridge;
        ensure(bridge_waits == 0, || format!("the bridge entered {bridge_waits} fence waits"))?;
        ensure(s.sections >= frames && s.jobs_done > 0, || format!("the measure saw too little: {s:?} for {frames} frames"))?;
        Ok(format!("{} sections and {} completed jobs for {frames} frames; waits_under_hal_lock={} waits_under_bridge={bridge_waits}; {} IRQ sleeps, {} deferrals", s.sections, s.jobs_done, s.waits_under_lock, s.worker_waits, s.deferred))
    }

    fn hostile(&mut self) -> Result<String, String> {
        let S6cGate { hal: Some(hal), ui: Some(ui), a: Some(a), .. } = self else { return Err("the UI session is not up".into()) };
        a.refuse_containers(hal, ui)
    }

    fn runaway(&mut self) -> Result<String, String> {
        let S6cGate { hal: Some(hal), ui: Some(ui), .. } = self else { return Err("the HAL is not up".into()) };
        let looping = s6c_read(S6C_RUNAWAY, "gfx")?;
        let mut c = S6cApp::open(hal, ui, "runaway", 0x6C03, Some(&looping))?;
        let pipeline = s6c_id(0);
        let run = (|| -> Result<hal_nv::SessionInfo, String> {
            c.pump(hal, "answer to the looping container", |app| app.failed.contains(&pipeline) || app.ready.contains(&pipeline))?;
            ensure(c.ready.contains(&pipeline), || "the loader refused the looping container: nothing ran".to_string())?;
            // Its frame is answered once its channel stopped; it is never shown.
            c.draw(hal, ui, 0)?;
            let info = hal_nv::session_info(c.sid).ok_or("the backend has no runaway session")?;
            ensure(info.fault.is_some() && info.frames_shown == 0 && info.flips == 0 && info.frames_done == 1, || format!("the runaway session after its frame: {info:?}"))?;
            Ok(info)
        })();
        self.c = Some(c);
        let info = run?;
        self.both_exact(S6C_FRAMES_AFTER_FAULT)?;
        let [a, b] = self.both_info()?;
        ensure(info.chid.is_some() && info.chid != a.chid && info.chid != b.chid, || format!("the runaway session's channel {:?} is one of {:?} and {:?}", info.chid, a.chid, b.chid))?;
        Ok(format!("a program without an end passed the loader and stopped its own channel (chid {}, at {:#x}): its frame answered, nothing shown; the other two sessions drew {S6C_FRAMES_AFTER_FAULT} more frames each, all exact", info.chid.unwrap_or(0), info.fault.unwrap_or(0)))
    }

    fn unmapped_target(&mut self) -> Result<String, String> {
        let detail = nv_bridge::s6c_unmapped_target()?;
        self.both_exact(1)?;
        self.both_info()?;
        Ok(format!("{detail}; the two sessions' next frames are exact"))
    }

    fn superseded_window_frame_is_answered_undrawn(&mut self) -> Result<(), String> {
        self.a.as_mut().unwrap().window_flood(self.hal.as_ref().unwrap())
    }

    fn pressed_session_slows_only_itself(&mut self) -> Result<(), String> {
        use makepad_hal::buffers::CmdWriter;
        use makepad_hal::types::{buffer_kind, Attr};
        let (hal, a, b) = (self.hal.as_ref().unwrap(), self.a.as_ref().unwrap(), self.b.as_ref().unwrap());
        let a0 = hal_nv::session_info(a.sid).ok_or("missing producer")?;
        let b0 = hal_nv::session_info(b.sid).ok_or("missing peer")?;
        let id = s6c_id(23);
        let mut batch = CmdWriter::new(a.sid);
        let row = 16 * 1024;
        batch.buffer_create(id, buffer_kind::VERTEX, row, Attr::default());
        let count = a0.host_soft / row + 1;
        for i in 0..count {
            batch.buffer_update_owned(id, 0, vec![i as u8; row as usize]);
        }
        hal.submit(&batch.buf());
        let queued = hal_nv::session_info(a.sid).unwrap();
        ensure(queued.host_bytes > queued.host_soft, || format!("uploads behind the allocation did not exceed the producer's budget: {queued:?}"))?;
        hal.submit(&CmdWriter::new(b.sid).buf());
        hal.submit(&CmdWriter::new(a.sid).buf());
        let mut events = makepad_hal::buffers::EventStore::new(a.sid, 16, 512);
        let start = Instant::now();
        loop {
            let a1 = hal_nv::session_info(a.sid).unwrap();
            if a1.host_bytes == 0 {
                let b1 = hal_nv::session_info(b.sid).unwrap();
                return ensure(a1.slowed_batches == a0.slowed_batches + 1 && b1.slowed_batches == b0.slowed_batches && a1.buffer_uploads == a0.buffer_uploads + count, ||
                    format!("pressure/dispatch counters for the producer {a0:?} -> {a1:?}, peer {b0:?} -> {b1:?}"));
            }
            ensure(start.elapsed() < Duration::from_millis(S6C_ANSWER_MS), || "uploads did not drain".to_owned())?;
            hal.pump(20_000_000, &mut events.buf());
        }
    }

    fn lent_texture_draws_through_share_and_frees_in_order(&self, hal: &makepad_hal::Hal) -> Result<(), String> {
        use makepad_hal::buffers::CmdWriter;
        use makepad_hal::session::{LentRef, HOST};
        use makepad_hal::types::{format, usage, Attr, Id};
        let ui = self.ui.as_ref().ok_or("no UI reference")?;
        let mut app = S6cApp::open(hal, ui, "borrower", 0x6E02, None)?;
        let (w, h, rgba) = &ui.textures[0];
        let source = s6c_id(1);
        let mut host = CmdWriter::new(HOST);
        host.texture_create(source, usage::SAMPLED, format::RGBA8, *w, *h, [1, 1], Attr::default());
        host.texture_update_owned(source, 0, [0, 0, *w, *h], 0, rgba.clone());
        hal.submit(&host.buf());
        app.atlas_alias = Some(hal.with_world(|world| -> Result<Id, String> {
            let mut atlas = world.session(HOST).unwrap().textures.get(HOST, source).map_err(|e| format!("missing atlas: {e:?}"))?.val.clone();
            atlas.lent = Some(LentRef { child: HOST, tex: source, window: Id::NONE });
            let alias = world.alloc_lent();
            world.session_mut(app.sid).unwrap().textures.insert(app.sid, alias, HOST, atlas).map_err(|e| format!("alias: {e:?}"))?;
            Ok(alias)
        })?);
        app.submit_frame(hal, ui, 0);
        // Retire the atlas after recording the borrower, while its frame may still be queued.
        let mut retire = CmdWriter::new(HOST);
        retire.texture_destroy(source);
        hal.submit(&retire.buf());
        app.pump(hal, "atlas frame", |a| a.frames_done == a.frame)?;
        ensure(app.pixels(hal, ui)? == ui.frames[0].want, || "borrowed atlas pixels differ from the CPU scene".into())?;
        ensure(hal.close(app.sid), || "the atlas borrower did not close".into())
    }

    /// Everything a session held is back when its close has run.
    fn settled(&self, what: &str) -> Result<(), String> {
        s6c_jobs_settled()?;
        let live = nv_bridge::s6c_live()?;
        ensure(live == self.baseline, || format!("after {what}: VRAM blocks, pinned buffers, domain channels, page-table pages and quarantined blocks are {live:?}, and were {:?} before the first session", self.baseline))
    }

    fn teardown(&mut self) -> Result<String, String> {
        let hal = self.hal.clone().ok_or("the HAL is not up")?;
        // The three sessions, one of them stopped on its fault.
        let mut closed = 0;
        for app in [self.a.take(), self.b.take(), self.c.take()].into_iter().flatten() {
            ensure(hal.close(app.sid), || format!("{}: its session did not close", app.name))?;
            closed += 1;
        }
        ensure(closed == 3, || format!("{closed} sessions were open, not three"))?;
        self.settled("the three sessions' close")?;
        for (cycle, mesh) in [(2u64, false), (3, true)] {
            let Some(scene) = (if mesh { &self.mesh } else { &self.ui }) else { return Err("the scenes are gone".into()) };
            let mut app = S6cApp::open(&hal, scene, if mesh { "mesh again" } else { "ui again" }, 0x6C10 + cycle, None)?;
            let drawn = app.exact(&hal, scene, 0);
            ensure(hal.close(app.sid), || format!("{}: its session did not close", app.name))?;
            drawn?;
            self.settled(if mesh { "the third cycle" } else { "the second cycle" })?;
        }
        self.lent_texture_draws_through_share_and_frees_in_order(&hal)?;
        hal.before_exit();
        self.hal = None;
        ensure(nv_bridge::s6c_live()? == self.baseline, || "the host or a borrower retained an allocation after shutdown".into())?;
        println!("[PASS] lent_texture_draws_through_share_and_frees_in_order");
        let live = nv_bridge::s6c_live()?;
        nv_bridge::s6c_shutdown()?;
        Ok(format!("three open and close cycles, the first with a session whose channel had stopped: {} VRAM blocks, {} pinned buffers, {} domain channels and {} page-table pages live as before the first session, {} blocks in quarantine; worker joined, device down", live[0], live[1], live[2], live[3], live[4]))
    }
}

/// Waits until the backend's worker has answered every job it was sent.
pub(crate) fn s6c_jobs_settled() -> Result<(), String> {
    let started = Instant::now();
    loop {
        let s = hal_nv::stats();
        if s.jobs_done == s.jobs_sent {
            return Ok(());
        }
        if started.elapsed() > Duration::from_millis(S6C_ANSWER_MS) {
            return Err(format!("the backend's worker did not finish its jobs: {s:?}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The Slice 6C gate, against `makepad-kvm --mock-nv`.
pub(super) fn s6c_main(pal: &'static KernelPalTable) -> bool {
    use std::panic::AssertUnwindSafe;
    let mut g = S6cGate::default();
    let headless_ok = step("s6c_hal_headless_session_ok", s6c_hal_headless_session);
    let ui_ok = headless_ok && step("s6c_ui_scene_matches_cpu_reference_ok", AssertUnwindSafe(|| g.ui_scene(pal)));
    let mesh_ok = ui_ok && step("s6c_mesh_depth_frames_match_cpu_reference_ok", AssertUnwindSafe(|| g.mesh_scene()));
    let neg_ok = mesh_ok && step("s6c_one_pixel_perturbation_caught_ok", AssertUnwindSafe(|| g.perturbation()));
    let two_ok = neg_ok && step("s6c_two_sessions_two_channels_ok", AssertUnwindSafe(|| g.two_sessions()));
    let wait_ok = two_ok && step("s6c_no_wait_under_hal_lock_ok", AssertUnwindSafe(|| g.no_wait()));
    let hostile_ok = wait_ok && step("s6c_static_hostile_blobs_refused_ok", AssertUnwindSafe(|| g.hostile()));
    let runaway_ok = hostile_ok && step("s6c_runaway_blob_faults_own_channel_ok", AssertUnwindSafe(|| g.runaway()));
    let unmapped_ok = runaway_ok && step("s6c_unmapped_target_faults_own_channel_ok", AssertUnwindSafe(|| g.unmapped_target()));
    // The whole run kept the rule, not only the frames before the faults.
    let waits = hal_nv::stats().waits_under_lock;
    let queue_ok = unmapped_ok && step("superseded_window_frame_is_answered_undrawn", AssertUnwindSafe(|| g.superseded_window_frame_is_answered_undrawn().map(|()| "two drawn and four answered".into())))
        && step("pressed_session_slows_only_itself", AssertUnwindSafe(|| g.pressed_session_slows_only_itself().map(|()| "all uploads reached the GPU".into())));
    let down_ok = queue_ok && step("s6c_teardown_zero_leak_ok", AssertUnwindSafe(|| g.teardown()));
    if let Some(hal) = g.hal.take() {
        hal.before_exit();
    }
    if let Err(why) = nv_bridge::s6c_shutdown() {
        println!("[nv] shutdown after a failed step: {why}");
    }
    let passed = down_ok && waits == 0 && hal_nv::stats().waits_under_lock == 0 && nv_bridge::WAITS_UNDER_BRIDGE.load(std::sync::atomic::Ordering::Relaxed) == 0;
    if passed {
        println!("MAKEPADOS_SLICE6C_PASS: hal=in_image ui=bit_exact mesh=bit_exact sessions=3 channels=3 waits_under_hal_lock=0 waits_under_bridge=0 hostile=refused runaway=isolated leak=0");
    }
    passed
}
}

#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
use x86_s6c::s6c_main;
// The Slice 6C gate's scenes and sessions, which the Slice 6E guest (`cx_guest`) and the NV
// backend's gates (`hal_nv`) drive too.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
pub(crate) use x86_s6c::{s6c_id, s6c_jobs_settled, s6c_read, s6c_scene, S6cApp, S6C_NO_BUFFER, S6C_RUNAWAY};

/// The thread pointer: `fs:[0]` on x86-64 Linux, `tpidr_el0` on AArch64 Linux.
fn thread_pointer() -> u64 {
    let tp: u64;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) tp, options(nostack, readonly, preserves_flags));
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el0", out(reg) tp, options(nostack, readonly, preserves_flags));
    }
    tp
}

struct CountsItsDrop(Arc<AtomicU32>);

impl Drop for CountsItsDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

thread_local! {
    static ORDINAL: Cell<u64> = const { Cell::new(0) };
    static DROPPED_AT_EXIT: RefCell<Option<CountsItsDrop>> = const { RefCell::new(None) };
}

const WORKERS: u64 = 4;

/// Check the boot thread without starting workers or raising a panic.
fn std_tls() -> Result<String, String> {
    // On x86-64 the kernel saves x87, SSE and AVX state and never turns AVX-512 on: std's
    // detection must say so, or a routine picked by it would run instructions that trap here.
    #[cfg(target_arch = "x86_64")]
    ensure(!std::is_x86_feature_detected!("avx512f"), || "the CPU reports usable AVX-512, which this kernel does not save".to_string())?;
    let tp = thread_pointer();
    let cell = ORDINAL.try_with(|c| c as *const Cell<u64> as u64).map_err(|e| e.to_string())?;
    #[cfg(target_arch = "x86_64")]
    ensure(tp != 0 && cell < tp && tp - cell < (16 << 20), || format!("the thread-local block is not below the thread pointer: tp {tp:#x}, a thread-local at {cell:#x}"))?;
    #[cfg(target_arch = "aarch64")]
    ensure(tp != 0 && cell >= tp && cell - tp < (16 << 20), || format!("the thread-local block is not above the thread pointer: tp {tp:#x}, a thread-local at {cell:#x}"))?;
    Ok(format!("thread-local offset {:#x}", tp.abs_diff(cell)))
}

fn check_std_runtime() -> bool {
    // Production verifies while app threads are live. resume_unwind exercises
    // the same unwinder without calling or replacing the process panic hook.
    #[cfg(feature = "selftest")]
    let hook = {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        hook
    };
    let ok = step("jit_host_std_tls_and_unwind_ok", std_tls_and_unwind);
    #[cfg(feature = "selftest")]
    std::panic::set_hook(hook);
    ok
}

/// std on this system: four threads that meet on a `Mutex` and `Condvar`, each with its own
/// thread-local block, each unwinding a panic and catching it, each dropping a thread-local at
/// its exit; a clock that advances; and the compiler's thread-local fast path, read by machine
/// code written into dual-view code memory.
fn std_tls_and_unwind() -> Result<String, String> {
    std_tls()?;
    let tp = thread_pointer();
    ORDINAL.with(|c| c.set(1000));

    let drops = Arc::new(AtomicU32::new(0));
    // (threads arrived, released)
    let gate = Arc::new((Mutex::new((0u64, false)), Condvar::new()));
    let started = Instant::now();
    let mut workers = Vec::new();
    for ordinal in 1..=WORKERS {
        let (drops, gate) = (drops.clone(), gate.clone());
        let worker = std::thread::Builder::new().name(format!("jit-worker-{ordinal}")).spawn(move || {
            ORDINAL.with(|c| c.set(ordinal));
            DROPPED_AT_EXIT.with(|d| *d.borrow_mut() = Some(CountsItsDrop(drops)));
            let (lock, arrived) = &*gate;
            let mut state = lock.lock().unwrap();
            state.0 += 1;
            arrived.notify_all();
            while !state.1 {
                state = arrived.wait(state).unwrap();
            }
            drop(state);
            let unwound = std::panic::catch_unwind(|| {
                if !cfg!(feature = "selftest") {
                    std::panic::resume_unwind(Box::new(ordinal));
                }
                let empty: Vec<u64> = Vec::new();
                empty[ordinal as usize]
            });
            let named = std::thread::current().name().map(str::to_string);
            (thread_pointer(), ORDINAL.with(|c| c.get()), unwound.is_err(), named)
        });
        workers.push(worker.map_err(|e| format!("thread {ordinal} did not start: {e}"))?);
    }
    {
        let (lock, arrived) = &*gate;
        let mut state = lock.lock().unwrap();
        while state.0 < WORKERS {
            let (next, wait) = arrived.wait_timeout(state, Duration::from_secs(10)).unwrap();
            state = next;
            if wait.timed_out() && state.0 < WORKERS {
                return Err(format!("only {} of {WORKERS} threads reached the condition variable in 10 s", state.0));
            }
        }
        state.1 = true;
        arrived.notify_all();
    }
    let mut pointers = vec![tp];
    for (i, worker) in workers.into_iter().enumerate() {
        let ordinal = i as u64 + 1;
        let joined = worker.join();
        let (worker_tp, seen, unwound, named) = match joined {
            Ok(r) => r,
            Err(_) => {
                return Err(format!("thread {ordinal} ended in a panic it did not catch"));
            }
        };
        if pointers.contains(&worker_tp) || seen != ordinal || !unwound || named.as_deref() != Some(format!("jit-worker-{ordinal}").as_str()) {
            return Err(format!("thread {ordinal}: thread pointer {worker_tp:#x} (others {pointers:x?}), its thread-local reads {seen}, caught its panic: {unwound}, name {named:?}"));
        }
        pointers.push(worker_tp);
    }
    let caught = std::panic::catch_unwind(|| -> u32 {
        if cfg!(feature = "selftest") { panic!("unwound through {} frames", 3) }
        std::panic::resume_unwind(Box::new(format!("unwound through {} frames", 3)))
    });
    let message = match caught {
        Err(payload) => panic_text(&*payload),
        Ok(_) => return Err("a panic returned normally".to_string()),
    };
    ensure(message == "unwound through 3 frames", || format!("the caught panic carries {message:?}"))?;
    ensure(ORDINAL.with(|c| c.get()) == 1000, || "another thread wrote this thread's thread-local".to_string())?;
    ensure(drops.load(Ordering::SeqCst) == WORKERS as u32, || format!("{} of {WORKERS} thread-locals were dropped when their threads ended", drops.load(Ordering::SeqCst)))?;

    let before_sleep = Instant::now();
    std::thread::sleep(Duration::from_millis(3));
    let slept = before_sleep.elapsed();
    ensure(slept >= Duration::from_millis(3) && slept < Duration::from_secs(5), || format!("a 3 ms sleep took {slept:?}"))?;
    ensure(started.elapsed() >= slept, || "the monotonic clock went backwards".to_string())?;

    let offset = tls_fast_path()?;
    #[cfg(target_arch = "x86_64")]
    return Ok(format!("{WORKERS} threads, thread-local block cell at fs:[{offset:#x}], AVX {}", if std::is_x86_feature_detected!("avx") { "on" } else { "off" }));
    #[cfg(target_arch = "aarch64")]
    return Ok(format!("{WORKERS} threads, tpidr_el0 fast path offset {offset:#x}"));
}

#[cfg(target_arch = "x86_64")]
extern "C" fn no_destructor(_block: *mut u8) {}

/// The compiler's thread-local fast path as compiled code uses it: `mov rax, fs:[offset]`,
/// written through the read-write view of fresh code memory and run at its code address. It
/// reads the sentinel on the thread that set it and nothing on another thread.
#[cfg(target_arch = "x86_64")]
fn tls_fast_path() -> Result<i32, String> {
    use relax_compiler::os::{mem, tls};
    const SENTINEL: u64 = 0x5a5a_0000;
    const CODE: usize = 64 << 10;
    const REST: usize = 64 << 10;
    let key = tls::key_create(no_destructor);
    let offset = tls::jit_offset(key, &|_| 0) as i64 as i32;
    let mut reader = vec![0x64, 0x48, 0x8b, 0x04, 0x25];
    reader.extend_from_slice(&offset.to_le_bytes());
    reader.push(0xc3);
    let rx = mem::reserve(CODE, REST);
    ensure((VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&rx), || format!("code memory at {rx:#x} is outside Relax's code window"))?;
    unsafe { mem::write_code(rx, &reader) };
    let read: extern "C" fn() -> u64 = unsafe { std::mem::transmute(rx as usize) };
    let old = tls::get(key);
    tls::set(key, SENTINEL as *mut u8);
    let here = read();
    let elsewhere = std::thread::spawn(move || read()).join();
    tls::set(key, old);
    mem::release(rx, CODE, REST);
    ensure(here == SENTINEL, || format!("the emitted reader of fs:[{offset:#x}] reads {here:#x}, not the sentinel {SENTINEL:#x}"))?;
    ensure(matches!(elsewhere, Ok(0)), || format!("another thread's block cell reads {elsewhere:?}, not its own empty one"))?;
    Ok(offset)
}

/// Dual-view W^X code memory and `tpidr_el0` check on AArch64: emits `mrs x0, tpidr_el0; ret`
/// through the read-write alias, syncs I-cache, and verifies it returns this thread's pointer.
#[cfg(target_arch = "aarch64")]
fn tls_fast_path() -> Result<i32, String> {
    use relax_compiler::os::mem;
    const CODE: usize = 64 << 10;
    const REST: usize = 64 << 10;
    // mrs x0, tpidr_el0; ret
    let reader: [u8; 8] = [0x40, 0xd0, 0x3b, 0xd5, 0xc0, 0x03, 0x5f, 0xd6];
    let rx = mem::reserve(CODE, REST);
    ensure((VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&rx), || format!("code memory at {rx:#x} is outside Relax's code window"))?;
    unsafe { mem::write_code(rx, &reader) };
    let read: extern "C" fn() -> u64 = unsafe { std::mem::transmute(rx as usize) };
    let expected = thread_pointer();
    let here = read();
    let elsewhere = std::thread::spawn(move || read()).join();
    mem::release(rx, CODE, REST);
    ensure(here == expected, || format!("emitted mrs x0, tpidr_el0 read {here:#x}, expected {expected:#x}"))?;
    ensure(matches!(elsewhere, Ok(other) if other != 0 && other != expected), || format!("another thread read tpidr_el0={elsewhere:?}, expected distinct from {expected:#x}"))?;
    Ok(0)
}

/// Relax's std sources, read back through `std::fs` from the store's bundle on the block
/// device: the tree's digest is the one this compiler was built against.
fn verify_std_from_store() -> Result<String, String> {
    fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| format!("no file type for {}: {e}", path.display()))?;
            if kind.is_dir() {
                collect(root, &path, files)?;
            } else {
                let relative = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| format!("{} is not under {}", path.display(), root.display()))?;
                let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                files.push((relative.to_string(), bytes));
            }
        }
        Ok(())
    }
    let root = Path::new("/std");
    let mut files = Vec::new();
    collect(root, root, &mut files)?;
    let (count, bytes) = (files.len(), files.iter().map(|f| f.1.len()).sum::<usize>());
    let digest = relax_compiler::std_digest::digest(files);
    ensure(digest == relax_compiler::std_source::DIGEST, || format!("the {count} files under /std have digest {digest}; this compiler was built with {}", relax_compiler::std_source::DIGEST))?;
    Ok(format!("{count} files, {} KiB, digest {}", bytes >> 10, &digest[..16]))
}

#[cfg(feature = "selftest")]
use legacy_gates::*;

#[cfg(feature = "selftest")]
mod legacy_gates {
use super::*;

pub(super) const APP_SOURCE: &str = "/apps/hello_live/src/main.rs";
const APP_OUTPUT: &str = "hello_live v1: 42";

/// The first program compiled on the device: its source comes from the store, the compiler
/// loads it with Relax's std, its `main` is compiled into dual-view code memory (the code
/// address refuses a write) and run, and its line reaches the console.
pub(super) fn compile_and_run_first_app(pal: &KernelPalTable) -> Result<String, String> {
    let source = std::fs::read_to_string(APP_SOURCE).map_err(|e| format!("cannot read {APP_SOURCE}: {e}"))?;
    ensure(source.contains("fn main"), || format!("{APP_SOURCE} has no main"))?;
    relax_compiler::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", "/std");

    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let (prog, core, krate) = relax_compiler::load_with_std(&session, APP_SOURCE, "hello_live", false).map_err(|errors| format!("{APP_SOURCE} does not load:\n{}", errors.join("\n")))?;
    let loaded = started.elapsed();
    let mut tcx = relax_compiler::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    let up = &mut *unit as *mut Unit;
    let main = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == krate && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("{APP_SOURCE} defines no main"))?;
    let entry = owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(main, vec![]));
        unit.entry(f)
    });
    ensure((VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&entry), || format!("main's entry {entry:#x} is outside Relax's code window"))?;
    ensure(write_faults(entry), || format!("a write to code address {entry:#x} went through"))?;

    let printed_before = shim::stdout_total();
    let ran = unsafe { relax_compiler::jit::call_jit(up, entry, 0) };
    let _ = std::io::stdout().flush();
    let total = started.elapsed();
    if let Err(panic) = ran {
        return Err(format!("main panicked: {}", panic.message));
    }
    let mut tail = [0u8; 1024];
    let len = shim::stdout_tail(printed_before, &mut tail);
    let printed = String::from_utf8_lossy(&tail[..len]);
    ensure(printed.lines().any(|line| line == APP_OUTPUT), || format!("main printed {printed:?}, not {APP_OUTPUT:?}"))?;
    ensure(write_faults(entry), || format!("after the run a write to code address {entry:#x} went through"))?;
    let rt_ipis = (pal.rt_core_ipi_count)();
    ensure(rt_ipis == 0, || format!("the realtime core took {rt_ipis} interrupts from other cores while the compiler ran"))?;
    Ok(format!("loaded in {} ms, compiled and run in {} ms, main at {entry:#x}", loaded.as_millis(), (total - loaded).as_millis()))
}

// ---------------------------------------------------------------------------------------------
// The UEFI boot: q35 ECAM, the RAM-disk store, the JIT, write-combining DMA
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
mod x86_uefi {
use super::*;

const ENOENT: i64 = 2;

/// The Slice 3D gate's checks, after the UEFI loader brought up the kernel, this image and the
/// store in RAM on a q35 machine under OVMF (not `makepad-kvm`).
pub(crate) fn uefi_verify_main(pal: &'static KernelPalTable) -> bool {
    let not_kvm = step("s3d_uefi_not_makepad_kvm_ok", || {
        ensure(pal.boot_flags & BOOT_FLAG_KVM == 0, || format!("boot_flags {:#x} carry BOOT_FLAG_KVM: this is no UEFI boot", pal.boot_flags))?;
        Ok(format!("boot_flags {:#x}", pal.boot_flags))
    });
    let pci_ok = step("s3d_uefi_pci_q35_ecam_ok", || uefi_pci_q35(pal));
    let store_ok = step("s3d_uefi_ramdisk_store_rw_ok", || uefi_ramdisk_store_rw(pal));
    let dma_ok = step("s3d_uefi_dma_wc_roundtrip_ok", || uefi_dma_wc_roundtrip(pal));
    let app_ok = step("s3d_uefi_jit_compile_and_run_ok", || compile_and_run_first_app(pal));
    let rt_ipis = (pal.rt_core_ipi_count)();
    if rt_ipis != 0 {
        println!("[FAIL] the realtime core took {rt_ipis} interrupts from other cores");
    }
    let passed = not_kvm && pci_ok && store_ok && dma_ok && app_ok && rt_ipis == 0;
    if passed {
        println!(
            "MAKEPADOS_SLICE3D_UEFI_PASS: boot=uefi cpus={} pci_q35=ok store=ramdisk std_digest=ok hello_live=42 dma_wc=ok rt_no_ipi=ok",
            pal.cpu_count
        );
    }
    passed
}

/// The q35 host bridge at 00:00.0 through the ECAM the kernel found in MCFG: its first dword
/// read through the configuration-space call matches the enumerated IDs, and an interrupt for a
/// function that does not exist is refused with an errno.
fn uefi_pci_q35(pal: &KernelPalTable) -> Result<String, String> {
    let count = (pal.pci_device_count)();
    ensure(count >= 1, || "no PCI function was enumerated".to_string())?;
    let mut host = None;
    for i in 0..count {
        let mut d = PciDeviceDesc::default();
        if (pal.pci_device_info)(i, &mut d) == 0 && d.addr.segment == 0 && d.addr.bus == 0 && d.addr.dev == 0 && d.addr.func == 0 {
            host = Some((i, d));
            break;
        }
    }
    let (index, d) = host.ok_or_else(|| format!("none of the {count} functions is 0000:00:00.0"))?;
    ensure(d.vendor_id == 0x8086, || format!("00:00.0 has vendor {:04x}, not the q35 host bridge's 8086", d.vendor_id))?;
    let mut id = 0u32;
    let r = (pal.pci_config_read32)(index, 0, &mut id);
    ensure(r == 0, || format!("config read of 00:00.0 offset 0 failed: {r}"))?;
    let want = (u32::from(d.device_id) << 16) | u32::from(d.vendor_id);
    ensure(id == want, || format!("config dword 0 of 00:00.0 is {id:#010x}, enumeration said {want:#010x}"))?;
    let mut handle = 0u32;
    let r = (pal.pci_enable_irq)(count, 0, &mut handle);
    ensure(r < 0, || format!("an interrupt for function {count} of {count} was granted ({r})"))?;
    Ok(format!("{count} functions, 00:00.0 = {:04x}:{:04x}, bad irq refused with {r}", d.vendor_id, d.device_id))
}

/// A key written, read back byte for byte, listed, deleted and gone, on the store in RAM.
fn uefi_ramdisk_store_rw(pal: &KernelPalTable) -> Result<String, String> {
    const KEY: &str = "/s3d/ramdisk_probe";
    let value: Vec<u8> = (0..3000u32).map(|i| (i.wrapping_mul(31) ^ (i >> 3)) as u8).collect();
    let r = (pal.store_put)(KEY.as_ptr(), KEY.len(), value.as_ptr(), value.len());
    ensure(r == 0, || format!("store_put {KEY} failed: {r}"))?;
    let mut back = vec![0u8; value.len() + 16];
    let got = (pal.store_get)(KEY.as_ptr(), KEY.len(), back.as_mut_ptr(), back.len());
    ensure(got == value.len() as i64, || format!("store_get {KEY} gave {got}, not {}", value.len()))?;
    ensure(back[..value.len()] == value[..], || format!("{KEY} read back differs from what was written"))?;
    let prefix = "/s3d/";
    let mut list = vec![0u8; 4096];
    let n = (pal.store_list)(prefix.as_ptr(), prefix.len(), list.as_mut_ptr(), list.len());
    ensure(n > 0 && n as usize <= list.len(), || format!("store_list {prefix} gave {n}"))?;
    let listed = list[..n as usize].split(|&b| b == 0).any(|k| k == KEY.as_bytes());
    ensure(listed, || format!("store_list {prefix} does not name {KEY}"))?;
    let r = (pal.store_delete)(KEY.as_ptr(), KEY.len());
    ensure(r == 0, || format!("store_delete {KEY} failed: {r}"))?;
    let gone = (pal.store_get)(KEY.as_ptr(), KEY.len(), back.as_mut_ptr(), back.len());
    ensure(gone == -ENOENT, || format!("after the delete store_get {KEY} gave {gone}, not {}", -ENOENT))?;
    let rt_ipis = (pal.rt_core_ipi_count)();
    ensure(rt_ipis == 0, || format!("the realtime core took {rt_ipis} interrupts from other cores during the store I/O"))?;
    Ok(format!("{} bytes put, got, listed, deleted", value.len()))
}

/// A write-combining DMA page: zeroed when handed out, holds a pattern written through its
/// mapping, and goes back.
fn uefi_dma_wc_roundtrip(pal: &KernelPalTable) -> Result<String, String> {
    const LEN: usize = 4096;
    let (mut va, mut dma) = (0u64, 0u64);
    let r = (pal.dma_alloc)(LEN, DMA_FLAG_CACHE_WC, &mut va, &mut dma);
    ensure(r == 0 && va != 0, || format!("dma_alloc(4096, WC) failed: {r}"))?;
    let check = || -> Result<(), String> {
        ensure(dma % LEN as u64 == 0, || format!("the DMA address {dma:#x} is not page aligned"))?;
        let words = va as *mut u64;
        for i in 0..LEN / 8 {
            let v = unsafe { core::ptr::read_volatile(words.add(i)) };
            ensure(v == 0, || format!("word {i} of a fresh WC buffer is {v:#x}, not zero"))?;
        }
        for i in 0..LEN / 8 {
            unsafe { core::ptr::write_volatile(words.add(i), 0x5A5A_0000_0000_0000 | i as u64) };
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        for i in 0..LEN / 8 {
            let v = unsafe { core::ptr::read_volatile(words.add(i)) };
            ensure(v == 0x5A5A_0000_0000_0000 | i as u64, || format!("word {i} of the WC buffer read back {v:#x}"))?;
        }
        Ok(())
    };
    let checked = check();
    let freed = (pal.dma_free)(va);
    checked?;
    ensure(freed == 0, || format!("dma_free {va:#x} failed: {freed}"))?;
    Ok(format!("4 KiB at dma {dma:#x}, zeroed, written and read back"))
}
}

#[cfg(target_arch = "x86_64")]
pub(super) use x86_uefi::uefi_verify_main;

// ---------------------------------------------------------------------------------------------
// The services: three domains, a live patch, a kernel hot-swap
// ---------------------------------------------------------------------------------------------

/// The colour `counter_srv` paints the top 32 rows of the screen with.
const STRIP_RGB: u32 = 0x0022_CC88;
/// Where the first boot leaves the time its live patch took, for the boot after the hot-swap.
const PATCH_MS_KEY: &str = "/s1c/last_patch_ms";
const HELLO_V1_LINE: &str = "hello_live v1: 42";
const HELLO_V2_LINE: &str = "hello_live v2: 99";

pub(super) fn services_main(pal: &'static KernelPalTable) -> bool {
    // First: a channel wakes its sleeping end through the table this sets.
    if let Err(why) = ipc::init(pal) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    let cap_ok = step("fs_store_domain_fs_cap_blocks_outside_and_traversal", fs_cap_blocks_outside_and_traversal);
    let sink_ok = step("fs_store_console_sink_inheritance", console_sink_inheritance);
    let ring_ok = step("ipc_spsc_ring_wrap_and_order", move || spsc_ring_wrap_and_order(pal));
    if !(cap_ok && sink_ok && ring_ok) {
        return false;
    }
    if pal.boot_epoch == 0 {
        first_boot(pal)
    } else {
        boot_after_hot_swap(pal)
    }
}

/// The realtime core took no interrupt from another core, whatever the others did so far.
fn rt_core_untouched(pal: &KernelPalTable, during: &str) -> Result<String, String> {
    let rt_ipis = (pal.rt_core_ipi_count)();
    ensure(rt_ipis == 0, || format!("the realtime core took {rt_ipis} interrupts from other cores {during}"))?;
    Ok(format!("0 interrupts {during}"))
}

/// What reached standard output since `since` (the newest kilobytes of it).
fn printed_since(since: u64) -> String {
    let _ = std::io::stdout().flush();
    let mut tail = vec![0u8; 8192];
    let len = shim::stdout_tail(since, &mut tail);
    String::from_utf8_lossy(&tail[..len]).into_owned()
}

/// The pixel at (16, 16), inside the strip `counter_srv` paints, as 0x00RRGGBB.
fn strip_pixel(pal: &KernelPalTable) -> Option<u32> {
    use makepad_os_core::abi::PixelFormat;
    let fb = &pal.fb;
    if fb.present != 1 || fb.bpp != 32 || pal.fb_va == 0 || fb.width <= 16 || fb.height <= 16 {
        return None;
    }
    let raw = unsafe { (pal.fb_va as *const u32).add(16 * fb.stride_pixels as usize + 16).read_volatile() };
    let (lo, mid, hi) = (raw & 0xff, (raw >> 8) & 0xff, (raw >> 16) & 0xff);
    match PixelFormat::from_u32(fb.format) {
        PixelFormat::Rgbx8888 => Some(lo << 16 | mid << 8 | hi),
        PixelFormat::Bgrx8888 => Some(hi << 16 | mid << 8 | lo),
        PixelFormat::Unknown => None,
    }
}

/// Builds the one unit and starts domains 1 and 2 on it; waits until `hello_live` has taken
/// three ticks and renders `value`, its line is on the console and the strip is on the screen.
fn start_services(pal: &KernelPalTable, value: u64, line: &str) -> Result<(domains::DomainRuntime, domains::ServiceDomains, String), String> {
    let printed_before = shim::stdout_total();
    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let mut runtime = domains::build_shared_unit(&session)?;
    let loaded = started.elapsed();
    let services = match domains::spawn_service_domains(&mut runtime) {
        Ok(services) => services,
        Err(why) => {
            std::mem::forget(runtime); // a thread that did start may be in its code
            return Err(why);
        }
    };
    let checked = (|| -> Result<u64, String> {
        let report = ipc::wait_hello_report(20_000, |tick, rendered| tick >= 3 && rendered == value);
        let (tick, _) = report.map_err(|(tick, rendered)| format!("hello_live did not report {value} for three ticks in 20 s: last report tick {tick}, value {rendered}; both services alive: {}", services.alive()))?;
        let printed = printed_since(printed_before);
        ensure(printed.lines().any(|l| l == line), || format!("hello_live reported {value} and the console has no line {line:?}: {printed:?}"))?;
        let pixel = strip_pixel(pal);
        ensure(pixel == Some(STRIP_RGB), || format!("the screen's pixel (16, 16) is {pixel:x?}, not the strip's {STRIP_RGB:#08x}"))?;
        Ok(tick)
    })();
    let tick = match checked {
        Ok(tick) => tick,
        Err(why) => {
            // The unit stays for good: the image ends with this failure, and nothing may
            // look for a unit that is gone on the way there.
            let stopped = services.stop();
            std::mem::forget(runtime);
            return Err(format!("{why}; at the services' stop: {stopped:?}"));
        }
    };
    let detail = format!(
        "1 unit, crates {}/{}/{}/{}, loaded in {} ms, v={value} at tick {tick} after {} ms, {} ticks sent, strip painted",
        runtime.krate_host_api,
        runtime.krate_counter,
        runtime.krate_hello,
        runtime.krate_hostile,
        loaded.as_millis(),
        started.elapsed().as_millis(),
        ipc::TICKS_PUSHED.load(Ordering::Relaxed)
    );
    Ok((runtime, services, detail))
}

/// The first boot: the three domains, the hostile domain's suite, a source patch from the
/// network applied live; then it waits for the kernel to be hot-swapped under it.
fn first_boot(pal: &'static KernelPalTable) -> bool {
    let mut running = None;
    let services_ok = step("s1c_multi_domain_ipc_and_gop_ok", std::panic::AssertUnwindSafe(|| {
        let (runtime, services, detail) = start_services(pal, 42, HELLO_V1_LINE)?;
        running = Some((runtime, services));
        Ok(detail)
    }));
    let Some((mut runtime, services)) = running else { return false };
    let up = runtime.unit_ptr();
    let mut passed = services_ok;

    let mut sfi = None;
    passed = passed
        && step("s1c_sfi_hostile_probe_all_4_ok", std::panic::AssertUnwindSafe(|| {
            let crash_entry = runtime.entry_of(runtime.krate_hostile, "recurse_native")?;
            let report = domains::run_hostile_probe_suite(pal, up, crash_entry)?;
            ensure(report.unsafe_rejected && report.fs_cap_eacces_ok && report.guard_pf_caught && report.fuel_consumed > 0, || "a probe passed without its evidence".to_string())?;
            let detail = format!("unsafe refused, std::fs refused, folder limit EACCES, fuel ended a loop after {} units, shadow stack and guard page caught", report.fuel_consumed);
            sfi = Some(report);
            Ok(detail)
        }));
    passed = passed
        && step("s1c_sfi_arena_reclaim_and_20_cycle_leak_ok", || {
            let report = sfi.as_ref().ok_or_else(|| "the hostile domain's suite did not finish".to_string())?;
            ensure(report.sfi_arena_reclaimed_frames >= 900 && report.cycle20_frame_delta.abs() <= 16, || format!("{} arena frames came back, 20 crash cycles moved the free frames by {}", report.sfi_arena_reclaimed_frames, report.cycle20_frame_delta))?;
            Ok(format!("the unload of a 4 MiB arena gave back {} frames; 20 crash cycles moved the free frames by {}", report.sfi_arena_reclaimed_frames, report.cycle20_frame_delta))
        });
    passed = passed && step("s1c_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "while three domains ran, one of them crashing 22 times"));

    let mut patch_us = 0u32;
    if passed {
        // The image is the patch consumer from here on: a patch sent now is queued.
        let init_seq = (pal.ota_patch_wait)(0, 0);
        println!("[s1c] epoch 0 ready for udp patch");
        let _ = std::io::stdout().flush();
        passed = step("s1c_udp_live_patch_under_50ms_ok", std::panic::AssertUnwindSafe(|| {
            let printed_before = shim::stdout_total();
            let stats = patch_srv::wait_and_apply_one_patch(pal, up, init_seq, 15_000_000_000)?;
            ensure(stats.path == domains::HELLO_ROOT, || format!("the patch names {}, not {}", stats.path, domains::HELLO_ROOT))?;
            ensure(stats.file >= runtime.hello_file_idx, || format!("the patch edited file {} of the program, hello_live was loaded as file {}", stats.file, runtime.hello_file_idx))?;
            ensure(stats.patch_us < 50_000, || format!("the patch took {} us, the limit is 50000", stats.patch_us))?;
            let report = ipc::wait_hello_report(2000, |_, rendered| rendered == 99);
            let (tick, _) = report.map_err(|(tick, rendered)| format!("2 s after the patch hello_live still renders {rendered} (tick {tick})"))?;
            let printed = printed_since(printed_before);
            ensure(printed.lines().any(|l| l == HELLO_V2_LINE), || format!("hello_live reported 99 and the console has no line {HELLO_V2_LINE:?}: {printed:?}"))?;
            ensure(services.alive(), || "a service domain ended during the patch".to_string())?;
            let stored = std::fs::read_to_string(domains::HELLO_ROOT).map_err(|e| format!("{} cannot be read back: {e}", domains::HELLO_ROOT))?;
            ensure(is_hello_v2(&stored), || format!("the store's {} is not the patched text", domains::HELLO_ROOT))?;
            patch_us = stats.patch_us;
            Ok(format!("patch {} of {} written to the store and installed in {} us; hello_live renders 99 from tick {tick}", stats.seq, stats.path, stats.patch_us))
        }));
    }
    passed = passed && step("s1c_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "through the live patch"));
    if !passed {
        let _ = services.stop();
        std::mem::forget(runtime);
        return false;
    }
    let patch_ms = patch_us / 1000;
    println!("[s1c] epoch 0 patched ok (patch_us={patch_us}, patch_ms={patch_ms}, hello_live=99, rt_ipis=0)");
    // Written only now, after every step of this boot passed: the next boot's verdict rests
    // on this key being there.
    let value = format!("{patch_ms}\n");
    let put = (pal.store_put)(PATCH_MS_KEY.as_ptr(), PATCH_MS_KEY.len(), value.as_ptr(), value.len());
    if put < 0 {
        println!("[FAIL] {PATCH_MS_KEY} cannot be written to the store: error {}", -put);
        let _ = services.stop();
        std::mem::forget(runtime);
        return false;
    }
    println!("[s1c] epoch 0 ready for kexec");
    let _ = std::io::stdout().flush();
    // The services run on; the kernel's responder swaps the kernel under all of it. A boot
    // nobody hot-swaps ends at its harness's timeout, which is a failure there.
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Whether `source` is `hello_live` as the test's patch leaves it.
fn is_hello_v2(source: &str) -> bool {
    source.contains("fn render_value() -> u64 { 99 }") && !source.contains("fn render_value() -> u64 { 42 }")
}

/// The boot after the kernel was hot-swapped: the patched source is what the store holds, a
/// fresh unit compiled from it renders 99, and the first boot's verdict is carried over.
fn boot_after_hot_swap(pal: &'static KernelPalTable) -> bool {
    let mut patch_ms = None;
    let mut passed = step("s1c_kexec_warm_boot_v2_persists_ok", std::panic::AssertUnwindSafe(|| {
        let stored = std::fs::read_to_string(domains::HELLO_ROOT).map_err(|e| format!("cannot read {}: {e}", domains::HELLO_ROOT))?;
        ensure(is_hello_v2(&stored), || format!("after the hot-swap the store's {} is not the patched text", domains::HELLO_ROOT))?;
        let text = std::fs::read_to_string(PATCH_MS_KEY).map_err(|e| format!("the first boot left no {PATCH_MS_KEY}: {e}"))?;
        let ms: u32 = text.trim().parse().map_err(|_| format!("{PATCH_MS_KEY} holds {text:?}, not a number"))?;
        ensure(ms < 50, || format!("the first boot's patch took {ms} ms, the limit is 50"))?;
        let (runtime, services, detail) = start_services(pal, 99, HELLO_V2_LINE)?;
        let stopped = services.stop();
        std::mem::forget(runtime); // the image ends right after: nothing is torn down for it
        stopped?;
        patch_ms = Some(ms);
        Ok(format!("boot epoch {}, patched source compiled from the store: {detail}", pal.boot_epoch))
    }));
    passed = passed && step("s1c_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "in the boot after the hot-swap"));
    match patch_ms {
        Some(patch_ms) if passed => {
            println!("MAKEPADOS_SLICE1C_PASS: domains=3 sfi=ok patch_ms={patch_ms} rt_no_ipi=ok");
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 2A..4B: x86-64 network, window manager, GPU compositor, and multi-VAS gates
// ---------------------------------------------------------------------------------------------
#[cfg(target_arch = "x86_64")]
mod x86_desktop {
use super::*;

/// What the test program's functions write their account into: byte 0 the verdict (`+` passed,
/// `-` failed), then text, NUL-terminated.
const TEST_OUT: usize = 512;
/// The stack a test function's thread gets: the TLS handshake's arithmetic runs on it.
const TEST_STACK: usize = 4 << 20;

/// Runs the test program's `name` (`fn(&mut [u8; 512]) -> u64`) on a thread of its own in the
/// test domain `base`. `Ok`: it wrote the verdict `+`; the text is its account either way. The
/// verdict travels in the buffer: what `call_jit_in` hands back is not the function's result.
fn run_s2a_fn(rt: &mut domains::NetRuntime, base: u64, name: &str) -> Result<String, String> {
    let entry = rt.entry_of(rt.krate_test, name)?;
    let up = domains::UnitPtr(rt.unit_ptr());
    let (ran, text) = domains::on_thread(&format!("s2a-{name}"), TEST_STACK, None, move || {
        let up = up;
        let mut out = Box::new([0u8; TEST_OUT]);
        let ran = unsafe { relax_compiler::jit::call_jit_in(up.0, base, entry, out.as_mut_ptr() as u64) };
        let verdict = out[0];
        let len = out[1..].iter().position(|&b| b == 0).unwrap_or(TEST_OUT - 1);
        (ran.map(|_| verdict).map_err(|panic| format!("{} ({})", panic.message, panic.kind)), String::from_utf8_lossy(&out[1..1 + len]).into_owned())
    })?;
    match ran {
        Ok(b'+') => Ok(text),
        Ok(b'-') => Err(format!("{name}: {text}")),
        Ok(_) => Err(format!("{name} returned without writing its verdict; it said {text:?}")),
        Err(panic) => Err(format!("{name} panicked: {panic}; it said {text:?}")),
    }
}

/// The network domain's boot: the leak check first, on a quiet machine; then the stack's domain,
/// std's sockets over it, TLS against OpenSSL on the host, a live patch of the stack, and the
/// realtime core untouched through all of it.
    pub(crate) fn net_main(pal: &'static KernelPalTable) -> bool {
    if let Err(why) = ipc::init(pal).and_then(|()| net_bridge::init(pal)) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let mut rt = match domains::build_net_unit(&session) {
        Ok(rt) => rt,
        Err(why) => {
            println!("[FAIL] the network programs do not load: {why}");
            return false;
        }
    };
    println!("[s2a] makepad_net and s2a_test loaded in {} ms", started.elapsed().as_millis());
    let up = rt.unit_ptr();

    // Twenty lives of a crashing domain, nothing else running: the free frames end where they
    // started, page tables included.
    let mut pt_leak = None;
    // The steps after this one do not need it: they run whatever it found, and the verdict
    // needs all of them.
    let leak_ok = step("s2a_pt_reclaim_20_cycle_zero_leak_ok", std::panic::AssertUnwindSafe(|| {
        let crash_entry = rt.entry_of(rt.krate_test, "recurse_native")?;
        // The warm-up: what is kept for reuse (a thread's stack, the code) is there now.
        for ordinal in 0..2 {
            domains::crash_cycle(up, crash_entry, ordinal)?;
        }
        let base_free = (pal.free_frames)();
        // After each cycle: the free frames against the count before the first, and where the
        // crash's stack ended (a step that follows the stacks' addresses is the address space's).
        let mut series = String::new();
        for ordinal in 2..22 {
            let (_, _, fault_addr) = domains::crash_cycle(up, crash_entry, ordinal)?;
            series.push_str(&format!(" {}@{fault_addr:#x}", (pal.free_frames)() as i64 - base_free as i64));
        }
        let end_free = (pal.free_frames)();
        let delta = end_free as i64 - base_free as i64;
        ensure(delta == 0, || format!("20 crash cycles moved the free frame count by {delta} ({base_free} before, {end_free} after); after each cycle:{series}"))?;
        pt_leak = Some(delta);
        Ok(format!("20 crash cycles: free frames {base_free} -> {end_free}, cycle20_frame_delta=0"))
    }));

    // The stack's domain: its `main` hands over the socket table and then drives the device.
    let mut net_thread = None;
    let mut passed = step("s2a_net_domain_registers_socket_ops", std::panic::AssertUnwindSafe(|| {
            let entry = rt.entry_of(rt.krate_net, "main")?;
            let base = relax_compiler::domain::create(&rt.unit);
            ensure(base != 0, || "no static block for the network domain".to_string())?;
            net_thread = Some(domains::spawn_domain("domain-net-makepad_net", "/apps/makepad_net", up, base, entry)?);
            let waited = Instant::now();
            ensure(net_bridge::wait_registered(60_000), || "the network domain did not hand over its socket table in 60 s".to_string())?;
            Ok(format!("socket table registered {} ms after the domain started", waited.elapsed().as_millis()))
        }));
    let test_base = relax_compiler::domain::create(&rt.unit);
    passed = passed && test_base != 0;

    passed = passed
        && step("s2a_std_tcp_loopback_and_fwd_ok", std::panic::AssertUnwindSafe(|| {
            let loopback = run_s2a_fn(&mut rt, test_base, "tcp_loopback")?;
            let out = run_s2a_fn(&mut rt, test_base, "tcp_connect_out")?;
            let echo = run_s2a_fn(&mut rt, test_base, "tcp_echo_server")?;
            Ok(format!("{loopback}; {out}; {echo}"))
        }));
    passed = passed
        && step("s2a_tls13_server_and_client_openssl_ok", std::panic::AssertUnwindSafe(|| {
            let server = run_s2a_fn(&mut rt, test_base, "tls_server")?;
            let client = run_s2a_fn(&mut rt, test_base, "tls_client")?;
            Ok(format!("{server}; {client}"))
        }));
    passed = passed && step("s2a_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "while the network domain served TCP and TLS"));

    let mut patch_us = None;
    if passed {
        passed = step("s2a_live_patch_makepad_net_under_50ms_ok", std::panic::AssertUnwindSafe(|| {
            let before = run_s2a_fn(&mut rt, test_base, "banner")?;
            ensure(before == "makepad-net v1", || format!("before the patch the banner reads {before:?}"))?;
            // The patch service sleeps on the patch queue on a thread of its own, while every
            // domain keeps running.
            let init_seq = (pal.ota_patch_wait)(0, 0);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let unit = domains::UnitPtr(up);
            std::thread::Builder::new()
                .name("patch_srv".to_string())
                .spawn(move || {
                    let unit = unit;
                    let _ = done_tx.send(patch_srv::wait_and_apply_one_patch(pal, unit.0, init_seq, -1));
                })
                .map_err(|e| format!("the patch service's thread did not start: {e}"))?;
            println!("[s2a] ready for udp patch");
            let _ = std::io::stdout().flush();
            let stats = done_rx.recv_timeout(Duration::from_secs(120)).map_err(|_| "no source patch was applied in 120 s".to_string())??;
            ensure(stats.path == domains::NET_TCP_PATH, || format!("the patch names {}, not {}", stats.path, domains::NET_TCP_PATH))?;
            ensure(stats.patch_us < 50_000, || format!("the patch took {} us, the limit is 50000", stats.patch_us))?;
            let after = run_s2a_fn(&mut rt, test_base, "banner")?;
            ensure(after == "makepad-net v2", || format!("after the patch the banner reads {after:?}"))?;
            ensure(net_thread.as_ref().is_some_and(|t| !t.is_finished()), || "the network domain ended during the patch".to_string())?;
            let stored = std::fs::read_to_string(domains::NET_TCP_PATH).map_err(|e| format!("{} cannot be read back: {e}", domains::NET_TCP_PATH))?;
            ensure(stored.contains("\"makepad-net v2\""), || format!("the store's {} is not the patched text", domains::NET_TCP_PATH))?;
            println!("[s2a] patched ok (patch_us={}, patch_ms={}, banner=v2)", stats.patch_us, stats.patch_us / 1000);
            let _ = std::io::stdout().flush();
            // The host reads the new banner over the network and pings Ring 2, then says so.
            let host = run_s2a_fn(&mut rt, test_base, "wait_host_done")?;
            patch_us = Some(stats.patch_us);
            Ok(format!("patch {} of {} installed in {} us; the banner reads v2 over loopback; {host}", stats.seq, stats.path, stats.patch_us))
        }));
    }
    passed = passed && step("s2a_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "through the live patch of the network stack"));
    match (pt_leak, patch_us) {
        (Some(pt_leak), Some(patch_us)) if passed && leak_ok => {
            println!("MAKEPADOS_SLICE2A_PASS: pt_leak={pt_leak} tcp=ok tls13=ok tls12_compat=ok patch_ms={} rt_no_ipi=ok", patch_us / 1000);
            let _ = std::io::stdout().flush();
            // The network domain and the unit stay: the image ends here, and a socket call
            // may still be on its way.
            std::mem::forget(rt);
            true
        }
        _ => {
            std::mem::forget(rt);
            false
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 2B: the window manager
// ---------------------------------------------------------------------------------------------

// What the checks expect of the window manager's frame on the 640x480 screen: the values of
// `os/wm/src/compositor.rs` and of the demo apps.
const LIVE_V1_RGB: u32 = 0x0022_CC88;
pub(super) const LIVE_V2_RGB: u32 = 0x00E0_5522;
/// Inside demo_live's content (left tile), below its header: plain `fill_color()`.
pub(super) const LIVE_PROBE: (u32, u32) = (80, 120);
/// The right tile's left border: the focused colour once demo_input has the focus.
const RIGHT_BORDER_PROBE: (u32, u32) = (320, 300);
/// demo_input's focus ring, just inside its content's left edge.
const INPUT_RING_PROBE: (u32, u32) = (323, 300);
/// demo_input's background (content-local (100, 300), below its text).
const INPUT_BG_PROBE: (u32, u32) = (422, 344);
/// The status bar, right of its text.
const TOP_BAR_PROBE: (u32, u32) = (630, 20);
const WM_BORDER_FOCUSED: u32 = 0x0033_99FF;
const WM_TOP_BAR_BG: u32 = 0x0010_1418;
const INPUT_BG: u32 = 0x0020_2830;
const INPUT_RING_FOCUSED: u32 = 0x00FF_CC00;
/// A window's content in a tile of two on 640x480: (320 - 2 * 2) x (456 - 20 - 2).
const TWO_TILE_CONTENT: (u32, u32) = (316, 434);
const DEMO_INPUT_LINE: &str = "[demo_input] focused=true click=(160,216) text=\"HI!\"";

/// Waits, frame by frame, until `done()` holds, for up to `timeout_ms`; returns the
/// milliseconds it took. Each frame the window manager presents wakes the check (and 200 ms at
/// the latest do).
pub(super) fn wait_until_frame(timeout_ms: u64, what: &str, done: impl Fn() -> bool) -> Result<u64, String> {
    let started = Instant::now();
    loop {
        let seq = wm_bridge::frame_seq();
        if done() {
            return Ok(started.elapsed().as_millis() as u64);
        }
        let spent = started.elapsed().as_millis() as u64;
        if spent >= timeout_ms {
            return Err(format!("{what} did not happen in {timeout_ms} ms"));
        }
        wm_bridge::wait_frame_after(seq, (timeout_ms - spent).min(200));
    }
}

/// The window manager's domain and the apps' while they run.
pub(super) struct WmDomains {
    pub(super) threads: Vec<(&'static str, u64, std::thread::JoinHandle<Result<(), String>>)>,
}

impl WmDomains {
    fn spawn(&mut self, rt: &mut domains::WmRuntime, name: &'static str, folder: &'static str, krate: u32) -> Result<(), String> {
        let entry = rt.entry_of(krate, "main")?;
        let base = relax_compiler::domain::create(&rt.unit);
        ensure(base != 0, || format!("no static block for {name}"))?;
        let up = rt.unit_ptr();
        let thread = domains::spawn_domain(&format!("domain-{name}"), folder, up, base, entry)?;
        self.threads.push((name, base, thread));
        Ok(())
    }

    fn spawn_gpu(&mut self, rt: &mut domains::GpuWmRuntime, name: &'static str, folder: &'static str, krate: u32) -> Result<(), String> {
        let entry = rt.entry_of(krate, "main")?;
        let base = relax_compiler::domain::create(&rt.unit);
        ensure(base != 0, || format!("no static block for {name}"))?;
        let up = rt.unit_ptr();
        let thread = domains::spawn_domain(&format!("domain-{name}"), folder, up, base, entry)?;
        self.threads.push((name, base, thread));
        Ok(())
    }

    fn spawn_iso(&mut self, rt: &mut domains::GpuIsoRuntime, name: &'static str, folder: &'static str, krate: u32) -> Result<(), String> {
        let entry = rt.entry_of(krate, "main")?;
        let base = relax_compiler::domain::create(&rt.unit);
        ensure(base != 0, || format!("no static block for {name}"))?;
        let up = rt.unit_ptr();
        let thread = domains::spawn_domain(&format!("domain-{name}"), folder, up, base, entry)?;
        self.threads.push((name, base, thread));
        Ok(())
    }

    pub(super) fn alive(&self) -> bool {
        self.threads.iter().all(|t| !t.2.is_finished())
    }

    /// Asks every program to return, wakes every wait and joins the threads.
    pub(super) fn stop(self) -> Result<(), String> {
        ipc::stop_domains();
        wm_bridge::wake_all();
        let mut ended = Vec::new();
        for (name, base, thread) in self.threads {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(why)) => ended.push(format!("{name} crashed: {why}")),
                Err(p) => ended.push(format!("{name}'s thread panicked: {}", panic_text(&*p))),
            }
            wm_bridge::destroy_domain_surfaces(base);
            nv_bridge::reclaim_domain_gpu(base);
            relax_compiler::domain::destroy(base);
        }
        if ended.is_empty() {
            Ok(())
        } else {
            Err(ended.join("; "))
        }
    }
}

/// Both apps' surfaces are back at their size in a tile of two, both drew at that size, and the
/// window manager presented a frame after that.
pub(super) fn wm_settled_two_tiles(timeout_ms: u64) -> Result<u64, String> {
    let settled = || {
        let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
        let n = wm_bridge::snapshot_surfaces(&mut infos);
        n == 2 && infos[..n].iter().all(|s| (s.width, s.height) == TWO_TILE_CONTENT && s.fresh)
    };
    let ms = wait_until_frame(timeout_ms, "the two apps settling back into two tiles", settled)?;
    let seq = wm_bridge::frame_seq();
    let next = wm_bridge::wait_frame_after(seq, 2000);
    ensure(next != seq, || "no frame came after the apps settled".to_string())?;
    Ok(ms)
}

/// Resolution-independent version of `wm_settled_two_tiles` for real bare-metal monitors:
/// waits until both tiles have non-zero committed surfaces and the compositor presents a frame.
pub(super) fn wm_settled_any_two_tiles(timeout_ms: u64) -> Result<u64, String> {
    let settled = || {
        let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
        let n = wm_bridge::snapshot_surfaces(&mut infos);
        n == 2 && infos[..n].iter().all(|s| s.width > 0 && s.height > 0 && s.fresh)
    };
    let ms = wait_until_frame(timeout_ms, "the two desktop tiles", settled)?;
    let seq = wm_bridge::frame_seq();
    let next = wm_bridge::wait_frame_after(seq, 2000);
    ensure(next != seq, || "no frame came after the desktop settled".to_string())?;
    Ok(ms)
}

/// Waits until the machine is quiet for a second (the free frames and the compiler's counts of
/// compiled functions and tier installs unchanged over four reads 250 ms apart), for up to
/// `timeout_ms`; says how it went (what moved, and how long it took).
fn wait_quiet(pal: &KernelPalTable, timeout_ms: u64) -> String {
    let read = || ((pal.free_frames)(), relax_compiler::jit::COMPILED_FNS.load(Ordering::Relaxed), relax_compiler::jit::TIER1_INSTALLS.load(Ordering::Relaxed));
    let started = Instant::now();
    let first = read();
    let mut last = first;
    let mut same = 0;
    while same < 4 && (started.elapsed().as_millis() as u64) < timeout_ms {
        std::thread::sleep(Duration::from_millis(250));
        let now = read();
        same = if now == last { same + 1 } else { 0 };
        last = now;
    }
    format!(
        "{} in {} ms (free {} -> {}, compiled {} -> {}, tier installs {} -> {})",
        if same >= 4 { "quiet" } else { "still moving" },
        started.elapsed().as_millis(),
        first.0,
        last.0,
        first.1,
        last.1,
        first.2,
        last.2
    )
}

/// The window manager's boot: two apps tiled on the screen; a click and keys from the
/// virtio-input device reach the app under the pointer; a crashing app's window goes and the
/// free memory ends where it began; an app patched live shows its new colour; the realtime core
/// untouched through all of it.
pub(crate) fn wm_main(pal: &'static KernelPalTable) -> bool {
    if let Err(why) = ipc::init(pal).and_then(|()| wm_bridge::init(pal)) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    let mpsc_ok = step("ipc_mpsc_multi_producer_order", move || mpsc_multi_producer_order(pal));
    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let mut rt = match domains::build_wm_unit(&session) {
        Ok(rt) => rt,
        Err(why) => {
            println!("[FAIL] the window manager's programs do not load: {why}");
            return false;
        }
    };
    println!(
        "[s2b] host_api, makepad_wm, demo_live, demo_input and demo_crash loaded in {} ms (crates {}/{}/{}/{}/{})",
        started.elapsed().as_millis(),
        rt.krate_host_api,
        rt.krate_wm,
        rt.krate_live,
        rt.krate_input,
        rt.krate_crash
    );
    let up = rt.unit_ptr();
    ipc::reset();
    let mut running = WmDomains { threads: Vec::new() };

    let mut passed = mpsc_ok
        && step("s2b_wm_multi_window_gop_ok", std::panic::AssertUnwindSafe(|| {
            let (krate_wm, krate_live, krate_input) = (rt.krate_wm, rt.krate_live, rt.krate_input);
            running.spawn(&mut rt, "makepad_wm", "/apps/makepad_wm", krate_wm)?;
            // demo_live first: it is the left tile, and the window that has the focus at first.
            running.spawn(&mut rt, "demo_live", "/apps/demo_live", krate_live)?;
            wait_until_frame(20_000, "demo_live's surface", || wm_bridge::surface_count() >= 1)?;
            running.spawn(&mut rt, "demo_input", "/apps/demo_input", krate_input)?;
            let pixel = |at: (u32, u32)| wm_bridge::composited_pixel(at.0, at.1);
            let ms = wait_until_frame(20_000, "the top bar and both tiles on the screen", || {
                wm_bridge::surface_count() == 2 && pixel(LIVE_PROBE) == Some(LIVE_V1_RGB) && pixel(INPUT_BG_PROBE) == Some(INPUT_BG) && pixel(TOP_BAR_PROBE) == Some(WM_TOP_BAR_BG)
            })
            .map_err(|why| format!("{why}: live {:x?}, input {:x?}, top bar {:x?}, {} surfaces", pixel(LIVE_PROBE), pixel(INPUT_BG_PROBE), pixel(TOP_BAR_PROBE), wm_bridge::surface_count()))?;
            let gop = wm_bridge::gop_pixel(LIVE_PROBE.0, LIVE_PROBE.1);
            ensure(gop == Some(LIVE_V1_RGB), || format!("the screen's pixel {LIVE_PROBE:?} is {gop:x?}, the composited frame's {LIVE_V1_RGB:#08x}"))?;
            ensure(running.alive(), || "a domain ended".to_string())?;
            let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
            let n = wm_bridge::snapshot_surfaces(&mut infos);
            ensure(n == 2 && infos[0].owner != infos[1].owner && infos[0].owner != 0, || format!("the {n} surfaces are not one per app domain"))?;
            let titles: Vec<String> = infos[..n].iter().map(|s| format!("{} {}x{} at commit {}", s.title(), s.width, s.height, s.generation)).collect();
            Ok(format!("1 unit, makepad_wm + {} windows ({}) composed {} ms after the apps started, frame {}", n, titles.join(", "), ms, wm_bridge::frame_seq()))
        }));
    passed = passed && step("s2b_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "while the window manager composed two windows"));

    // Input from the host: a click on demo_input's content and "HI!".
    passed = passed && {
        let printed_before = shim::stdout_total();
        println!("[s2b] ready for input");
        let _ = std::io::stdout().flush();
        step("s2b_virtio_input_click_and_type_ok", std::panic::AssertUnwindSafe(|| {
            let ms = wait_until_frame(60_000, "demo_input's line for the click and the keys", || printed_since(printed_before).contains(DEMO_INPUT_LINE))?;
            let printed = printed_since(printed_before);
            ensure(printed.contains("[makepad-wm] virtio-input: events arriving"), || "the window manager's input pump saw no event of the device".to_string())?;
            let pixel = |at: (u32, u32)| wm_bridge::composited_pixel(at.0, at.1);
            wait_until_frame(2000, "demo_input's window drawn focused", || pixel(RIGHT_BORDER_PROBE) == Some(WM_BORDER_FOCUSED) && pixel(INPUT_RING_PROBE) == Some(INPUT_RING_FOCUSED))
                .map_err(|why| format!("{why}: border {:x?}, ring {:x?}", pixel(RIGHT_BORDER_PROBE), pixel(INPUT_RING_PROBE)))?;
            Ok(format!("virtio-input (GSI 7) events through the input pump: demo_input focused, clicked at (160,216), typed \"HI!\" {ms} ms after the image was ready"))
        }))
    };

    // A third window whose program crashes: one warm-up life, then the measured one.
    let mut crash_reclaim = None;
    passed = passed
        && step("s2b_app_crash_wm_survives_ok", std::panic::AssertUnwindSafe(|| {
            let crash_entry = rt.entry_of(rt.krate_crash, "main")?;
            // The warm-up: the crash's code compiled, a thread's stack kept for reuse, the small
            // blocks the window manager and the apps reuse taken; and the compiler's background
            // tiering of the hot loops (composition, painting) done, so the count below is
            // this cycle's alone.
            // The warm-up settles what the kernel and the allocators keep and grow once (a
            // thread's stack, a cache's next page): crash cycles until two in a row give every
            // frame back (at least 2, at most 12).
            let mut warm = String::new();
            let mut ordinal = 0;
            let mut zeros = 0;
            while ordinal < 12 && (ordinal < 2 || zeros < 2) {
                let before = (pal.free_frames)();
                let (kind, _, fault, destroyed, account) = domains::wm_crash_cycle(up, crash_entry, ordinal)?;
                ensure(fault != 0 && destroyed == 1, || format!("warm-up crash {ordinal} ended as `{kind}` at {fault:#x} with {destroyed} surfaces open"))?;
                wm_settled_two_tiles(20_000)?;
                let quiet = wait_quiet(pal, 15_000);
                let moved = (pal.free_frames)() as i64 - before as i64;
                zeros = if moved == 0 { zeros + 1 } else { 0 };
                warm.push_str(&format!(" warm-up {ordinal}: delta {moved} ({account}; {quiet});"));
                ordinal += 1;
            }
            let measured = ordinal;
            let quiet_before = wait_quiet(pal, 15_000);
            let base_free = (pal.free_frames)();
            let (kind, message, fault, destroyed, account) = domains::wm_crash_cycle(up, crash_entry, measured)?;
            let after_crash = (pal.free_frames)();
            ensure(fault != 0, || format!("demo_crash ended as `{kind}`: {message}, with no fault address: not a page fault on the guard page"))?;
            ensure(destroyed == 1, || format!("demo_crash had {destroyed} surfaces open when it crashed, not 1"))?;
            println!("[s2b] demo_crash crashed ({kind} at {fault:#x}), its surface destroyed; the window manager tiles again");
            let settle_ms = wm_settled_two_tiles(20_000)?;
            let after_settle = (pal.free_frames)();
            let quiet_after = wait_quiet(pal, 15_000);
            // The frames given back in full (the count is read again at each frame for up to
            // 2 s: the kernel's deferred frees).
            let end_free = std::cell::Cell::new((pal.free_frames)());
            let _ = wait_until_frame(2000, "the free frames back where they were", || {
                end_free.set((pal.free_frames)());
                end_free.get() == base_free
            });
            let end_free = end_free.get();
            let delta = end_free as i64 - base_free as i64;
            // A failure's evidence: five more measured cycles, each with where its statics were.
            let mut series = String::new();
            if delta != 0 {
                for ordinal in measured + 1..measured + 6 {
                    let before = (pal.free_frames)();
                    let Ok((_, _, _, _, account)) = domains::wm_crash_cycle(up, crash_entry, ordinal) else { break };
                    if wm_settled_two_tiles(20_000).is_err() {
                        break;
                    }
                    let _ = wait_quiet(pal, 15_000);
                    let after = (pal.free_frames)();
                    series.push_str(&format!(" cycle {ordinal}: delta {} ({account});", after as i64 - before as i64));
                }
            }
            ensure(delta == 0, || {
                format!(
                    "a crash cycle of a window moved the free frame count by {delta} ({base_free} before, {after_crash} after the crash, {after_settle} settled, {end_free} at the end; measured: {account});{warm} before: {quiet_before}; after: {quiet_after}; more cycles:{series}"
                )
            })?;
            ensure(running.alive(), || "the window manager or an app ended with the crash".to_string())?;
            crash_reclaim = Some(delta);
            Ok(format!("demo_crash tiled as a third window and crashed ({kind} at {fault:#x}); makepad_wm tiled the 2 left in {settle_ms} ms; free frames {base_free} -> {end_free}, crash_reclaim=0; measured: {account};{warm} before: {quiet_before}; after: {quiet_after}"))
        }));
    passed = passed && step("s2b_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "while a window's program crashed"));

    let mut patch_us = None;
    if passed {
        passed = step("s2b_live_patch_demo_live_under_50ms_ok", std::panic::AssertUnwindSafe(|| {
            let init_seq = (pal.ota_patch_wait)(0, 0);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let unit = domains::UnitPtr(up);
            std::thread::Builder::new()
                .name("patch_srv".to_string())
                .spawn(move || {
                    let unit = unit;
                    let _ = done_tx.send(patch_srv::wait_and_apply_one_patch(pal, unit.0, init_seq, -1));
                })
                .map_err(|e| format!("the patch service's thread did not start: {e}"))?;
            println!("[s2b] ready for udp patch");
            let _ = std::io::stdout().flush();
            let stats = done_rx.recv_timeout(Duration::from_secs(120)).map_err(|_| "no source patch was applied in 120 s".to_string())??;
            ensure(stats.path == domains::DEMO_LIVE_ROOT, || format!("the patch names {}, not {}", stats.path, domains::DEMO_LIVE_ROOT))?;
            ensure(stats.patch_us < 50_000, || format!("the patch took {} us, the limit is 50000", stats.patch_us))?;
            let pixel = |at: (u32, u32)| wm_bridge::composited_pixel(at.0, at.1);
            let ms = wait_until_frame(5000, "demo_live's new colour in the composited frame", || pixel(LIVE_PROBE) == Some(LIVE_V2_RGB)).map_err(|why| format!("{why}: {:x?}", pixel(LIVE_PROBE)))?;
            ensure(running.alive(), || "a domain ended during the patch".to_string())?;
            let stored = std::fs::read_to_string(domains::DEMO_LIVE_ROOT).map_err(|e| format!("{} cannot be read back: {e}", domains::DEMO_LIVE_ROOT))?;
            ensure(stored.contains("0x00E0_5522") && !stored.contains("0x0022_CC88"), || format!("the store's {} is not the patched text", domains::DEMO_LIVE_ROOT))?;
            println!("[s2b] patched ok (patch_us={}, patch_ms={}, fill=e05522)", stats.patch_us, stats.patch_us / 1000);
            let _ = std::io::stdout().flush();
            patch_us = Some(stats.patch_us);
            Ok(format!("patch {} of {} installed in {} us; demo_live's colour on the screen {ms} ms later", stats.seq, stats.path, stats.patch_us))
        }));
    }
    passed = passed && step("s2b_hard_rt_core_zero_ipis_ok", || rt_core_untouched(pal, "through the live patch of an app"));

    // Every program returns; the screen keeps the last frame for the monitor's dump.
    let stopped = running.stop();
    if let Err(why) = &stopped {
        println!("[FAIL] the window manager's domains did not end cleanly: {why}");
    }
    let screen = (wm_bridge::gop_pixel(LIVE_PROBE.0, LIVE_PROBE.1), wm_bridge::gop_pixel(RIGHT_BORDER_PROBE.0, RIGHT_BORDER_PROBE.1));
    let screen_ok = screen == (Some(LIVE_V2_RGB), Some(WM_BORDER_FOCUSED));
    if passed && !screen_ok {
        println!("[FAIL] the screen after the stop: {LIVE_PROBE:?} = {:x?}, {RIGHT_BORDER_PROBE:?} = {:x?}", screen.0, screen.1);
    }
    let _ = std::io::stdout().flush();
    // The unit stays: the image ends here.
    std::mem::forget(rt);
    match (crash_reclaim, patch_us) {
        (Some(crash_reclaim), Some(patch_us)) if passed && stopped.is_ok() && screen_ok => {
            println!("MAKEPADOS_SLICE2B_PASS: wm_windows=2 virtio_input=ok crash_reclaim={crash_reclaim} patch_ms={} rt_no_ipi=ok", patch_us / 1000);
            let _ = std::io::stdout().flush();
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 4A: the window manager composing on the GPU
// ---------------------------------------------------------------------------------------------

/// The windows in a tile of three on 640x480 (the last tile is 214 wide), by title and content
/// size.
const THREE_TILES: [(&str, u32, u32); 3] = [("demo_live", 209, 434), ("demo_input", 209, 434), ("demo_gpu", 210, 434)];
/// After the drag: demo_live and demo_input in a tile of two, demo_gpu floating at its size.
const FLOAT_LAYOUT: [(&str, u32, u32); 3] = [("demo_live", 316, 434), ("demo_input", 316, 434), ("demo_gpu", 210, 434)];
/// demo_input's background in the middle tile (content-local (100, 300)).
const S4A_INPUT_BG_PROBE: (u32, u32) = (315, 344);
/// demo_gpu's crimson corner marker in the right tile (content-local (10, 10)).
const S4A_GPU_MARKER_PROBE: (u32, u32) = (438, 54);
const GPU_MARKER: u32 = 0x00E0_3040;
/// The middle tile's left border, and demo_input's focus ring just inside its content.
const S4A_INPUT_BORDER_PROBE: (u32, u32) = (213, 300);
const S4A_INPUT_RING_PROBE: (u32, u32) = (216, 300);
/// The click at screen (320, 260) is content-local (105, 216) in the middle tile.
const S4A_DEMO_INPUT_LINE: &str = "[demo_input] focused=true click=(105,216) text=\"HI!\"";
/// demo_gpu floating at (366, 124) after the drag: its left border (focused, opaque), and its
/// crimson marker at 216/255 over demo_input's background.
const FLOAT_BORDER_PROBE: (u32, u32) = (366, 200);
const FLOAT_BLEND_PROBE: (u32, u32) = (384, 160);
const FLOAT_BLEND: u32 = 0x00C3_2F3E;

fn describe_surfaces() -> String {
    let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
    let n = wm_bridge::snapshot_surfaces(&mut infos);
    let list: Vec<String> = infos[..n].iter().map(|s| format!("{} {}x{}{}{}", s.title(), s.width, s.height, if s.fresh { " drawn" } else { "" }, if s.gpu_handle != 0 { " (VRAM)" } else { "" })).collect();
    format!("{n} surfaces [{}]", list.join(", "))
}

/// The surfaces are exactly `want` (title and size), each drew at its size, and the window
/// manager composed a frame after that.
fn gpu_wm_settled(want: &[(&str, u32, u32)], timeout_ms: u64) -> Result<u64, String> {
    let settled = || {
        let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
        let n = wm_bridge::snapshot_surfaces(&mut infos);
        n == want.len() && want.iter().all(|&(title, w, h)| infos[..n].iter().any(|s| s.title() == title && (s.width, s.height) == (w, h) && s.fresh))
    };
    let ms = wait_until_frame(timeout_ms, "the windows settling at their sizes", settled).map_err(|why| format!("{why}: {}", describe_surfaces()))?;
    let seq = wm_bridge::frame_seq();
    let next = wm_bridge::wait_frame_after(seq, 5000);
    ensure(next != seq, || "no frame came after the windows settled".to_string())?;
    Ok(ms)
}

fn gpu_counts() -> Result<nv_bridge::WmGpuCounts, String> {
    nv_bridge::wm_gpu_counts().ok_or_else(|| "the GPU compositor is not up".to_string())
}

/// The composited frame and the screen both show `want` at `at`.
fn both_show(at: (u32, u32), want: u32, what: &str) -> Result<(), String> {
    let (frame, gop) = (wm_bridge::composited_pixel(at.0, at.1), wm_bridge::gop_pixel(at.0, at.1));
    ensure(frame == Some(want) && gop == Some(want), || format!("{what} at {at:?}: the composited frame has {frame:x?}, the screen {gop:x?}, not {want:#08x}"))
}

/// The screen shows the composited frame outside the cursor.
fn screen_parity() -> Result<u64, String> {
    wm_bridge::screen_matches_frame().map_err(|(x, y, ours, theirs)| format!("the screen's pixel ({x}, {y}) is {theirs:#08x}, the composited frame's {ours:#08x}"))
}

/// The window manager on the GPU: demo_live and demo_input (CPU) and demo_gpu (its pixels drawn
/// by a kernel into VRAM) tiled and composed by one graph per frame; the graph replayed with one
/// doorbell a frame while only pixels change; a click and keys from the virtio-input device,
/// then demo_gpu dragged into a floating window blended over demo_input by `wm_blend_rect`; a
/// GPU app that probes the domain boundary and crashes, reclaimed to the last VRAM block and
/// free frame; demo_live patched live on the replayed graph; everything given back at the end
/// with the realtime core untouched.
pub(crate) fn gpu_wm_main(pal: &'static KernelPalTable) -> bool {
    if let Err(why) = ipc::init(pal).and_then(|()| wm_bridge::init(pal)) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let mut rt = match domains::build_gpu_wm_unit(&session) {
        Ok(rt) => rt,
        Err(why) => {
            println!("[FAIL] the GPU desktop's programs do not load: {why}");
            return false;
        }
    };
    println!(
        "[s4a] host_api, makepad_wm, demo_live, demo_input, demo_gpu and demo_gpu_crash loaded in {} ms (crates {}/{}/{}/{}/{}/{})",
        started.elapsed().as_millis(),
        rt.krate_host_api,
        rt.krate_wm,
        rt.krate_live,
        rt.krate_input,
        rt.krate_gpu,
        rt.krate_gpu_crash
    );
    let up = rt.unit_ptr();
    ipc::reset();
    let mut running = WmDomains { threads: Vec::new() };
    let px = |at: (u32, u32)| wm_bridge::composited_pixel(at.0, at.1);

    // Checkpoint 8.
    let mut passed = step("s4a_gpu_compositor_boot_and_3tile_mixed_windows_ok", std::panic::AssertUnwindSafe(|| {
        let want = makepad_os_nv::launch::fb_gradient_pixel(10, 10, 210, 434, 0, false);
        ensure(want == GPU_MARKER, || format!("fb_gradient's top-left marker is {want:#08x}, not {GPU_MARKER:#08x}"))?;
        let boot = nv_bridge::s4a_gpu_up(pal)?;
        let printed_before = shim::stdout_total();
        let (krate_wm, krate_live, krate_input, krate_gpu) = (rt.krate_wm, rt.krate_live, rt.krate_input, rt.krate_gpu);
        running.spawn_gpu(&mut rt, "makepad_wm", "/apps/makepad_wm", krate_wm)?;
        // demo_live first (the left tile, and the focus), then demo_input, then demo_gpu.
        running.spawn_gpu(&mut rt, "demo_live", "/apps/demo_live", krate_live)?;
        wait_until_frame(60_000, "demo_live's surface", || wm_bridge::surface_count() >= 1)?;
        running.spawn_gpu(&mut rt, "demo_input", "/apps/demo_input", krate_input)?;
        wait_until_frame(60_000, "demo_input's surface", || wm_bridge::surface_count() >= 2)?;
        running.spawn_gpu(&mut rt, "demo_gpu", domains::DEMO_GPU_FOLDER, krate_gpu)?;
        let ms = wait_until_frame(120_000, "the top bar and three tiles on the screen", || {
            wm_bridge::surface_count() == 3 && px(LIVE_PROBE) == Some(LIVE_V1_RGB) && px(S4A_INPUT_BG_PROBE) == Some(INPUT_BG) && px(S4A_GPU_MARKER_PROBE) == Some(GPU_MARKER) && px(TOP_BAR_PROBE) == Some(WM_TOP_BAR_BG)
        })
        .map_err(|why| format!("{why}: live {:x?}, input {:x?}, demo_gpu {:x?}, top bar {:x?}, {}", px(LIVE_PROBE), px(S4A_INPUT_BG_PROBE), px(S4A_GPU_MARKER_PROBE), px(TOP_BAR_PROBE), describe_surfaces()))?;
        for (at, want, what) in [(LIVE_PROBE, LIVE_V1_RGB, "demo_live"), (S4A_INPUT_BG_PROBE, INPUT_BG, "demo_input"), (S4A_GPU_MARKER_PROBE, GPU_MARKER, "demo_gpu's marker"), (TOP_BAR_PROBE, WM_TOP_BAR_BG, "the top bar")] {
            both_show(at, want, what)?;
        }
        let compared = screen_parity()?;
        ensure(running.alive(), || "a domain ended".to_string())?;
        let printed = printed_since(printed_before);
        ensure(printed.contains("composing on the GPU"), || "the window manager did not start composing on the GPU".to_string())?;
        let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
        let n = wm_bridge::snapshot_surfaces(&mut infos);
        let gpu = infos[..n].iter().find(|s| s.title() == "demo_gpu").ok_or("demo_gpu has no surface")?;
        ensure(gpu.gpu_handle != 0, || "demo_gpu's surface does not show a VRAM buffer".to_string())?;
        ensure(infos[..n].iter().filter(|s| s.gpu_handle != 0).count() == 1, || format!("not only demo_gpu shows VRAM: {}", describe_surfaces()))?;
        let c = gpu_counts()?;
        ensure(c.gpu_surface_blits >= 1, || format!("no GPU surface was blitted ({c:?})"))?;
        Ok(format!("{boot}; makepad_wm + 3 windows ({}) composed on the GPU {ms} ms after demo_gpu started; screen == composited frame over {compared} pixels; {} frames, {} graphs built, {} replays, {} VRAM surface blits", describe_surfaces(), c.frames_composed, c.graph_rebuilds, c.graph_replays, c.gpu_surface_blits))
    }));

    // Checkpoint 9.
    passed = passed
        && step("s4a_nv_graph_steady_state_1doorbell_replay_ok", std::panic::AssertUnwindSafe(|| {
            gpu_wm_settled(&THREE_TILES, 60_000)?;
            let s0 = gpu_counts()?;
            let ms = wait_until_frame(60_000, "three replays of the scene's graph", || nv_bridge::wm_gpu_counts().is_some_and(|c| c.graph_replays >= s0.graph_replays + 3))?;
            let s1 = gpu_counts()?;
            let (frames, bells, replays) = (s1.frames_composed - s0.frames_composed, s1.doorbells - s0.doorbells, s1.graph_replays - s0.graph_replays);
            ensure(s1.graph_rebuilds == s0.graph_rebuilds, || format!("{} graphs were built while only pixels changed", s1.graph_rebuilds - s0.graph_rebuilds))?;
            ensure(replays >= 3 && replays == frames, || format!("{replays} replays over {frames} frames"))?;
            ensure(bells == frames, || format!("{bells} doorbells over {frames} frames: not one a frame"))?;
            ensure(running.alive(), || "a domain ended".to_string())?;
            Ok(format!("{frames} frames in {ms} ms, each one replay of the same graph behind {} doorbell(s) in all; 0 graphs built; {} VRAM surface blits so far", bells, s1.gpu_surface_blits))
        }));

    // Checkpoint 10: a click and "HI!" for demo_input, then demo_gpu dragged into a float.
    passed = passed && {
        let printed_before = shim::stdout_total();
        println!("[s4a] ready for input");
        let _ = std::io::stdout().flush();
        step("s4a_virtio_input_click_type_and_gpu_floating_blend_ok", std::panic::AssertUnwindSafe(|| {
            let ms = wait_until_frame(120_000, "demo_input's line for the click and the keys", || printed_since(printed_before).contains(S4A_DEMO_INPUT_LINE)).map_err(|why| format!("{why}; printed: {}", printed_since(printed_before)))?;
            wait_until_frame(10_000, "demo_input's window drawn focused", || px(S4A_INPUT_BORDER_PROBE) == Some(WM_BORDER_FOCUSED) && px(S4A_INPUT_RING_PROBE) == Some(INPUT_RING_FOCUSED))
                .map_err(|why| format!("{why}: border {:x?}, ring {:x?}", px(S4A_INPUT_BORDER_PROBE), px(S4A_INPUT_RING_PROBE)))?;
            both_show(S4A_INPUT_BORDER_PROBE, WM_BORDER_FOCUSED, "demo_input's border")?;
            both_show(S4A_INPUT_RING_PROBE, INPUT_RING_FOCUSED, "demo_input's focus ring")?;
            let blends0 = gpu_counts()?.blend_dispatches;
            println!("[s4a] ready for drag");
            let _ = std::io::stdout().flush();
            let drag_ms = wait_until_frame(120_000, "demo_gpu floating over demo_input", || {
                nv_bridge::wm_gpu_counts().is_some_and(|c| c.blend_dispatches > blends0) && px(FLOAT_BORDER_PROBE) == Some(WM_BORDER_FOCUSED) && px(FLOAT_BLEND_PROBE) == Some(FLOAT_BLEND)
            })
            .map_err(|why| format!("{why}: border {:x?}, blend {:x?}, {}", px(FLOAT_BORDER_PROBE), px(FLOAT_BLEND_PROBE), describe_surfaces()))?;
            both_show(FLOAT_BORDER_PROBE, WM_BORDER_FOCUSED, "demo_gpu's floating border")?;
            both_show(FLOAT_BLEND_PROBE, FLOAT_BLEND, "demo_gpu's marker over demo_input")?;
            let compared = screen_parity()?;
            ensure(running.alive(), || "a domain ended".to_string())?;
            let c = gpu_counts()?;
            Ok(format!(
                "demo_input focused, clicked at (105,216), typed \"HI!\" {ms} ms after the image was ready; demo_gpu dragged to (366, 124) and blended at 216/255 over demo_input ({FLOAT_BLEND:#08x}) {drag_ms} ms after; {} blend dispatches; screen == composited frame over {compared} pixels",
                c.blend_dispatches
            ))
        }))
    };

    // Checkpoint 11: a GPU app that probes the boundary and crashes; one warm-up life or more,
    // then the measured one.
    let mut crash_reclaim = None;
    passed = passed
        && step("s4a_gpu_app_crash_isolation_security_and_zero_leak_ok", std::panic::AssertUnwindSafe(|| {
            gpu_wm_settled(&FLOAT_LAYOUT, 60_000)?;
            let crash_entry = rt.entry_of(rt.krate_gpu_crash, "main")?;
            let check = |c: &domains::GpuCrash, what: &str| {
                ensure(c.fault != 0 && c.surfaces == 1 && c.buffers >= 1 && c.kernels == 1, || {
                    format!("{what}: demo_gpu_crash ended as `{}` at {:#x} ({}) with {} surfaces, {} buffers and {} kernels to reclaim", c.kind, c.fault, c.message, c.surfaces, c.buffers, c.kernels)
                })
            };
            let mut warm = String::new();
            let (mut ordinal, mut zeros) = (0, 0);
            while ordinal < 12 && (ordinal < 2 || zeros < 2) {
                let before = (pal.free_frames)();
                let c = domains::gpu_wm_crash_cycle(up, crash_entry, ordinal)?;
                check(&c, &format!("warm-up crash {ordinal}"))?;
                gpu_wm_settled(&FLOAT_LAYOUT, 60_000)?;
                let quiet = wait_quiet(pal, 15_000);
                let moved = (pal.free_frames)() as i64 - before as i64;
                zeros = if moved == 0 { zeros + 1 } else { 0 };
                warm.push_str(&format!(" warm-up {ordinal}: delta {moved} ({}; {quiet});", c.account));
                ordinal += 1;
            }
            let quiet_before = wait_quiet(pal, 15_000);
            let base_free = (pal.free_frames)();
            let vram0 = gpu_counts()?.vram_live_allocs;
            let printed_before = shim::stdout_total();
            let c = domains::gpu_wm_crash_cycle(up, crash_entry, ordinal)?;
            check(&c, "the measured crash")?;
            println!("[s4a] demo_gpu_crash crashed ({} at {:#x}); its surface, {} VRAM buffers and {} kernel reclaimed", c.kind, c.fault, c.buffers, c.kernels);
            let printed = printed_since(printed_before);
            let probes = printed.lines().find(|l| l.starts_with("[demo_gpu_crash] probes")).ok_or_else(|| format!("demo_gpu_crash printed no probe line: {printed}"))?.to_string();
            let field = |name: &str| probes.split_whitespace().find_map(|w| w.strip_prefix(name).and_then(|v| v.parse::<u32>().ok()));
            ensure(field("enomem=") == Some(2), || format!("u64::MAX and past-quota allocations were not both -ENOMEM: {probes}"))?;
            ensure(field("eperm=").is_some_and(|n| n >= 5), || format!("another domain's buffer and kernel, and a foreign address, were not refused -EPERM: {probes}"))?;
            ensure(field("foreign_accepted=") == Some(0), || format!("a call on another domain's handle succeeded: {probes}"))?;
            let settle_ms = gpu_wm_settled(&FLOAT_LAYOUT, 60_000)?;
            let quiet_after = wait_quiet(pal, 15_000);
            let end_free = std::cell::Cell::new((pal.free_frames)());
            let _ = wait_until_frame(2000, "the free frames back where they were", || {
                end_free.set((pal.free_frames)());
                end_free.get() == base_free
            });
            let end_free = end_free.get();
            let delta = end_free as i64 - base_free as i64;
            ensure(delta == 0, || format!("a crash cycle of a GPU window moved the free frame count by {delta} ({base_free} -> {end_free}; {});{warm} before: {quiet_before}; after: {quiet_after}", c.account))?;
            let vram1 = gpu_counts()?.vram_live_allocs;
            ensure(vram1 == vram0, || format!("{vram1} VRAM blocks live after the crash, {vram0} before"))?;
            both_show(FLOAT_BORDER_PROBE, WM_BORDER_FOCUSED, "demo_gpu's floating border")?;
            both_show(FLOAT_BLEND_PROBE, FLOAT_BLEND, "demo_gpu's marker over demo_input")?;
            let compared = screen_parity()?;
            ensure(running.alive(), || "the window manager or an app ended with the crash".to_string())?;
            crash_reclaim = Some(delta);
            Ok(format!(
                "{probes}; {} at {:#x}; 1 surface, {} buffers, 1 kernel reclaimed; 3 windows composed again in {settle_ms} ms; free frames {base_free} -> {end_free}, VRAM blocks {vram0} -> {vram1}; screen == frame over {compared} pixels; measured: {};{warm} before: {quiet_before}; after: {quiet_after}",
                c.kind, c.fault, c.buffers, c.account
            ))
        }));

    // Checkpoint 12.
    let mut patch_us = None;
    passed = passed
        && step("s4a_live_patch_demo_live_under_50ms_on_gpu_graph_ok", std::panic::AssertUnwindSafe(|| {
            gpu_wm_settled(&FLOAT_LAYOUT, 60_000)?;
            let s0 = gpu_counts()?;
            let init_seq = (pal.ota_patch_wait)(0, 0);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let unit = domains::UnitPtr(up);
            std::thread::Builder::new()
                .name("patch_srv".to_string())
                .spawn(move || {
                    let unit = unit;
                    let _ = done_tx.send(patch_srv::wait_and_apply_one_patch(pal, unit.0, init_seq, -1));
                })
                .map_err(|e| format!("the patch service's thread did not start: {e}"))?;
            // No hold on the GPU: the mock GPU runs a doorbell's work on a thread of its own, so
            // no core waits in a doorbell's exit; the frames after it are replays of the graph.
            println!("[s4a] ready for udp patch");
            let _ = std::io::stdout().flush();
            let stats = done_rx.recv_timeout(Duration::from_secs(120)).map_err(|_| "no source patch was applied in 120 s".to_string())??;
            ensure(stats.path == domains::DEMO_LIVE_ROOT, || format!("the patch names {}, not {}", stats.path, domains::DEMO_LIVE_ROOT))?;
            ensure(stats.patch_us < 50_000, || format!("the patch took {} us, the limit is 50000", stats.patch_us))?;
            let ms = wait_until_frame(10_000, "demo_live's new colour in the composited frame", || px(LIVE_PROBE) == Some(LIVE_V2_RGB)).map_err(|why| format!("{why}: {:x?}", px(LIVE_PROBE)))?;
            both_show(LIVE_PROBE, LIVE_V2_RGB, "demo_live patched")?;
            let s1 = gpu_counts()?;
            ensure(s1.graph_rebuilds == s0.graph_rebuilds && s1.graph_replays > s0.graph_replays, || format!("through the patch: {} graphs built, {} replays", s1.graph_rebuilds - s0.graph_rebuilds, s1.graph_replays - s0.graph_replays))?;
            ensure(running.alive(), || "a domain ended during the patch".to_string())?;
            let stored = std::fs::read_to_string(domains::DEMO_LIVE_ROOT).map_err(|e| format!("{} cannot be read back: {e}", domains::DEMO_LIVE_ROOT))?;
            ensure(stored.contains("0x00E0_5522") && !stored.contains("0x0022_CC88"), || format!("the store's {} is not the patched text", domains::DEMO_LIVE_ROOT))?;
            println!("[s4a] patched ok (patch_us={}, patch_ms={}, fill=e05522)", stats.patch_us, stats.patch_us / 1000);
            let _ = std::io::stdout().flush();
            patch_us = Some(stats.patch_us);
            Ok(format!("patch {} of {} installed in {} us; demo_live's colour on the screen {ms} ms later through {} replays of the same graph, 0 built", stats.seq, stats.path, stats.patch_us, s1.graph_replays - s0.graph_replays))
        }));

    // Checkpoint 13: every program returns (the screen keeps the last frame for the monitor's
    // dump), then the compositor and the device are given back.
    let replays = nv_bridge::wm_gpu_counts().map_or(0, |c| c.graph_replays);
    let stopped = running.stop();
    let down = nv_bridge::s4a_gpu_down();
    passed = passed
        && step("s4a_gpu_wm_teardown_zero_leak_and_rt_zero_ipis_ok", std::panic::AssertUnwindSafe(|| {
            stopped.clone().map_err(|why| format!("the domains did not end cleanly: {why}"))?;
            let (vram, pinned) = down.clone()?;
            for (at, want, what) in [(LIVE_PROBE, LIVE_V2_RGB, "demo_live patched"), (FLOAT_BORDER_PROBE, WM_BORDER_FOCUSED, "demo_gpu's floating border"), (FLOAT_BLEND_PROBE, FLOAT_BLEND, "the blend"), (TOP_BAR_PROBE, WM_TOP_BAR_BG, "the top bar")] {
                let gop = wm_bridge::gop_pixel(at.0, at.1);
                ensure(gop == Some(want), || format!("the screen after the stop: {what} at {at:?} is {gop:x?}, not {want:#08x}"))?;
            }
            ensure(vram == 0 && pinned == 0, || format!("{vram} VRAM blocks and {pinned} pinned buffers live after the compositor and the domains were given back"))?;
            let rt_core = rt_core_untouched(pal, "through the GPU desktop")?;
            Ok(format!("domains joined, their surfaces and GPU memory reclaimed; compositor graph, kernels, desktop, atlas and scanout freed: 0 VRAM blocks, 0 pinned buffers; {rt_core}"))
        }));
    if let Err(why) = &stopped {
        println!("[s4a] stop: {why}");
    }
    if let Err(why) = &down {
        println!("[s4a] GPU down: {why}");
    }
    let _ = std::io::stdout().flush();
    // The unit stays: the image ends here.
    std::mem::forget(rt);
    match (crash_reclaim, patch_us) {
        (Some(crash_reclaim), Some(patch_us)) if passed => {
            println!("MAKEPADOS_SLICE4A_PASS: gpu_wm=ok windows=3 gpu_surface=ok graph_replays={replays} alpha_blend=ok virtio_input=ok crash_reclaim={crash_reclaim} patch_ms={} rt_no_ipi=ok", patch_us / 1000);
            let _ = std::io::stdout().flush();
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 4B: a hardware channel and a GPU address space per domain
// ---------------------------------------------------------------------------------------------

/// The windows in a tile of three on 640x480 (the last tile is 214 wide), by title and content
/// size.
const ISO_TILES: [(&str, u32, u32); 3] = [("demo_live", 209, 434), ("demo_gpu", 209, 434), ("demo_gpu_ui", 210, 434)];
/// demo_gpu's crimson corner marker in the middle tile (content-local (10, 10)).
const ISO_GPU_MARKER_PROBE: (u32, u32) = (225, 54);
/// demo_gpu_ui's card in the right tile (content from (428, 44), 210 x 434): outside the rounded
/// top-left corner, the top border, the body, and the filled progress bar.
const CARD_CORNER_PROBE: (u32, u32) = (445, 61);
const CARD_BORDER_PROBE: (u32, u32) = (528, 60);
const CARD_BODY_PROBE: (u32, u32) = (528, 244);
const CARD_PROGRESS_PROBE: (u32, u32) = (478, 134);
/// The right tile's content origin and size, and the bar's fill demo_gpu_ui draws.
const CARD_ORIGIN: (u32, u32) = (428, 44);
const CARD_SIZE: (u32, u32) = (210, 434);
const CARD_PROGRESS_PX: u32 = 96;
/// The click at screen (528, 244) is content-local (100, 200) in the right tile.
const DEMO_GPU_UI_CLICK_LINE: &str = "[demo_gpu_ui] clicked at (100,200): accent 0xf59e0b";
/// Where demo_gpu_hostile finds the GPU address it aims at.
const HOSTILE_TARGET: &str = "/apps/demo_gpu_hostile/target.txt";
const EFAULT_ERRNO: i32 = -14;

/// The base of the running domain `name` (its static block), once spawned.
fn base_of(running: &WmDomains, name: &str) -> Result<u64, String> {
    running.threads.iter().find(|t| t.0 == name).map(|t| t.1).ok_or_else(|| format!("{name} is not running"))
}

fn iso_view() -> Result<nv_bridge::GpuIsoView, String> {
    nv_bridge::gpu_iso_view().ok_or_else(|| "the GPU bridge is not up".to_string())
}

/// The GPU address of the VRAM buffer the surface titled `title` shows.
fn shown_vram(title: &str) -> Result<u64, String> {
    let mut infos = [wm_bridge::SurfaceInfo::EMPTY; wm_bridge::MAX_SURFACES];
    let n = wm_bridge::snapshot_surfaces(&mut infos);
    let s = infos[..n].iter().find(|s| s.title() == title).ok_or_else(|| format!("{title} has no surface"))?;
    ensure(s.gpu_handle != 0, || format!("{title}'s surface shows no VRAM buffer"))?;
    nv_bridge::gpu_buffer_of(s.owner, s.gpu_handle).map(|(va, _)| va).map_err(|errno| format!("{title}'s buffer: errno {errno}"))
}

/// Puts `text` in the store at `key` (where a domain reads it as a file).
fn store_text(pal: &KernelPalTable, key: &str, text: &str) -> Result<(), String> {
    let r = (pal.store_put)(key.as_ptr(), key.len(), text.as_ptr(), text.len());
    ensure(r == 0, || format!("store_put {key}: error {r}"))?;
    shim::invalidate_ram_path(key);
    Ok(())
}

/// What one `demo_gpu_hostile` life printed: its channel, what the wait and the dispatch after
/// it returned.
struct HostileLine {
    chid: i64,
    target: u64,
    wait: i32,
    dispatch: i32,
}

fn hostile_line(printed: &str) -> Result<HostileLine, String> {
    let line = printed.lines().rev().find(|l| l.starts_with("[demo_gpu_hostile] chid=")).ok_or_else(|| format!("demo_gpu_hostile printed no verdict: {printed}"))?;
    let field = |name: &str| line.split_whitespace().find_map(|w| w.strip_prefix(name)).ok_or_else(|| format!("no {name} in `{line}`"));
    let num = |name: &str| field(name).and_then(|v| v.parse::<i64>().map_err(|_| format!("{name} in `{line}`")));
    let target = field("target=").and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).map_err(|_| format!("target= in `{line}`")))?;
    Ok(HostileLine { chid: num("chid=")?, target, wait: num("wait=")? as i32, dispatch: num("dispatch=")? as i32 })
}

/// GPU isolation on the desktop of Slice 4A: demo_live (CPU), demo_gpu and demo_gpu_ui (each a
/// kernel drawing into its own VRAM on a hardware channel and in a GPU address space of its
/// own) tiled and composed on channel 0 by one replayed graph; a click turns demo_gpu_ui's
/// accent amber on its channel; a hostile domain's kernel stores into demo_gpu's buffer and
/// into the desktop in VRAM, and only its own channel stops, on a GPU MMU fault; a store into
/// read-only code faults the same way (GPU W^X); demo_live patched live while the GPU apps keep
/// ringing doorbells, with no hold on the GPU; everything given back at the end with the
/// realtime core untouched.
pub(crate) fn gpu_iso_main(pal: &'static KernelPalTable) -> bool {
    if let Err(why) = ipc::init(pal).and_then(|()| wm_bridge::init(pal)) {
        println!("[FAIL] the host functions cannot be registered: {why}");
        return false;
    }
    let started = Instant::now();
    let session = Arc::new(relax_compiler::Session::default());
    let mut rt = match domains::build_s4b_unit(&session) {
        Ok(rt) => rt,
        Err(why) => {
            println!("[FAIL] the GPU desktop's programs do not load: {why}");
            return false;
        }
    };
    println!(
        "[s4b] host_api, makepad_wm, demo_live, demo_gpu, demo_gpu_ui and demo_gpu_hostile loaded in {} ms (crates {}/{}/{}/{}/{}/{})",
        started.elapsed().as_millis(),
        rt.krate_host_api,
        rt.krate_wm,
        rt.krate_live,
        rt.krate_gpu,
        rt.krate_gpu_ui,
        rt.krate_hostile
    );
    let up = rt.unit_ptr();
    ipc::reset();
    let mut running = WmDomains { threads: Vec::new() };
    let px = |at: (u32, u32)| wm_bridge::composited_pixel(at.0, at.1);
    let card = |at: (u32, u32), accent: u32| makepad_os_nv::launch::wm_sdf_card_pixel(at.0 - CARD_ORIGIN.0, at.1 - CARD_ORIGIN.1, CARD_SIZE.0, CARD_SIZE.1, accent, CARD_PROGRESS_PX, 0);
    let mut channels = (0u32, 0u32);

    // Checkpoint 4.
    let mut passed = step("s4b_multi_channel_3tile_2gpu_apps_and_1doorbell_graph_ok", std::panic::AssertUnwindSafe(|| {
        use makepad_os_nv::launch::{CARD_ACCENT_IDLE, CARD_BODY_BG, CARD_CANVAS_BG};
        for (at, want, what) in [(CARD_CORNER_PROBE, CARD_CANVAS_BG, "corner"), (CARD_BORDER_PROBE, CARD_ACCENT_IDLE, "border"), (CARD_BODY_PROBE, CARD_BODY_BG, "body"), (CARD_PROGRESS_PROBE, CARD_ACCENT_IDLE, "progress bar")] {
            let got = card(at, CARD_ACCENT_IDLE);
            ensure(got == want, || format!("wm_sdf_card's {what} at {at:?} is {got:#08x}, not {want:#08x}"))?;
        }
        let boot = nv_bridge::s4b_gpu_up(pal)?;
        let printed_before = shim::stdout_total();
        let (krate_wm, krate_live, krate_gpu, krate_gpu_ui) = (rt.krate_wm, rt.krate_live, rt.krate_gpu, rt.krate_gpu_ui);
        running.spawn_iso(&mut rt, "makepad_wm", "/apps/makepad_wm", krate_wm)?;
        // demo_live first (the left tile, and the focus), then demo_gpu, then demo_gpu_ui.
        running.spawn_iso(&mut rt, "demo_live", "/apps/demo_live", krate_live)?;
        wait_until_frame(60_000, "demo_live's surface", || wm_bridge::surface_count() >= 1)?;
        running.spawn_iso(&mut rt, "demo_gpu", domains::DEMO_GPU_FOLDER, krate_gpu)?;
        wait_until_frame(60_000, "demo_gpu's surface", || wm_bridge::surface_count() >= 2)?;
        running.spawn_iso(&mut rt, "demo_gpu_ui", domains::DEMO_GPU_UI_FOLDER, krate_gpu_ui)?;
        let probes = [
            (LIVE_PROBE, LIVE_V1_RGB, "demo_live"),
            (ISO_GPU_MARKER_PROBE, GPU_MARKER, "demo_gpu's marker"),
            (CARD_CORNER_PROBE, CARD_CANVAS_BG, "demo_gpu_ui's rounded corner"),
            (CARD_BORDER_PROBE, CARD_ACCENT_IDLE, "demo_gpu_ui's cyan border"),
            (CARD_BODY_PROBE, CARD_BODY_BG, "demo_gpu_ui's body"),
            (TOP_BAR_PROBE, WM_TOP_BAR_BG, "the top bar"),
        ];
        let ms = wait_until_frame(120_000, "the top bar and three tiles on the screen", || wm_bridge::surface_count() == 3 && probes.iter().all(|&(at, want, _)| px(at) == Some(want)))
            .map_err(|why| format!("{why}: {:x?}, {}", probes.iter().map(|&(at, _, _)| px(at)).collect::<Vec<_>>(), describe_surfaces()))?;
        for (at, want, what) in probes {
            both_show(at, want, what)?;
        }
        let compared = screen_parity()?;
        ensure(running.alive(), || "a domain ended".to_string())?;
        let printed = printed_since(printed_before);
        ensure(printed.contains("composing on the GPU"), || "the window manager did not start composing on the GPU".to_string())?;
        // A channel and an address space each: not channel 0's, not each other's.
        let view = iso_view()?;
        let (gpu, ui) = (base_of(&running, "demo_gpu")?, base_of(&running, "demo_gpu_ui")?);
        let (d1, d2) = (view.domain(gpu).ok_or("demo_gpu has no GPU channel")?, view.domain(ui).ok_or("demo_gpu_ui has no GPU channel")?);
        ensure(view.domains.len() == 2, || format!("{} domains hold a GPU channel, not 2: {:x?}", view.domains.len(), view.domains))?;
        ensure(view.chid0 == 0 && d1.chid >= 1 && d2.chid >= 1 && d1.chid != d2.chid, || format!("channels: 0 = {}, demo_gpu {}, demo_gpu_ui {}", view.chid0, d1.chid, d2.chid))?;
        ensure(view.pdb0 != d1.pdb && view.pdb0 != d2.pdb && d1.pdb != d2.pdb, || format!("page directories: {:#x}, {:#x}, {:#x}", view.pdb0, d1.pdb, d2.pdb))?;
        ensure(view.fault0.is_none() && d1.fault_va.is_none() && d2.fault_va.is_none(), || format!("a channel faulted: {view:x?}"))?;
        ensure(printed.contains("[demo_gpu_ui] surface ") && printed.contains(&format!("up on GPU channel {}", d2.chid)), || format!("demo_gpu_ui did not report its channel {}", d2.chid))?;
        channels = (d1.chid, d2.chid);
        // The steady state: one replay of the same graph behind one doorbell a frame.
        gpu_wm_settled(&ISO_TILES, 60_000)?;
        let s0 = gpu_counts()?;
        let replay_ms = wait_until_frame(60_000, "three replays of the scene's graph", || nv_bridge::wm_gpu_counts().is_some_and(|c| c.graph_replays >= s0.graph_replays + 3))?;
        let s1 = gpu_counts()?;
        let (frames, bells, replays) = (s1.frames_composed - s0.frames_composed, s1.doorbells - s0.doorbells, s1.graph_replays - s0.graph_replays);
        ensure(s1.graph_rebuilds == s0.graph_rebuilds, || format!("{} graphs were built while only pixels changed", s1.graph_rebuilds - s0.graph_rebuilds))?;
        ensure(replays >= 3 && replays == frames, || format!("{replays} replays over {frames} frames"))?;
        ensure(bells == frames, || format!("{bells} doorbells over {frames} frames: not one a frame"))?;
        ensure(s1.gpu_surface_blits >= 2, || format!("the two VRAM surfaces were not blitted ({s1:?})"))?;
        Ok(format!(
            "{boot}; makepad_wm + 3 windows ({}) composed {ms} ms after demo_gpu_ui started; channel 0 (page directory {:#x}) composes, demo_gpu on channel {} ({:#x}), demo_gpu_ui on channel {} ({:#x}); screen == composited frame over {compared} pixels; {frames} frames in {replay_ms} ms, each one replay of the same graph, {bells} doorbells, 0 graphs built",
            describe_surfaces(),
            view.pdb0,
            d1.chid,
            d1.pdb,
            d2.chid,
            d2.pdb
        ))
    }));

    // Checkpoint 5: a click on demo_gpu_ui's card.
    passed = passed && {
        let printed_before = shim::stdout_total();
        println!("[s4b] ready for input");
        let _ = std::io::stdout().flush();
        step("s4b_virtio_input_click_demo_gpu_ui_ok", std::panic::AssertUnwindSafe(|| {
            use makepad_os_nv::launch::CARD_ACCENT_ACTIVE;
            let s0 = gpu_counts()?;
            let ms = wait_until_frame(120_000, "demo_gpu_ui's line for the click", || printed_since(printed_before).contains(DEMO_GPU_UI_CLICK_LINE)).map_err(|why| format!("{why}; printed: {}", printed_since(printed_before)))?;
            for at in [CARD_BORDER_PROBE, CARD_PROGRESS_PROBE] {
                ensure(card(at, CARD_ACCENT_ACTIVE) == CARD_ACCENT_ACTIVE, || format!("wm_sdf_card at {at:?} is not the accent"))?;
            }
            wait_until_frame(10_000, "demo_gpu_ui's amber accent", || px(CARD_BORDER_PROBE) == Some(CARD_ACCENT_ACTIVE) && px(CARD_PROGRESS_PROBE) == Some(CARD_ACCENT_ACTIVE))
                .map_err(|why| format!("{why}: border {:x?}, progress {:x?}", px(CARD_BORDER_PROBE), px(CARD_PROGRESS_PROBE)))?;
            // The click also moved the focus to demo_gpu_ui (its border, its place on top): that
            // scene is built once; from then on only pixels change, and every frame is a replay.
            let s1 = gpu_counts()?;
            wait_until_frame(30_000, "two replays after the accent changed", || nv_bridge::wm_gpu_counts().is_some_and(|c| c.graph_replays >= s1.graph_replays + 2))?;
            let s2 = gpu_counts()?;
            let (frames, bells) = (s2.frames_composed - s1.frames_composed, s2.doorbells - s1.doorbells);
            ensure(s2.graph_rebuilds == s1.graph_rebuilds && bells == frames, || format!("after the accent changed: {} graphs built, {bells} doorbells over {frames} frames", s2.graph_rebuilds - s1.graph_rebuilds))?;
            both_show(CARD_BORDER_PROBE, CARD_ACCENT_ACTIVE, "demo_gpu_ui's amber border")?;
            both_show(CARD_PROGRESS_PROBE, CARD_ACCENT_ACTIVE, "demo_gpu_ui's amber progress bar")?;
            let compared = screen_parity()?;
            ensure(running.alive(), || "a domain ended".to_string())?;
            Ok(format!(
                "virtio-input click at (528, 244): demo_gpu_ui's accent amber on its channel {} {ms} ms after the image was ready; {} graph(s) built for the focus change, then {} frames as replays behind {bells} doorbells, 0 built; screen == composited frame over {compared} pixels",
                channels.1,
                s1.graph_rebuilds - s0.graph_rebuilds,
                frames
            ))
        }))
    };

    // Checkpoint 6: a hostile domain's kernel aimed at demo_gpu's buffer, then at the desktop in
    // VRAM; warm-up lives first, then the measured two.
    let mut crash_reclaim = None;
    passed = passed
        && step("s4b_hostile_sass_cross_domain_and_compositor_vram_fault_isolated_ok", std::panic::AssertUnwindSafe(|| {
            use makepad_os_nv::launch::CARD_ACCENT_ACTIVE;
            gpu_wm_settled(&ISO_TILES, 60_000)?;
            let entry = rt.entry_of(rt.krate_hostile, "main")?;
            let victim = shown_vram("demo_gpu")?;
            let desktop = iso_view()?.desktop_va.ok_or("the compositor has no desktop in VRAM")?;
            let life = |target: u64, ordinal: usize| -> Result<(HostileLine, domains::GpuHostile, String), String> {
                store_text(pal, HOSTILE_TARGET, &format!("{target:#x}\n"))?;
                let printed_before = shim::stdout_total();
                let h = domains::gpu_hostile_cycle(up, entry, ordinal)?;
                let printed = printed_since(printed_before);
                let line = hostile_line(&printed)?;
                Ok((line, h, printed))
            };
            let check = |line: &HostileLine, h: &domains::GpuHostile, printed: &str, target: u64, what: &str| -> Result<(), String> {
                ensure(line.target == target && line.chid >= 3 && line.wait == EFAULT_ERRNO && line.dispatch == EFAULT_ERRNO, || {
                    format!("{what}: demo_gpu_hostile on channel {} aimed at {:#x}: wait {}, dispatch after it {} (not {EFAULT_ERRNO} both)", line.chid, line.target, line.wait, line.dispatch)
                })?;
                ensure(printed.contains(&format!("GPU MMU fault at {target:#x} (isolated)")), || format!("{what}: the bridge logged no isolated fault at {target:#x}: {printed}"))?;
                ensure(h.buffers == 0 && h.kernels == 1, || format!("{what}: {} buffers and {} kernels reclaimed, not 0 and 1", h.buffers, h.kernels))
            };
            let mut warm = String::new();
            let (mut ordinal, mut zeros) = (0, 0);
            while ordinal < 12 && (ordinal < 2 || zeros < 2) {
                let before = (pal.free_frames)();
                let target = if ordinal % 2 == 0 { victim } else { desktop };
                let (line, h, printed) = life(target, ordinal)?;
                check(&line, &h, &printed, target, &format!("warm-up {ordinal}"))?;
                gpu_wm_settled(&ISO_TILES, 60_000)?;
                let quiet = wait_quiet(pal, 15_000);
                let moved = (pal.free_frames)() as i64 - before as i64;
                zeros = if moved == 0 { zeros + 1 } else { 0 };
                warm.push_str(&format!(" warm-up {ordinal}: delta {moved} ({}; {quiet});", h.account));
                ordinal += 1;
            }
            let quiet_before = wait_quiet(pal, 15_000);
            let base_free = (pal.free_frames)();
            let v0 = iso_view()?;
            let frames0 = gpu_counts()?.frames_composed;
            let mut seen = Vec::new();
            for (target, what) in [(victim, "demo_gpu's buffer"), (desktop, "the desktop in VRAM")] {
                let (line, h, printed) = life(target, ordinal)?;
                check(&line, &h, &printed, target, what)?;
                println!("[s4b] demo_gpu_hostile on channel {} aimed at {what} ({target:#x}): wait {}, dispatch {}; isolated", line.chid, line.wait, line.dispatch);
                seen.push(format!("{what} {target:#x} from channel {}: wait {} then dispatch {}", line.chid, line.wait, line.dispatch));
                ordinal += 1;
            }
            gpu_wm_settled(&ISO_TILES, 60_000)?;
            let quiet_after = wait_quiet(pal, 15_000);
            let end_free = std::cell::Cell::new((pal.free_frames)());
            let _ = wait_until_frame(2000, "the free frames back where they were", || {
                end_free.set((pal.free_frames)());
                end_free.get() == base_free
            });
            let end_free = end_free.get();
            let delta = end_free as i64 - base_free as i64;
            ensure(delta == 0, || format!("two hostile lives moved the free frame count by {delta} ({base_free} -> {end_free});{warm} before: {quiet_before}; after: {quiet_after}"))?;
            let v1 = iso_view()?;
            let frames1 = gpu_counts()?.frames_composed;
            ensure(v1.fault0.is_none(), || format!("channel 0 stopped on a fault at {:x?}", v1.fault0))?;
            ensure(frames1 > frames0, || "the compositor composed no frame through the attacks".to_string())?;
            ensure(v1.vram_live_allocs == v0.vram_live_allocs && v1.domains.len() == 2, || format!("after the reclaim: {} VRAM blocks ({} before), {} domain channels", v1.vram_live_allocs, v0.vram_live_allocs, v1.domains.len()))?;
            ensure(v1.domains.iter().all(|d| d.fault_va.is_none()), || format!("another domain's channel faulted: {:x?}", v1.domains))?;
            both_show(ISO_GPU_MARKER_PROBE, GPU_MARKER, "demo_gpu's marker")?;
            both_show(CARD_BORDER_PROBE, CARD_ACCENT_ACTIVE, "demo_gpu_ui's amber border")?;
            let compared = screen_parity()?;
            ensure(running.alive(), || "a domain ended with the attacks".to_string())?;
            crash_reclaim = Some(delta);
            Ok(format!(
                "{}; each on a channel of its own, stopped on a GPU MMU fault while channel 0 composed {} frames; demo_gpu and demo_gpu_ui untouched; reclaimed: free frames {base_free} -> {end_free}, VRAM blocks {} -> {}, 2 domain channels; screen == frame over {compared} pixels;{warm} before: {quiet_before}; after: {quiet_after}",
                seen.join("; "),
                frames1 - frames0,
                v0.vram_live_allocs,
                v1.vram_live_allocs
            ))
        }));

    // Checkpoint 7.
    passed = passed && step("s4b_gpu_wx_readonly_code_fault_isolated_ok", nv_bridge::s4b_gpu_wx_probe);

    // Checkpoint 8: the patch while the GPU apps keep ringing doorbells, with no hold on the GPU.
    let mut patch_us = None;
    passed = passed
        && step("s4b_concurrent_live_patch_under_50ms_no_gpu_hold_ok", std::panic::AssertUnwindSafe(|| {
            gpu_wm_settled(&ISO_TILES, 60_000)?;
            let s0 = gpu_counts()?;
            let init_seq = (pal.ota_patch_wait)(0, 0);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let unit = domains::UnitPtr(up);
            std::thread::Builder::new()
                .name("patch_srv".to_string())
                .spawn(move || {
                    let unit = unit;
                    let _ = done_tx.send(patch_srv::wait_and_apply_one_patch(pal, unit.0, init_seq, -1));
                })
                .map_err(|e| format!("the patch service's thread did not start: {e}"))?;
            println!("[s4b] ready for udp patch");
            let _ = std::io::stdout().flush();
            let stats = done_rx.recv_timeout(Duration::from_secs(120)).map_err(|_| "no source patch was applied in 120 s".to_string())??;
            ensure(stats.path == domains::DEMO_LIVE_ROOT, || format!("the patch names {}, not {}", stats.path, domains::DEMO_LIVE_ROOT))?;
            ensure(stats.patch_us < 50_000, || format!("the patch took {} us, the limit is 50000", stats.patch_us))?;
            let ms = wait_until_frame(10_000, "demo_live's new colour in the composited frame", || px(LIVE_PROBE) == Some(LIVE_V2_RGB)).map_err(|why| format!("{why}: {:x?}", px(LIVE_PROBE)))?;
            both_show(LIVE_PROBE, LIVE_V2_RGB, "demo_live patched")?;
            let s1 = gpu_counts()?;
            ensure(s1.graph_rebuilds == s0.graph_rebuilds && s1.graph_replays > s0.graph_replays, || format!("through the patch: {} graphs built, {} replays", s1.graph_rebuilds - s0.graph_rebuilds, s1.graph_replays - s0.graph_replays))?;
            ensure(running.alive(), || "a domain ended during the patch".to_string())?;
            let stored = std::fs::read_to_string(domains::DEMO_LIVE_ROOT).map_err(|e| format!("{} cannot be read back: {e}", domains::DEMO_LIVE_ROOT))?;
            ensure(stored.contains("0x00E0_5522") && !stored.contains("0x0022_CC88"), || format!("the store's {} is not the patched text", domains::DEMO_LIVE_ROOT))?;
            println!("[s4b] patched ok (patch_us={}, patch_ms={}, fill=e05522)", stats.patch_us, stats.patch_us / 1000);
            let _ = std::io::stdout().flush();
            patch_us = Some(stats.patch_us);
            Ok(format!(
                "patch {} of {} installed in {} us with demo_gpu and demo_gpu_ui drawing on their channels, no hold on the GPU; demo_live's colour on the screen {ms} ms later through {} replays of the same graph, 0 built",
                stats.seq,
                stats.path,
                stats.patch_us,
                s1.graph_replays - s0.graph_replays
            ))
        }));

    // Checkpoint 9: every program returns (the screen keeps the last frame for the monitor's
    // dump), then the compositor and the device are given back.
    let stopped = running.stop();
    let down = nv_bridge::s4b_gpu_down();
    passed = passed
        && step("s4b_teardown_zero_leak_and_rt_zero_ipis_ok", std::panic::AssertUnwindSafe(|| {
            use makepad_os_nv::launch::{CARD_ACCENT_ACTIVE, CARD_CANVAS_BG};
            stopped.clone().map_err(|why| format!("the domains did not end cleanly: {why}"))?;
            let (vram, pinned, chans) = down.clone()?;
            for (at, want, what) in [
                (LIVE_PROBE, LIVE_V2_RGB, "demo_live patched"),
                (ISO_GPU_MARKER_PROBE, GPU_MARKER, "demo_gpu's marker"),
                (CARD_CORNER_PROBE, CARD_CANVAS_BG, "demo_gpu_ui's rounded corner"),
                (CARD_BORDER_PROBE, CARD_ACCENT_ACTIVE, "demo_gpu_ui's amber border"),
                (CARD_PROGRESS_PROBE, CARD_ACCENT_ACTIVE, "demo_gpu_ui's amber progress bar"),
                (TOP_BAR_PROBE, WM_TOP_BAR_BG, "the top bar"),
            ] {
                let gop = wm_bridge::gop_pixel(at.0, at.1);
                ensure(gop == Some(want), || format!("the screen after the stop: {what} at {at:?} is {gop:x?}, not {want:#08x}"))?;
            }
            ensure(chans == 0 && vram == 0 && pinned == 0, || format!("{chans} domain channels, {vram} VRAM blocks and {pinned} pinned buffers live after the domains and the compositor were given back"))?;
            let rt_core = rt_core_untouched(pal, "through the isolated GPU desktop")?;
            Ok(format!("domains joined, their surfaces, GPU memory and channels reclaimed; compositor freed: 0 domain channels, 0 VRAM blocks, 0 pinned buffers; {rt_core}"))
        }));
    if let Err(why) = &stopped {
        println!("[s4b] stop: {why}");
    }
    if let Err(why) = &down {
        println!("[s4b] GPU down: {why}");
    }
    let _ = std::io::stdout().flush();
    // The unit stays: the image ends here.
    std::mem::forget(rt);
    match (crash_reclaim, patch_us) {
        (Some(crash_reclaim), Some(patch_us)) if passed => {
            println!(
                "MAKEPADOS_SLICE4B_PASS: multi_vas=ok gpu_channels=2 hostile_mmu_fault=isolated gpu_wx=ok async_patch_ms={} crash_reclaim={crash_reclaim} rt_no_ipi=ok",
                patch_us / 1000
            );
            let _ = std::io::stdout().flush();
            true
        }
        _ => false,
    }
}

/// The input queue's channel: values from three threads come out in each one's order, none
/// lost or doubled; it refuses one more than it holds; every push counts up the extra word.
fn mpsc_multi_producer_order(pal: &'static KernelPalTable) -> Result<String, String> {
    use ipc::MpscChannel;
    const PRODUCERS: u64 = 3;
    const EACH: u64 = 3000;
    let ch: &'static MpscChannel<u64, 64> = Box::leak(Box::new(MpscChannel::new()));
    ensure(ch.try_pop().is_none() && ch.len() == 0 && ch.pop_wait(pal, 1_000_000).is_none(), || "a new channel is not empty".to_string())?;
    for value in 0..64 {
        ensure(ch.try_push(value, None).is_ok(), || format!("a channel of 64 refused value {value}"))?;
    }
    ensure(ch.try_push(99, None) == Err(99) && ch.len() == 64, || "a full channel took one more value".to_string())?;
    for value in 0..64 {
        let got = ch.try_pop();
        ensure(got == Some(value), || format!("value {value} came out as {got:?}"))?;
    }
    let woken: &'static AtomicU32 = Box::leak(Box::new(AtomicU32::new(0)));
    let mut producers = Vec::new();
    for p in 0..PRODUCERS {
        producers.push(std::thread::spawn(move || {
            let mut full = 0u64;
            for i in 0..EACH {
                while ch.try_push(p << 32 | i, Some(woken)).is_err() {
                    full += 1;
                    std::thread::yield_now();
                }
            }
            full
        }));
    }
    let mut next = [0u64; PRODUCERS as usize];
    for n in 0..PRODUCERS * EACH {
        let Some(value) = ch.pop_wait(pal, 5_000_000_000) else { return Err(format!("value {n} of {} did not come in 5 s", PRODUCERS * EACH)) };
        let (p, i) = ((value >> 32) as usize, value & 0xffff_ffff);
        if p >= next.len() || i != next[p] {
            return Err(format!("value {n} is {i} of producer {p}, out of its order ({next:?} taken)"));
        }
        next[p] += 1;
    }
    let mut full = 0;
    for producer in producers {
        full += producer.join().map_err(|_| "a producer panicked".to_string())?;
    }
    ensure(ch.try_pop().is_none(), || "the channel holds a value nobody sent".to_string())?;
    let counted = woken.load(Ordering::SeqCst) as u64;
    ensure(counted == PRODUCERS * EACH, || format!("the extra word counted {counted} pushes of {}", PRODUCERS * EACH))?;
    Ok(format!("{} values from {PRODUCERS} threads in each one's order through 64 slots ({full} times full)", PRODUCERS * EACH))
}
}

#[cfg(target_arch = "x86_64")]
pub(super) use x86_desktop::{gpu_iso_main, gpu_wm_main, net_main, wm_main};
#[cfg(target_arch = "x86_64")]
use x86_desktop::{wait_until_frame, wm_settled_any_two_tiles, wm_settled_two_tiles, WmDomains, LIVE_PROBE, LIVE_V2_RGB};

/// A thread held to a folder names nothing outside it, by any spelling, and neither do the
/// threads it starts; a thread that is not held names everything.
fn fs_cap_blocks_outside_and_traversal() -> Result<String, String> {
    const ALLOWED: &str = "/apps/hostile/allowed.txt";
    const SECRET: &str = "/secret/key";
    const EACCES: i32 = 13;
    const ENOENT: i32 = 2;
    fn errno_of<T>(result: std::io::Result<T>) -> Option<i32> {
        result.err().and_then(|e| e.raw_os_error())
    }
    let secret_len = std::fs::read(SECRET).map_err(|e| format!("{SECRET} is not readable without a limit: {e}"))?.len();
    ensure(errno_of(std::fs::read("/apps/hostile_evil/x")) == Some(ENOENT), || "/apps/hostile_evil/x exists, or its lookup fails with something other than ENOENT".to_string())?;
    let held = std::thread::spawn(move || -> Result<usize, String> {
        shim::set_domain_fs_cap(Some("/apps/hostile/"));
        let mut buf = [0u8; 128];
        ensure(shim::current_domain_fs_cap(&mut buf) == Some("/apps/hostile"), || "the limit read back is not the one set".to_string())?;
        let allowed = std::fs::read(ALLOWED).map_err(|e| format!("{ALLOWED} is not readable inside the limit: {e}"))?.len();
        ensure(std::fs::read("/apps/hostile/./sub/../allowed.txt").is_ok_and(|bytes| bytes.len() == allowed), || "a path that stays inside the folder through `.` and `..` was refused".to_string())?;
        for outside in [SECRET, "/apps/hostile_evil/x", "/apps/hostile/../../secret/key", "/apps/hostile/../hostile_evil/x", "/apps", "/"] {
            let got = errno_of(std::fs::read(outside));
            ensure(got == Some(EACCES), || format!("reading {outside} inside the limit gave error {got:?}, not EACCES"))?;
        }
        let stat = errno_of(std::fs::metadata(SECRET));
        ensure(stat == Some(EACCES), || format!("a stat of {SECRET} inside the limit gave error {stat:?}"))?;
        let write = errno_of(std::fs::write("/tmp/outside-the-limit", b"x"));
        ensure(write == Some(EACCES), || format!("a write outside the limit gave error {write:?}"))?;
        // A thread started here starts with the same limit.
        let child = std::thread::spawn(move || (errno_of(std::fs::read(SECRET)), std::fs::read(ALLOWED).map(|bytes| bytes.len()).ok()));
        let (child_secret, child_allowed) = child.join().map_err(|_| "the child thread panicked".to_string())?;
        ensure(child_secret == Some(EACCES) && child_allowed == Some(allowed), || format!("a thread started inside the limit read the secret with error {child_secret:?} and the allowed file as {child_allowed:?}"))?;
        // The limit lifted, the same thread reads the file again.
        shim::set_domain_fs_cap(None);
        ensure(shim::current_domain_fs_cap(&mut buf).is_none(), || "a lifted limit is still read back".to_string())?;
        let lifted = std::fs::read(SECRET).map(|bytes| bytes.len()).ok();
        ensure(lifted == Some(secret_len), || format!("with the limit lifted {SECRET} reads as {lifted:?}"))?;
        Ok(allowed)
    });
    let allowed = held.join().map_err(|_| "the held thread panicked".to_string())??;
    let mut buf = [0u8; 128];
    ensure(shim::current_domain_fs_cap(&mut buf).is_none(), || "another thread's limit holds this thread".to_string())?;
    Ok(format!("inside /apps/hostile: {allowed} bytes readable, 6 outside paths and a child thread get EACCES"))
}

/// The child keeps its own reference after the parent clears its sink and closes the file.
fn console_sink_inheritance() -> Result<String, String> {
    use std::os::fd::AsRawFd;
    const PATH: &str = "/tmp/console-sink.log";
    let log = std::fs::File::create(PATH).map_err(|e| e.to_string())?;
    let before = shim::stdout_total();
    let (release, ready) = std::sync::mpsc::channel();
    let parent = std::thread::spawn(move || {
        shim::set_console_sink(Some(log.as_raw_fd()));
        println!("sink parent");
        let child = std::thread::spawn(move || {
            ready.recv().unwrap();
            println!("sink child stdout");
            eprintln!("sink child stderr");
        });
        shim::set_console_sink(None);
        drop(log);
        println!("kernel console restored");
        child
    });
    let child = parent.join().map_err(|_| "the sink parent panicked")?;
    release.send(()).map_err(|e| e.to_string())?;
    child.join().map_err(|_| "the sink child panicked")?;
    let log = std::fs::read_to_string(PATH).map_err(|e| e.to_string())?;
    std::fs::remove_file(PATH).map_err(|e| e.to_string())?;
    ensure(log == "sink parent\nsink child stdout\nsink child stderr\n", || format!("unexpected sink contents {log:?}"))?;
    let console = printed_since(before);
    ensure(console.contains("kernel console restored") && !console.contains("sink "), || format!("unexpected console output {console:?}"))?;
    Ok("stdout and stderr inherited, kernel console restored".into())
}

/// The channel hands values over in order, refuses one more than it holds, is empty when
/// everything was taken, and stays right over many wraps of its indices, with one thread on
/// each end.
fn spsc_ring_wrap_and_order(pal: &'static KernelPalTable) -> Result<String, String> {
    use ipc::IpcChannel;
    const N: u64 = 16;
    const SENT: u64 = 20_000;
    let ring: &'static IpcChannel<u64, 16> = Box::leak(Box::new(IpcChannel::new()));
    ensure(ring.try_pop().is_none() && ring.len() == 0, || "a new channel is not empty".to_string())?;
    ensure(ring.pop_wait(pal, 0).is_none() && ring.pop_wait(pal, 1_000_000).is_none(), || "a wait on an empty channel returned a value".to_string())?;
    for value in 0..N {
        ensure(ring.try_push(value).is_ok(), || format!("a channel of {N} refused value {value}"))?;
    }
    ensure(ring.try_push(99) == Err(99) && ring.len() == N as usize, || "a full channel took one more value, or did not hand it back".to_string())?;
    for value in 0..N {
        let got = ring.try_pop();
        ensure(got == Some(value), || format!("value {value} came out as {got:?}"))?;
    }
    ensure(ring.try_pop().is_none(), || "an emptied channel is not empty".to_string())?;
    // Bursts of every length up to the capacity, over a few thousand values: the indices
    // wrap the slots hundreds of times.
    let (mut put, mut taken) = (0u64, 0u64);
    while put < 5000 {
        let burst = put % N + 1;
        for _ in 0..burst {
            ensure(ring.try_push(put).is_ok(), || format!("the channel was full at value {put} with {} waiting", ring.len()))?;
            put += 1;
        }
        for _ in 0..burst {
            let got = ring.try_pop();
            ensure(got == Some(taken), || format!("value {taken} came out as {got:?}"))?;
            taken += 1;
        }
    }
    // One thread on each end: the producer runs ahead until the channel is full, the consumer
    // sleeps when it is empty.
    let producer = std::thread::spawn(move || {
        let mut refused = 0u64;
        for value in 0..SENT {
            while ring.try_push(value).is_err() {
                refused += 1;
                std::thread::yield_now();
            }
        }
        refused
    });
    for value in 0..SENT {
        let got = ring.pop_wait(pal, 5_000_000_000);
        if got != Some(value) {
            return Err(format!("with two threads value {value} came out as {got:?}"));
        }
    }
    let refused = producer.join().map_err(|_| "the producer panicked".to_string())?;
    ensure(ring.try_pop().is_none(), || "the channel holds a value nobody sent".to_string())?;
    Ok(format!("{} values in order through {N} slots, {SENT} of them between two threads ({refused} times full)", put + N + SENT))
}

/// glibc's `struct sigaction` on x86-64.
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    pad: i32,
    restorer: usize,
}

extern "C" {
    fn sigaction(signal: i32, new: *const SigAction, old: *mut SigAction) -> i32;
}

const SIGSEGV: i32 = 11;
const SA_SIGINFO: i32 = 4;
/// Program counter offset in Linux `ucontext_t`: `uc_mcontext.gregs[REG_RIP]` on x86-64,
/// `uc_mcontext.pc` on AArch64.
#[cfg(target_arch = "x86_64")]
const UCONTEXT_PC: usize = 40 + 16 * 8;
#[cfg(target_arch = "aarch64")]
const UCONTEXT_PC: usize = 440;

static PROBE_RESUME: AtomicU64 = AtomicU64::new(0);
static PROBE_FAULTS: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_probe_fault(_signal: i32, _info: *mut u8, context: *mut u8) {
    PROBE_FAULTS.fetch_add(1, Ordering::SeqCst);
    unsafe { (context.add(UCONTEXT_PC) as *mut u64).write(PROBE_RESUME.load(Ordering::SeqCst)) };
}

/// Whether storing a byte at `addr` raises a fault. The fault's handler resumes after the
/// store; the handlers that were installed (the compiler's own) are put back.
fn write_faults(addr: u64) -> bool {
    let probe = SigAction { handler: on_probe_fault as *const () as usize, mask: [0; 16], flags: SA_SIGINFO, pad: 0, restorer: 0 };
    let mut old = SigAction { handler: 0, mask: [0; 16], flags: 0, pad: 0, restorer: 0 };
    let before = PROBE_FAULTS.load(Ordering::SeqCst);
    unsafe {
        if sigaction(SIGSEGV, &probe, &mut old) != 0 {
            return false;
        }
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!(
            "lea {resume}, [rip + 2f]",
            "mov qword ptr [{slot}], {resume}",
            "mov byte ptr [{addr}], 0xcc",
            "2:",
            resume = out(reg) _,
            slot = in(reg) PROBE_RESUME.as_ptr(),
            addr = in(reg) addr,
            options(nostack),
        );
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!(
            "adr {resume}, 2f",
            "str {resume}, [{slot}]",
            "mov w9, #0xcc",
            "strb w9, [{addr}]",
            "2:",
            resume = out(reg) _,
            slot = in(reg) PROBE_RESUME.as_ptr(),
            addr = in(reg) addr,
            out("w9") _,
            options(nostack),
        );
        sigaction(SIGSEGV, &old, std::ptr::null_mut());
    }
    PROBE_FAULTS.load(Ordering::SeqCst) == before + 1
}

/// Remote desktop boot. Only the gate image carries the host-verification marker.
#[cfg(target_arch = "x86_64")]
pub(super) fn desklink_main(pal: &'static KernelPalTable) -> bool {
    match run_desklink(pal) {
        Ok(patch_us) => {
            println!("MAKEPADOS_SLICE2C_PASS: domains=6 desklink=ok h264_decoded=ok input_rt=ok patch_ms={} rt_no_ipi=ok", patch_us / 1000);
            true
        }
        Err(e) => { println!("[FAIL] s2c: {e}"); false }
    }
}

#[cfg(target_arch = "x86_64")]
fn run_desklink(pal: &'static KernelPalTable) -> Result<u32, String> {
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;

    ipc::init(pal)?;
    net_bridge::init(pal)?;
    wm_bridge::init(pal)?;
    let session = Arc::new(relax_compiler::Session::default());
    let mut rt = domains::build_desklink_unit(&session)?;
    ipc::reset();
    let (_net_base, net) = rt.spawn(rt.net, "makepad_net", "/apps/makepad_net")?;
    let mut clients = WmDomains { threads: Vec::new() };
    let mut patch_worker = None;
    let run = (|| {
        ensure(net_bridge::wait_registered(30_000), || "network domain failed to register its socket table".into())?;
        let verify = Path::new("/s2c/verify").exists();
        let host_done = if verify {
            let listener = TcpListener::bind(std::net::SocketAddr::from(([0, 0, 0, 0], 8090))).map_err(|e| format!("verification listener: {e}"))?;
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
            Some(listener)
        } else { None };
        for (krate, name, cap) in [
            (rt.wm, "makepad_wm", "/apps/makepad_wm"),
            (rt.live, "demo_live", "/apps/demo_live"),
            (rt.input, "demo_input", "/apps/demo_input"),
        ] {
            let (base, handle) = rt.spawn(krate, name, cap)?;
            clients.threads.push((name, base, handle));
            if krate == rt.live {
                wait_until_frame(30_000, "left tile", || wm_bridge::surface_count() == 1)?;
            }
        }
        if verify {
            wm_settled_two_tiles(30_000)?;
        } else {
            wm_settled_any_two_tiles(30_000)?;
        }
        let unit = domains::UnitPtr(&mut *rt.unit);
        let (reports, received) = std::sync::mpsc::channel();
        let mut seq = (pal.ota_patch_wait)(0, 0);
        patch_worker = Some(thread::Builder::new().name("patch_srv".into()).spawn(move || {
            let unit = unit;
            while !ipc::STOP_DOMAINS.load(Ordering::Acquire) {
                let report = patch_srv::wait_and_apply_one_patch(pal, unit.0, seq, -1);
                if ipc::STOP_DOMAINS.load(Ordering::Acquire) { break; }
                seq = (pal.ota_patch_wait)(seq, 0);
                if reports.send(report).is_err() { break; }
            }
        }).map_err(|e| format!("starting the patch service: {e}"))?);
        let (base, worker) = rt.spawn(rt.desklink, "desklink_srv", "/etc/fleet")?;
        clients.threads.push(("desklink_srv", base, worker));
        let mut measured = None;
        loop {
            if net.is_finished() || !clients.alive() || patch_worker.as_ref().unwrap().is_finished() {
                return Err("a desktop service ended".into());
            }
            if let Some(listener) = &host_done {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
                        let mut done = [0; 5];
                        stream.read_exact(&mut done).map_err(|e| e.to_string())?;
                        ensure(&done == b"done\n", || "unexpected verification message".into())?;
                        rt_core_untouched(pal, "through decoded desktop, input and live patch")?;
                        return measured.ok_or_else(|| "host finished before the live patch".into());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("host completion: {e}")),
                }
            }
            match received.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(stats)) => {
                    if verify && stats.path == domains::DEMO_LIVE_ROOT {
                        ensure(stats.patch_us < 50_000, || format!("patch took {} us", stats.patch_us))?;
                        wait_until_frame(10_000, "patched tile", || wm_bridge::composited_pixel(LIVE_PROBE.0, LIVE_PROBE.1) == Some(LIVE_V2_RGB))?;
                        measured = Some(stats.patch_us);
                        println!("[s2c] patched ok (patch_us={})", stats.patch_us);
                    }
                }
                Ok(Err(e)) if verify => return Err(e),
                Ok(Err(e)) => eprintln!("desklink: source patch refused: {e}"),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err("patch service disconnected".into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    // The patch service writes into the domains' code: it ends (within its 250 ms wait) before
    // their units are destroyed.
    ipc::stop_domains();
    let patch_joined = patch_worker.map(|w| w.join()).transpose();
    clients.threads.reverse(); // sessions and apps join before their compositor
    let stopped = clients.stop();
    let net_joined = net.join();
    // The detached banner listener still owns a network-domain entry; keep its code and statics.
    std::mem::forget(rt);
    let elapsed = run?;
    stopped?;
    patch_joined.map_err(|_| "patch service panicked")?;
    net_joined.map_err(|_| "network thread panicked")??;
    rt_core_untouched(pal, "after desktop shutdown")?;
    Ok(elapsed)
}
}
