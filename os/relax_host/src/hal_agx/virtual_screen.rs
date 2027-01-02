// SPDX-License-Identifier: MIT OR Apache-2.0
//! The virtual desktop: a swapchain of its own in contiguous RAM, on a clock of its own.
//!
//! While it is up the desktop draws there, and each finished frame is the encoder's next source.
//! The monitor is a viewer: it gets a scaled copy of the newest frame whenever it has a free
//! buffer (`VirtualPanels::Mirror`), or one black picture and then nothing (`Off`).
#![forbid(unsafe_code)]

use super::*;
use super::device::ScreenPages;
use apple_agx::apple9::Apple9Background;
use makepad_hal::direct::{fit_render_size, VirtualDisplay, VirtualPanels};

/// The largest desktop drawn: the size the video encoder is opened and proven at. A larger
/// request is drawn scaled down, aspect kept.
pub(super) const SCREEN_MAX: [u32; 2] = [3840, 2400];
/// The newest, and two for frames in flight. An older one the encoder still reads leaves one.
const SCREEN_BUFFERS: usize = 3;
const SCREEN_STRIDE_ALIGN: u32 = 64;

pub(super) struct VirtualScreen {
    pub asked: VirtualDisplay,
    /// The session that asked for it, and takes it down when it closes.
    pub owner: u32,
    pub buffers: Vec<AgxFramebuffer>,
    pages: Vec<ScreenPages>,
}

/// A replaced screen, until the passes published before `stamp` and the encoder are done with it.
pub(super) struct RetiredScreen { screen: VirtualScreen, stamp: u32 }

pub(super) struct ScreenChange {
    /// The `(session, request, tag)` owed an answer.
    pub asked: Option<(u32, u64, u32)>,
    pub owner: u32,
    pub to: Option<VirtualDisplay>,
}

/// What the monitor is still to be shown while the desktop is virtual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MonitorPicture { Desktop, Black }

/// The virtual screen's VSync grid: when it started on the HAL clock, 0 without one.
pub(super) type ScreenEpoch = Arc<AtomicU64>;

/// The clock the desktop beats on: the virtual screen's while it is up, else the display's.
pub(super) fn vsync_clock(epoch: ScreenEpoch, display: Option<VsyncClock>) -> VsyncClock {
    Arc::new(move || match epoch.load(Ordering::Acquire) {
        0 => display.as_ref().and_then(|clock| clock()),
        start => {
            let ticks = clock_ns().saturating_sub(start) / display_period_ns();
            Some((ticks + 1, start + ticks * display_period_ns()))
        }
    })
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Core<M,R,T,S> {
    /// The swapchain the desktop draws.
    pub(super) fn drawn(&self) -> &[AgxFramebuffer] {
        self.screen.as_ref().map_or(&self.buffers, |s| &s.buffers)
    }

    /// How many frames of the desktop hold a buffer at once. The display hands out one at a time.
    pub(super) fn frame_depth(&self) -> usize { if self.screen.is_some() { SCREEN_BUFFERS - 1 } else { 1 } }

    /// The buffers of [`Self::drawn`] whose frames have not been presented, oldest first.
    pub(super) fn held_buffers(&self) -> impl Iterator<Item = usize> + '_ {
        self.finishing.iter().filter_map(|f| match f { Finishing::Frame { scanout, .. } => *scanout, _ => None })
    }

    /// The virtual display as last asked for, whether or not the switch has happened.
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn wanted_screen(&self) -> Option<VirtualDisplay> {
        self.screen_change.as_ref().map_or_else(|| self.screen.as_ref().map(|s| s.asked), |c| c.to)
    }

    /// The newest request wins: one still waiting is answered and never drawn.
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn change_screen(&mut self, change: ScreenChange) {
        if let Some((sid, req, tag)) = self.screen_change.replace(change).and_then(|old| old.asked) {
            self.done.push(Done::Display { sid, req, tag, refused: None });
        }
    }

    /// The boot's first frame goes to the display: it ends the splash there.
    pub(super) fn screen_change_due(&self) -> bool {
        self.screen_change.is_some() && !ON_APP_FIRST_FRAME_ARMED.load(Ordering::Acquire)
    }

    /// Switches between two frames of the desktop. Other passes go on: what they draw does not move.
    pub(super) fn step_screen_change(&mut self) -> Result<(), String> {
        let drawing = self.acquired.is_some() || self.held_buffers().next().is_some();
        if drawing || !self.screen_change_due() { return Ok(()); }
        let Some(ScreenChange { asked, owner, to }) = self.screen_change.take() else { return Ok(()) };
        let size = to.map(|v| fit_render_size([v.width, v.height], SCREEN_MAX));
        let keep = size.is_some() && self.screen.as_ref().map(|s| [s.buffers[0].width, s.buffers[0].height]) == size;
        let opened = match (to, size) {
            (Some(v), Some(size)) if !keep => self.open_screen(v, owner, size).map(Some),
            _ => Ok(None),
        };
        let refused = match opened {
            Ok(next) => { self.show_screen(to, owner, next, keep)?; None }
            Err(e) => Some(e),
        };
        if let Some((sid, req, tag)) = asked { self.done.push(Done::Display { sid, req, tag, refused }); }
        Ok(())
    }

    fn show_screen(&mut self, to: Option<VirtualDisplay>, owner: u32, next: Option<VirtualScreen>, keep: bool) -> Result<(), String> {
        let was = self.screen.as_ref().map(|s| s.asked.panels);
        if was.is_none() { self.panel_period_ns = display_period_ns(); }
        if !keep {
            let surface = next.as_ref().map_or(self.buffers[0], |s| s.buffers[0]).surface()?;
            if (surface.width(), surface.height()) != (self.display.width(), self.display.height()) {
                self.drop_passes(|_, _, pass| pass.window)?;
            }
            let stamp = self.device.last_stamp();
            if let Some(screen) = std::mem::replace(&mut self.screen, next) { self.retired_screens.push(RetiredScreen { screen, stamp }); }
            self.display = surface;
            (self.front, self.front_owner) = (None, None);
        }
        match to {
            Some(v) => {
                if let Some(screen) = &mut self.screen { (screen.asked, screen.owner) = (v, owner); }
                set_display_period_ns(1_000_000_000_000 / u64::from(v.refresh_mhz));
                self.screen_epoch.store(clock_ns().max(1), Ordering::Release);
            }
            None => {
                self.screen_epoch.store(0, Ordering::Release);
                set_display_period_ns(self.panel_period_ns);
            }
        }
        self.monitor_owed = match to.map(|v| v.panels) {
            Some(VirtualPanels::Off) if was != Some(VirtualPanels::Off) => Some(MonitorPicture::Black),
            Some(VirtualPanels::Mirror) if self.front.is_some() => Some(MonitorPicture::Desktop),
            _ => None,
        };
        self.screen_changes += 1;
        self.monitor_changed = true;
        Ok(())
    }

    fn open_screen(&mut self, asked: VirtualDisplay, owner: u32, [width, height]: [u32; 2]) -> Result<VirtualScreen, String> {
        let stride = (width * 4).next_multiple_of(SCREEN_STRIDE_ALIGN);
        let bytes = (u64::from(stride) * u64::from(height)).next_multiple_of(UAT_PAGE_SIZE);
        // The allocator rounds to powers of two: one block for all buffers wastes the least.
        let mut pages = Vec::new();
        if let Ok(block) = self.device.alloc_screen(bytes * SCREEN_BUFFERS as u64) { pages.push(block); }
        let apart = pages.is_empty();
        while apart && pages.len() < SCREEN_BUFFERS {
            match self.device.alloc_screen(bytes) {
                Ok(block) => pages.push(block),
                Err(e) => {
                    for block in pages { self.device.free_screen(block)?; }
                    return Err(format!("no memory for a {width}x{height} virtual display: {e}"));
                }
            }
        }
        let buffers = (0..SCREEN_BUFFERS).map(|i| {
            let (block, at) = if apart { (&pages[i], 0) } else { (&pages[0], i as u64 * bytes) };
            AgxFramebuffer { pa: block.pa + at, gpu_va: block.range.va + at, width, height, stride, format: PixelFormat::B8G8R8A8Unorm }
        }).collect();
        Ok(VirtualScreen { asked, owner, buffers, pages })
    }

    /// Frees each replaced screen once nothing draws, copies or encodes from it.
    pub(super) fn free_retired_screens(&mut self) -> Result<(), String> {
        let mut i = 0;
        while let Some(old) = self.retired_screens.get(i) {
            if self.device.stamp_retired(old.stamp) && encoder_done(&old.screen) {
                for block in self.retired_screens.swap_remove(i).screen.pages { self.device.free_screen(block)?; }
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// Frees every screen of a device that has shut down.
    pub(super) fn close_screens(&mut self) -> Result<(), String> {
        self.screen_epoch.store(0, Ordering::Release);
        for screen in self.screen.take().into_iter().chain(self.retired_screens.drain(..).map(|r| r.screen)) {
            // A read in flight lasts one encoded frame at most.
            for _ in 0..200 {
                if encoder_done(&screen) { break; }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            if !encoder_done(&screen) { return Err("the encoder still reads a virtual display".into()); }
            for block in screen.pages { self.device.free_screen(block)?; }
        }
        Ok(())
    }

    /// A buffer for the desktop's next frame, if one is free.
    pub(super) fn acquire(&mut self) -> Result<Option<usize>, String> {
        if let Some(screen) = &self.screen {
            let copied = |i| self.finishing.iter().any(|f| matches!(f, Finishing::Monitor { source, .. } if *source == Some(i)));
            return Ok((0..screen.buffers.len()).find(|&i| self.front != Some(i) && !copied(i) && self.held_buffers().all(|h| h != i)
                && SCANOUT.try_draw(screen.buffers[i].pa)));
        }
        self.acquire_display()
    }

    fn acquire_display(&mut self) -> Result<Option<usize>, String> {
        let Some(i) = self.scanout.acquire()? else { return Ok(None) };
        let fb = self.buffers.get(i).ok_or("invalid AGX scanout buffer index")?;
        if SCANOUT.try_draw(fb.pa) { return Ok(Some(i)); }
        self.scanout.release(i);
        Ok(None)
    }

    /// Hands back a buffer of the desktop's that will not be shown.
    pub(super) fn give_back(&mut self, i: usize) {
        if self.screen.is_none() { self.scanout.release(i); }
    }

    /// Draws what the monitor is owed, if it has a buffer free. The desktop never waits for it.
    pub(super) fn show_on_monitor(&mut self) -> Result<(), String> {
        // Without a monitor the display's buffers are nobody's to look at.
        if self.monitor.is_none() { self.monitor_owed = None; }
        let Some(picture) = self.monitor_owed else { return Ok(()) };
        if self.finishing.iter().any(|f| matches!(f, Finishing::Monitor { .. })) { return Ok(()); }
        let source = self.front.filter(|_| picture == MonitorPicture::Desktop);
        let background = match source {
            Some(i) => Apple9Background::Image(self.drawn()[i].surface()?),
            None => Apple9Background::Clear([0., 0., 0., 1.]),
        };
        let Some(i) = self.acquire_display()? else { return Ok(()) };
        let submitted = self.buffers[i].surface().and_then(|target| {
            let mut pass = pass::fill(&mut self.device, &target, background)?;
            let stamp = self.device.submit(&mut pass, None, makepad_hal::session::HOST, 0)?;
            if let Submitted::Stamp(stamp) = stamp { return Ok(Some(stamp)); }
            self.device.recycle(pass.take_chunks())?;
            Ok(None)
        });
        match submitted {
            Ok(Some(stamp)) => {
                self.monitor_owed = None;
                self.finishing.push_back(Finishing::Monitor { stamp, scanout: i, source });
            }
            Ok(None) => self.scanout.release(i),
            Err(e) => { self.scanout.release(i); return Err(e); }
        }
        Ok(())
    }
}

/// Withdraws a screen from the encoder. True once it reads none of its buffers.
fn encoder_done(screen: &VirtualScreen) -> bool {
    screen.buffers.iter().fold(true, |done, fb| SCANOUT.try_draw(fb.pa) && done)
}

#[cfg(test)]
#[path = "virtual_screen_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "recover_tests.rs"]
mod recover_tests;
