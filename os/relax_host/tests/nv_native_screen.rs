//! Exercise native boot policy without an adapter, MMIO or firmware.
#![cfg(target_arch = "x86_64")]

#[path = "../src/nv_bridge/native_screen.rs"]
mod native_screen;

use makepad_hal::Id;
use makepad_os_core::abi::{FramebufferInfo, PciBar, PixelFormat, BOOT_FLAG_KVM};
use makepad_os_nv::{
    regs::{FirmwareAbiKind, GspAbiProfile, ABI_PROFILE_MOCK},
    surface::{Surface3d, SurfaceFormat, SwapChain},
    FirmwareMode, GpuPtr, NvError, ScanoutRefusal, ScanoutState,
};
use native_screen::{boot_mode, require_display_profile, require_latched, Front};
use std::collections::BTreeMap;

#[test]
fn compute_or_mock_abi_cannot_authorize_native_display() {
    let release = FirmwareAbiKind::SignedRelease { major: 1, minor: 2, patch: 3 };
    let compute = GspAbiProfile { kind: release, silicon_headers_locked: true, ..ABI_PROFILE_MOCK };
    let both = GspAbiProfile { disp_layout_locked: true, ..compute };
    assert!(require_display_profile(release, &[]).is_err());
    assert!(require_display_profile(release, &[compute]).is_err());
    assert!(require_display_profile(release, &[GspAbiProfile { silicon_headers_locked: false, ..both }]).is_err());
    for kind in [FirmwareAbiKind::MockBlackwell, FirmwareAbiKind::SignedUnknown] {
        assert!(require_display_profile(kind, &[GspAbiProfile { kind, ..both }]).is_err());
    }
    assert!(require_display_profile(release, &[both]).is_ok());
}

#[test]
fn framebuffer_includes_stride_padding_and_must_belong_to_bar_one() {
    let fb = FramebufferInfo {
        present: 1, format: PixelFormat::Bgrx8888 as u32, bpp: 32, phys_base: 0x3000,
        width: 3440, height: 1440, stride_pixels: 4096, size: 4096 * 1440 * 4,
    };
    let bar = PciBar { phys: 0x1000, size: fb.size + 0x2000, ..Default::default() };
    let mode = boot_mode(&fb, 0x1000, &bar).unwrap();
    assert_eq!(mode, FirmwareMode { w: 3440, h: 1440, format: SurfaceFormat::Bgra8 });
    assert!(boot_mode(&fb, 0, &bar).is_err());
    assert!(boot_mode(&fb, u64::MAX, &bar).is_err());
    assert!(boot_mode(&fb, 0x1000, &PciBar { size: bar.size - 1, ..bar }).is_err());
    for bad in [
        FramebufferInfo { size: fb.size - 1, ..fb },
        FramebufferInfo { stride_pixels: fb.width - 1, ..fb },
        FramebufferInfo { stride_pixels: u32::MAX, height: u32::MAX, ..fb },
        FramebufferInfo { format: 0, ..fb },
    ] {
        assert!(boot_mode(&bad, 0x1000, &bar).is_err());
    }
}

#[test]
fn only_the_matching_latched_native_front_admits_the_desktop() {
    let mode = FirmwareMode { w: 800, h: 600, format: SurfaceFormat::Bgra8 };
    let surface = Surface3d::color(GpuPtr(0x1000), mode.w, mode.h, mode.format).unwrap();
    let check = |surface, state, submitted, completed| require_latched(mode, Some(Front { surface, state, submitted, completed }));
    assert!(require_latched(mode, None).is_err());
    for state in [ScanoutState::Firmware, ScanoutState::Unavailable(ScanoutRefusal::Unconfirmed), ScanoutState::Unknown, ScanoutState::Degraded] {
        assert!(check(surface, state, 4, 4).is_err());
    }
    for (issued, done) in [(0, 0), (4, 3), (3, 4)] {
        assert!(check(surface, ScanoutState::Live, issued, done).is_err());
    }
    assert!(check(Surface3d { h: 599, ..surface }, ScanoutState::Live, 4, 4).is_err());
    assert!(check(Surface3d { pitch: 32, ..surface }, ScanoutState::Live, 4, 4).is_err());
    assert!(check(surface, ScanoutState::Live, 4, 4).is_ok());
}

// Exercise the bridge methods in native_screen with a real render swap
// chain and a controllable display semaphore. Count calls into the shared
// presenter, where a late or degraded flip could otherwise start a copy.
struct Pal { boot_flags: u32 }
struct Device { state: ScanoutState, done: u64 }
struct Swap { owner: u64, chain: SwapChain }
struct Presenter {
    state: ScanoutState,
    firmware_only: bool,
    gop_ready: bool,
    gop_queued: bool,
    copy_fence: u64,
    front_sent: u64,
    handback: Option<()>,
}

impl Device {
    fn poll_events(&mut self) -> Result<(), NvError> { Ok(()) }
    fn scanout_state(&self) -> ScanoutState { self.state }
    fn flip_completed(&self) -> u64 { self.done }
}

#[cfg(feature = "cpu-gop")]
fn cpu_gop_active() -> bool { false }

struct GpuBridgeState {
    pal: Pal,
    dev: Device,
    screen: Option<Presenter>,
    swaps: BTreeMap<u32, Swap>,
    selected: Option<u64>,
    held: Vec<u64>,
    copies: usize,
    fault: bool,
}

impl GpuBridgeState {
    fn new() -> Self {
        let surface = |ptr| Surface3d::color(GpuPtr(ptr), 800, 600, SurfaceFormat::Bgra8).unwrap();
        let mut chain = SwapChain::new(surface(0x1000), surface(0x400000)).unwrap();
        chain.commit(7).unwrap();
        Self {
            pal: Pal { boot_flags: 0 },
            dev: Device { state: ScanoutState::Live, done: 4 },
            screen: Some(Presenter {
                state: ScanoutState::Live, firmware_only: false, gop_ready: false,
                gop_queued: false, copy_fence: 0, front_sent: 4, handback: None,
            }),
            swaps: BTreeMap::from([(1, Swap { owner: 9, chain })]),
            selected: None, held: vec![4], copies: 0, fault: false,
        }
    }

    fn screen_window_owner(&self) -> Option<u64> { self.selected }

    fn select_screen_window_with_scratch(&mut self, owner: u64, window: Id, swap: Option<u32>, scratch: u32, beat: u64) -> Result<(), NvError> {
        assert!(self.selected.is_none());
        if swap.is_none() {
            self.selected = Some(owner);
            return Ok(());
        }
        assert_eq!((owner, window, swap, scratch, beat), (9, Id::new(1, 1), Some(1), 2, 16_666_667));
        assert!(self.swaps[&1].chain.front().is_some());
        if self.fault { return Err(NvError::NoDevice) }
        self.selected = Some(owner);
        self.screen.as_mut().unwrap().front_sent += 1;
        self.held.push(5);
        Ok(())
    }

    fn transfer_screen_window_with_scratch(&mut self, from: u64, owner: u64, window: Id, swap: Option<u32>, scratch: u32, beat: u64) -> Result<(), NvError> {
        assert_eq!(self.selected.take(), Some(from));
        self.select_screen_window_with_scratch(owner, window, swap, scratch, beat)
    }

    fn advance_window_scanout(&mut self, _: u64) -> Result<(), NvError> {
        if self.fault { return Err(NvError::NoDevice) }
        if self.dev.state != ScanoutState::Live || self.screen.as_ref().is_none_or(|s| self.dev.done < s.front_sent) {
            self.copies += 1;
        }
        self.held.retain(|seq| *seq >= self.dev.done);
        Ok(())
    }

    fn attach(&mut self, completed: u64) -> Result<bool, NvError> {
        self.handoff_screen_window(None, 9, Id::new(1, 1), Some((1, completed)), 2, 16_666_667)
    }
}

#[test]
fn hal_splash_can_select_early_and_transfer_its_reader_to_the_app() {
    let mut st = GpuBridgeState::new();
    st.pal.boot_flags = BOOT_FLAG_KVM;
    let win = Id::new(1, 1);
    assert!(st.handoff_screen_window(None, 8, win, None, 3, 16_666_667).unwrap());
    assert_eq!(st.selected, Some(8));
    st.swaps.get_mut(&1).unwrap().chain.poll(7);
    assert!(st.handoff_screen_window(Some(8), 9, win, Some((1, 7)), 2, 16_666_667).unwrap());
    assert_eq!(st.selected, Some(9));
    assert_eq!(st.held, [4, 5]);
}

#[test]
fn first_completed_swap_attaches_and_only_the_new_latch_releases_the_old_reader() {
    let mut st = GpuBridgeState::new();
    assert!(!st.attach(6).unwrap());
    assert_eq!(st.selected, None);
    assert_eq!(st.swaps[&1].chain.flips(), 0);
    assert!(st.attach(7).unwrap());
    assert_eq!(st.selected, Some(9));
    assert_eq!(st.swaps[&1].chain.flips(), 1);
    st.advance_hal_scanout(9).unwrap();
    assert_eq!(st.held, [4, 5]);
    st.dev.done = 5;
    st.advance_hal_scanout(9).unwrap();
    assert_eq!(st.held, [5]);
    assert_eq!(st.copies, 0);
}

#[test]
fn selection_and_later_present_failures_never_enter_copy_recovery() {
    let mut invalid = GpuBridgeState::new();
    invalid.dev.done = 0;
    assert!(invalid.attach(7).is_err());
    assert_eq!(invalid.selected, None);
    assert_eq!(invalid.copies, 0);
    let mut failed = GpuBridgeState::new();
    failed.fault = true;
    assert!(failed.attach(7).is_err());
    assert_eq!(failed.selected, None);
    assert_eq!(failed.copies, 0);
    for state in [ScanoutState::Degraded, ScanoutState::Unknown, ScanoutState::Firmware] {
        let mut st = GpuBridgeState::new();
        assert!(st.attach(7).unwrap());
        st.dev.state = state;
        assert!(st.advance_hal_scanout(9).is_err());
        assert_eq!(st.held, [4, 5]);
        assert_eq!(st.copies, 0);
    }
    let mut st = GpuBridgeState::new();
    assert!(st.attach(7).unwrap());
    st.dev.done = 5;
    st.fault = true;
    assert!(st.advance_hal_scanout(9).is_err());
    st.fault = false;
    st.screen.as_mut().unwrap().gop_queued = true;
    assert!(st.advance_hal_scanout(9).is_err());
    st.screen = None;
    assert!(st.advance_hal_scanout(9).is_err());
    assert_eq!(st.copies, 0);
    st.pal.boot_flags = BOOT_FLAG_KVM;
    st.advance_hal_scanout(9).unwrap();
    assert_eq!(st.copies, 1);
}
