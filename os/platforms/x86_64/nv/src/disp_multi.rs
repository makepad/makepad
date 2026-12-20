//! Multi-head direct scanout (Slice 2B-NV): up to `MAX_HEADS` heads, each the window the
//! firmware already shows on it, taken over the way Slice 6D takes over head 0.
//!
//! Head 0 is `NvDevice::scanout`, Slice 6D's own, untouched: `ensure_scanout` and its
//! siblings still make exactly the display roots, the window and the wake event (five RPCs,
//! four RM objects) when nothing else holds the roots. Heads 1.. are each a `disp::Scanout` of
//! their own, with their own window and event handles, pushbuffer, semaphore page, fence and
//! verdict (`ScanoutState`): a late flip, a stopped channel or an unplug on one head never
//! touches another.
//!
//! The display roots (`H_DISP_COMMON`, `H_DISP`) are shared. Whoever needs them first makes
//! them: head 0's own takeover (which keeps them, as in Slice 6D), or another head or a display
//! query (`disp_aux`), after which this module holds them for all. They are freed, children
//! first, when no head has a channel left (or by `release_all_scanouts` and `shutdown`).
//!
//! GB202 uses the active routes snapshotted at boot. Its windows share one
//! physical Core channel and keep their own release pages and flip counters.
//!
//! On the mock no core channel is ever made (D1): a mode switch is the core channel's work, refused until
//! Layer B locks GB202's core channel layout (`GspAbiProfile::disp_core_locked`). A head that
//! loses its sink gives its channel back; its firmware raster does not come back by itself, so
//! a head whose flip back did not latch is not taken over again.
#![forbid(unsafe_code)]

use crate::disp::{DispRoots, Scanout, H_DISP, H_DISP_COMMON, H_DISP_EVENT, H_DISP_WINDOW};
use crate::disp_aux::{connect_state, hotplug_state};
use crate::gsp_rpc::le32;
use crate::regs::{GspAbiProfile, NV04_DISPLAY_COMMON};
use crate::surface::Surface3d;
use crate::transport::NvTransport;
use crate::{FirmwareMode, NvDevice, NvError, ScanoutState, H_CLIENT, H_DEVICE};
use makepad_os_core::display_layout::{ConnectorKind, DisplayLayout};
use makepad_os_core::edid::DisplayMode;

pub const MAX_HEADS: usize = makepad_os_core::display_layout::MAX_HEADS;

/// The RM handles of heads 1.. (head 0 keeps Slice 6D's `H_DISP_WINDOW` and `H_DISP_EVENT`).
pub const H_DISP_WINDOW_EXTRA_BASE: u32 = 0xC1D0_0100; // heads 1..=3 -> 0xC1D0_0101..=0xC1D0_0103
pub const H_DISP_EVENT_EXTRA_BASE: u32 = 0xC1D0_0110; // heads 1..=3 -> 0xC1D0_0111..=0xC1D0_0113

pub const fn disp_window_handle(head: u8) -> u32 {
    if head == 0 { H_DISP_WINDOW } else { H_DISP_WINDOW_EXTRA_BASE + head as u32 }
}

pub const fn disp_event_handle(head: u8) -> u32 {
    if head == 0 { H_DISP_EVENT } else { H_DISP_EVENT_EXTRA_BASE + head as u32 }
}

/// The display id of the sink on `head`. [W] working layout: head `h` drives display id
/// `1 << h`; Layer B maps GB202's display ids (its OR/connector bits) to heads.
pub const fn head_display_id(head: u8) -> u32 {
    1 << head
}

const BAD_HEAD: NvError = NvError::InvalidArg("no such display head");

/// Heads 1.., the shared display roots, and what the sinks are (`DisplayLayout`).
pub(crate) struct MultiScanout<'a, T: NvTransport> {
    /// `heads[h - 1]` is head `h`'s scanout, made at its first use and kept: a head whose source
    /// is unknown stays so.
    pub(crate) heads: [Option<Scanout<'a, T>>; MAX_HEADS - 1],
    /// The head count `H_DISP` reported, while this holds the display roots for every head and
    /// query. None: no roots, or head 0's own channel holds them (Slice 6D).
    pub(crate) roots: Option<u32>,
    pub(crate) layout: DisplayLayout,
    /// Heads whose sink went: their channels go back one step each `poll_display_hotplug`.
    releasing: u8,
}

impl<T: NvTransport> MultiScanout<'_, T> {
    pub(crate) fn new() -> Self {
        MultiScanout { heads: std::array::from_fn(|_| None), roots: None, layout: DisplayLayout::empty(), releasing: 0 }
    }

    fn any_channel(&self) -> bool {
        self.heads.iter().flatten().any(|s| s.has_channel())
    }

    /// A new raster on `head` is the core channel's work, which this driver does not make
    /// before Layer B (D1).
    pub(crate) fn request_mode_switch(&mut self, abi: &GspAbiProfile, head: u8, _mode: &DisplayMode) -> Result<(), NvError> {
        if usize::from(head) >= MAX_HEADS {
            return Err(BAD_HEAD);
        }
        if !abi.disp_core_locked {
            return Err(NvError::InvalidArg("core channel modeset requires Layer B disp_core_locked"));
        }
        Err(NvError::InvalidArg("core channel modeset is not built before Layer B"))
    }
}

/// Head `head`'s scanout (made on first use).
fn head_of<'s, 'a, T: NvTransport>(zero: &'s mut Scanout<'a, T>, multi: &'s mut MultiScanout<'a, T>, head: u8) -> Result<&'s mut Scanout<'a, T>, NvError> {
    match usize::from(head) {
        0 => Ok(zero),
        h if h < MAX_HEADS => Ok(multi.heads[h - 1].get_or_insert_with(|| Scanout::for_head(head))),
        _ => Err(BAD_HEAD),
    }
}

impl<'a, T: NvTransport> NvDevice<'a, T> {
    fn head_ref(&self, head: u8) -> Result<Option<&Scanout<'a, T>>, NvError> {
        let m = self.mock()?;
        match usize::from(head) {
            0 => Ok(Some(&m.scanout)),
            h if h < MAX_HEADS => Ok(m.multi.heads[h - 1].as_ref()),
            _ => Err(BAD_HEAD),
        }
    }

    /// The display roots for every head and query: the ones head 0's channel made (they are
    /// shared from now on), or two new allocations. Their head count.
    pub(crate) fn acquire_disp_roots(&mut self) -> Result<u32, NvError> {
        let set = self.info.disp;
        let m = self.mock_mut()?;
        if let Some(n) = m.multi.roots {
            return Ok(n);
        }
        let n = match m.scanout.roots {
            Some(r) => r.num_heads,
            None => {
                let set = set.map_err(|_| NvError::InvalidArg("the GPU lists no display class set that scans out by address"))?;
                m.rpc.rm_alloc(H_CLIENT, H_DEVICE, H_DISP_COMMON, NV04_DISPLAY_COMMON, &[])?;
                match m.rpc.rm_alloc(H_CLIENT, H_DEVICE, H_DISP, set.root, &[0u8; 12]) {
                    Ok(r) if r.len() >= 4 => le32(&r, 0),
                    Ok(_) => 0,
                    Err(e) => {
                        let _ = m.rpc.rm_free(H_CLIENT, H_DEVICE, H_DISP_COMMON);
                        return Err(e);
                    }
                }
            }
        };
        m.scanout.roots = Some(DispRoots { num_heads: n, own: false });
        m.multi.roots = Some(n);
        Ok(n)
    }

    /// Frees the shared roots once no head has a channel; while head 0 still has its
    /// channel they go back to it, and its release frees them as in Slice 6D.
    pub(crate) fn gc_disp_roots(&mut self) -> Result<(), NvError> {
        let m = self.mock_mut()?;
        let Some(num_heads) = m.multi.roots else { return Ok(()) };
        if m.multi.any_channel() {
            return Ok(());
        }
        m.multi.roots = None;
        if m.scanout.has_channel() {
            m.scanout.roots = Some(DispRoots { num_heads, own: true });
            return Ok(());
        }
        m.scanout.roots = None;
        let root = m.rpc.rm_free(H_CLIENT, H_DEVICE, H_DISP);
        root.and(m.rpc.rm_free(H_CLIENT, H_DEVICE, H_DISP_COMMON))
    }

    /// `ensure_scanout_with_events` for `head`: the window the firmware shows on that head
    /// (`mode` is its raster). Head 0 is Slice 6D's call itself. Another head adds its window
    /// channel, its wake event when asked, and the control that finds its window (three RPCs
    /// once the roots are there). Refused with nothing of it left, and `head_scanout_state`
    /// says why.
    pub fn ensure_head_scanout(&mut self, head: u8, mode: FirmwareMode, wake_hint: bool) -> Result<(), NvError> {
        if head == 0 {
            return self.ensure_scanout_with_events(mode, wake_hint);
        }
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.with_head(head, |rt| rt.ensure_scanout(mode));
        }
        {
            let m = self.mock_mut()?;
            head_of(&mut m.scanout, &mut m.multi, head)?;
        }
        // A profile without a confirmed display layout is refused by `ensure` before any RPC.
        let roots = if self.abi.display_confirmed() && self.info.disp.is_ok() { Some(self.acquire_disp_roots()?) } else { None };
        let (tx, abi, disp) = (self.tx, self.abi, self.info.disp);
        let r = {
            let m = self.mock_mut()?;
            let s = head_of(&mut m.scanout, &mut m.multi, head)?;
            if !s.has_channel() {
                s.roots = roots.map(|num_heads| DispRoots { num_heads, own: false });
            }
            s.ensure(tx, &mut m.rpc, abi, disp, mode, wake_hint, &m.heap)
        };
        if r.is_err() {
            self.gc_disp_roots()?;
        }
        r
    }

    /// `try_flip` on `head`: never waits, `Ok(None)` while that head's last flip is unlatched.
    pub fn try_flip_head(&mut self, head: u8, s: &Surface3d) -> Result<Option<u64>, NvError> {
        match self.poll_head_scanout(head, Some(s))? {
            (ScanoutState::Firmware | ScanoutState::Live, _, seq) => Ok(seq),
            _ => Err(NvError::InvalidArg("the display is not accepting flips")),
        }
    }

    /// `poll_scanout` on `head`.
    pub fn poll_head_scanout(&mut self, head: u8, front: Option<&Surface3d>) -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        if head == 0 && matches!(self.backend, crate::DeviceBackend::Gb202(_)) {
            return self.poll_scanout(front);
        }
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.with_head(head, |rt| rt.poll_scanout(front));
        }
        let tx = self.tx;
        let m = self.mock_mut()?;
        head_of(&mut m.scanout, &mut m.multi, head)?.poll_flip(tx, &m.heap, front)
    }

    /// `flip_completed` of `head` (0 for a head never taken over).
    pub fn head_flip_completed(&self, head: u8) -> Result<u64, NvError> {
        if head == 0 && matches!(self.backend, crate::DeviceBackend::Gb202(_)) {
            return Ok(self.flip_completed());
        }
        if let crate::DeviceBackend::Gb202(rt) = &self.backend {
            return Ok(rt.head_progress(head)?.1);
        }
        Ok(self.head_ref(head)?.map_or(0, |s| s.completed()))
    }

    /// `scanout_state` of `head` (`Firmware` for a head never taken over).
    pub fn head_scanout_state(&self, head: u8) -> Result<ScanoutState, NvError> {
        if head == 0 && matches!(self.backend, crate::DeviceBackend::Gb202(_)) {
            return Ok(self.scanout_state());
        }
        if let crate::DeviceBackend::Gb202(rt) = &self.backend {
            return Ok(rt.head_progress(head)?.0);
        }
        Ok(self.head_ref(head)?.map_or(ScanoutState::Firmware, |s| s.state(self.tx)))
    }

    /// `release_scanout` for `head` alone: the other heads flip on. The roots go when it was
    /// the last channel. A teardown path: it waits for this head's flips as `release_scanout`
    /// does.
    pub fn release_head_scanout(&mut self, head: u8) -> Result<bool, NvError> {
        if head == 0 {
            return self.release_scanout();
        }
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.with_head(head, |rt| rt.release_scanout());
        }
        let tx = self.tx;
        let r = {
            let m = self.mock_mut()?;
            let r = head_of(&mut m.scanout, &mut m.multi, head)?.release(tx, &mut m.rpc);
            m.multi.releasing &= !(1 << head);
            r
        };
        self.gc_disp_roots().and(r)
    }

    /// Every head back to its firmware surface, then the display roots. True: every head's
    /// firmware surface is on its screen. `shutdown` calls it.
    pub fn release_all_scanouts(&mut self) -> Result<bool, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.release_all_scanouts();
        }
        let (mut restored, mut first) = (true, None);
        let tx = self.tx;
        {
            let m = self.mock_mut()?;
            let rpc = &mut m.rpc;
            for s in m.multi.heads.iter_mut().flatten().chain(std::iter::once(&mut m.scanout)) {
                match s.release(tx, rpc) {
                    Ok(r) => restored &= r,
                    Err(e) => {
                        first.get_or_insert(e);
                    }
                }
            }
            m.multi.releasing = 0;
        }
        if let Err(e) = self.gc_disp_roots() {
            first.get_or_insert(e);
        }
        first.map_or(Ok(restored), Err)
    }

    /// Takes the hot-plug latches and the connector state, reads the EDID of every sink that
    /// is new or was replugged, and brings `display_layout` up to date; a head whose sink went
    /// gives its window channel back without touching the other heads (one step a poll, never
    /// waiting on a flip). True when the layout changed. A few RPCs, plus an EDID fetch for
    /// each changed sink; the caller paces it (every 500 ms, or at a hot-plug event).
    pub fn poll_display_hotplug(&mut self) -> Result<bool, NvError> {
        self.display_queries()?;
        let (plugged, unplugged, connected) = {
            let m = self.mock_mut()?;
            let (p, u) = hotplug_state(&mut m.rpc)?;
            let c = connect_state(&mut m.rpc, (1 << MAX_HEADS) - 1)?;
            (p, u, c)
        };
        let mut changed = false;
        for head in 0..MAX_HEADS as u8 {
            let id = head_display_id(head);
            let known = self.mock()?.multi.layout.head(head).is_some();
            if connected & id != 0 && (!known || (plugged | unplugged) & id != 0) {
                // A sink whose EDID cannot be read yet is tried again at the next poll.
                if let Ok(edid) = self.read_display_edid(id) {
                    changed |= self.mock_mut()?.multi.layout.apply_hotplug(head, id, ConnectorKind::DisplayPort, Some(&edid));
                }
            } else if connected & id == 0 && known {
                changed |= self.mock_mut()?.multi.layout.apply_hotplug(head, id, ConnectorKind::DisplayPort, None);
                if self.head_ref(head)?.is_some_and(|s| s.has_channel()) {
                    self.mock_mut()?.multi.releasing |= 1 << head;
                }
            }
        }
        self.step_head_releases()?;
        Ok(changed)
    }

    /// One `poll_release` step of each head that lost its sink.
    fn step_head_releases(&mut self) -> Result<(), NvError> {
        let mut first = None;
        let tx = self.tx;
        for head in 0..MAX_HEADS as u8 {
            if self.mock()?.multi.releasing & 1 << head == 0 {
                continue;
            }
            let r = {
                let m = self.mock_mut()?;
                let r = head_of(&mut m.scanout, &mut m.multi, head)?.poll_release(tx, &mut m.rpc);
                if !matches!(r, Ok(None)) {
                    m.multi.releasing &= !(1 << head);
                }
                r
            };
            if let Err(e) = r {
                first.get_or_insert(e);
            }
        }
        let gc = self.gc_disp_roots();
        first.map_or(gc, Err)
    }

    /// The sinks on the heads as the last `poll_display_hotplug` found them.
    pub fn display_layout(&self) -> &DisplayLayout {
        match &self.backend {
            crate::DeviceBackend::Mock(m) => &m.multi.layout,
            crate::DeviceBackend::Gb202(rt) => rt.display_layout(),
        }
    }

    /// A new raster on `head`: refused until Layer B confirms the core channel
    /// (`GspAbiProfile::disp_core_locked`); no RPC is sent.
    pub fn request_head_mode_switch(&mut self, head: u8, mode: &DisplayMode) -> Result<(), NvError> {
        let abi = self.abi;
        self.mock_mut()?.multi.request_mode_switch(abi, head, mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_disp::rig::Rig;
    use crate::regs::ABI_PROFILE_MOCK;

    #[test]
    fn head_handles_are_disjoint_and_mode_switch_needs_core_lock() {
        let mut all: Vec<u32> = (0..MAX_HEADS as u8).flat_map(|h| [disp_window_handle(h), disp_event_handle(h)]).collect();
        all.extend([H_DISP_COMMON, H_DISP, crate::H_NVENC, crate::H_3D]);
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n, "no two display objects, NVENC or 3D share an RM handle");
        assert_eq!((disp_window_handle(0), disp_event_handle(0), disp_window_handle(3), disp_event_handle(3)), (H_DISP_WINDOW, H_DISP_EVENT, 0xC1D0_0103, 0xC1D0_0113));

        let rig = Rig::new(0);
        let mut dev = rig.boot();
        let rpcs = rig.tx.with_hw(|hw, _| hw.stats.rpcs);
        let mode = DisplayMode { hactive: 64, vactive: 32, ..DisplayMode::default() };
        assert!(!ABI_PROFILE_MOCK.disp_core_locked);
        assert_eq!(dev.request_head_mode_switch(1, &mode), Err(NvError::InvalidArg("core channel modeset requires Layer B disp_core_locked")));
        assert_eq!(dev.request_head_mode_switch(MAX_HEADS as u8, &mode), Err(BAD_HEAD));
        assert!(matches!(dev.ensure_head_scanout(MAX_HEADS as u8, rig.mode(), false), Err(NvError::InvalidArg(_))));
        assert_eq!((rig.tx.with_hw(|hw, _| hw.stats.rpcs), rig.stats().core_allocs), (rpcs, 0), "no RPC and never a core channel");
        rig.finish(dev);
    }
}
