// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the device's pictures are for: the monitor, or a virtual display of any size and rate
//! (a remote viewer's window) while the monitor is black.
//!
//! `set_output` switches between them one step at a time and never waits: it answers `true`
//! once the display and the encoder read nothing of the output before, so the caller frees those
//! surfaces and presents pictures of the new size. Flip numbers grow across every switch.
#![forbid(unsafe_code)]

use crate::disp::{FirmwareMode, ScanoutState};
use crate::nvenc_gb202::{Gb202NvencMemoryPlan, MAX_FPS, MAX_MACROBLOCKS, MIN_FPS};
use crate::surface::{Surface3d, SurfaceFormat, SwapChain, SWAP_BUFS};
use crate::{DeviceBackend, DomainChannelId, GpuPtr, NvDevice, NvError, NvTransport};

const MIN_VIRTUAL_DIM: u32 = 64;
const MAX_VIRTUAL_DIM: u32 = 4096;
const SURFACE_ALIGN: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputMode {
    /// The monitor, at the mode it is driven in.
    #[default]
    Physical,
    /// `w` x `h` pictures `refresh_mhz / 1000` times a second, on no monitor.
    Virtual { w: u32, h: u32, refresh_mhz: u32 },
}

impl OutputMode {
    /// The virtual display closest to what a viewer asks for that can be drawn and encoded: 64 to
    /// 4096 pixels a side, at most 4096x2304 of them (a larger window keeps its shape), 24 to 240
    /// Hz. Pictures are converted 4 columns and 2 rows at a time.
    pub fn fitting(w: u32, h: u32, refresh_mhz: u32) -> OutputMode {
        let (mut w, mut h) = (w.max(1), h.max(1));
        let pixels = u64::from(MAX_MACROBLOCKS) * 256;
        let within = |w: u32, h: u32| w <= MAX_VIRTUAL_DIM && h <= MAX_VIRTUAL_DIM
            && u64::from(w.next_multiple_of(16)) * u64::from(h.next_multiple_of(16)) <= pixels;
        if !within(w, h) {
            let (fw, fh) = (f64::from(w), f64::from(h));
            let side = f64::from(MAX_VIRTUAL_DIM);
            let scale = (side / fw).min(side / fh).min((pixels as f64 / (fw * fh)).sqrt());
            (w, h) = ((fw * scale) as u32, (fh * scale) as u32);
            while !within(w, h) {
                (w, h) = (w - w.div_ceil(256), h - h.div_ceil(256));
            }
        }
        let (w, h) = ((w & !3).max(MIN_VIRTUAL_DIM), (h & !1).max(MIN_VIRTUAL_DIM));
        OutputMode::Virtual { w, h, refresh_mhz: refresh_mhz.clamp(MIN_FPS * 1000, MAX_FPS * 1000) }
    }

    fn validate(self) -> Result<(), NvError> {
        let OutputMode::Virtual { w, h, refresh_mhz } = self else { return Ok(()) };
        if w.min(h) < MIN_VIRTUAL_DIM || !(MIN_FPS * 1000..=MAX_FPS * 1000).contains(&refresh_mhz) {
            return Err(NvError::InvalidArg("a virtual display under 64 pixels or outside 24 to 240 Hz"));
        }
        Gb202NvencMemoryPlan::new(w, h).map(|_| ())
    }
}

/// A virtual display's vertical blanks: a beat of the device's clock, kept from switch to switch
/// of its size so that a resize does not stall the pictures.
#[derive(Clone, Copy, Debug)]
struct Beat {
    origin_ns: u64,
    interval_ns: u64,
}

impl Beat {
    fn new(origin_ns: u64, refresh_mhz: u32) -> Beat {
        Beat { origin_ns, interval_ns: (1_000_000_000_000 + u64::from(refresh_mhz) / 2) / u64::from(refresh_mhz) }
    }

    fn next_after(self, now_ns: u64) -> u64 {
        let beats = now_ns.saturating_sub(self.origin_ns) / self.interval_ns;
        self.origin_ns + (beats + 1) * self.interval_ns
    }
}

/// The black surface the monitor shows while the output is virtual.
#[derive(Clone, Copy, Debug)]
struct Cover {
    surface: Surface3d,
    /// The clear, and the display's number of the flip to it once that was taken.
    cleared: u64,
    flip: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    mode: OutputMode,
    goal: Option<OutputMode>,
    /// The monitor's mode, from `ensure_scanout`.
    monitor: Option<FirmwareMode>,
    cover: Option<Cover>,
    beat: Option<Beat>,
    /// A virtual display's flips. The monitor's own count follows `offset` behind.
    submitted: u64,
    completed: u64,
    latch_ns: u64,
    offset: u64,
}

impl<T: NvTransport> NvDevice<'_, T> {
    /// Presenter storage at startup and on every change of output size. Each
    /// image is independently mapped so its lifetime matches the display reader.
    pub fn alloc_scanout_chain(&mut self, channel: DomainChannelId, mode: FirmwareMode) -> Result<SwapChain<SWAP_BUFS>, NvError> {
        if crate::disp::window_format(mode.format).is_none() {
            return Err(NvError::InvalidArg("unsupported scanout format"));
        }
        let shape = Surface3d::color_blocklinear(GpuPtr(0), mode.w, mode.h, mode.format)?;
        let bytes = shape.byte_len().next_multiple_of(SURFACE_ALIGN);
        let mut buffers = [shape; SWAP_BUFS];
        for i in 0..SWAP_BUFS {
            let allocation = self.alloc_surface_vram(bytes, SURFACE_ALIGN).and_then(|ptr| {
                if let Err(error) = self.map_domain_vram(channel, ptr, bytes, true) {
                    self.free_vram(ptr)?;
                    return Err(error);
                }
                Ok(ptr)
            });
            match allocation {
                Ok(ptr) => buffers[i].ptr = ptr,
                Err(error) => {
                    self.free_scanout_surfaces(channel, &buffers[..i])?;
                    return Err(error);
                }
            }
        }
        SwapChain::from_buffers(buffers)
    }

    /// The caller has retired all display and render readers of this chain.
    pub fn free_scanout_chain(&mut self, channel: DomainChannelId, chain: SwapChain<SWAP_BUFS>) -> Result<(), NvError> {
        self.free_scanout_surfaces(channel, chain.buffers())
    }

    fn free_scanout_surfaces(&mut self, channel: DomainChannelId, surfaces: &[Surface3d]) -> Result<(), NvError> {
        let mut result = Ok(());
        for s in surfaces {
            let bytes = s.byte_len().next_multiple_of(SURFACE_ALIGN);
            let free = self.unmap_domain_vram(channel, s.ptr, bytes).and_then(|()| self.free_vram(s.ptr));
            result = result.and(free);
        }
        result
    }

    fn display_poll(&mut self, front: Option<&Surface3d>) -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => rt.poll_scanout(front),
            DeviceBackend::Mock(m) => m.scanout.poll_flip(self.tx, &m.heap, front),
        }
    }

    fn display_completed(&self) -> u64 {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.flip_completed(),
            DeviceBackend::Mock(m) => m.scanout.completed(),
        }
    }

    fn display_interval_ns(&self) -> Option<u64> {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.scanout_interval_ns(),
            DeviceBackend::Mock(_) => None,
        }
    }

    fn display_state(&self) -> ScanoutState {
        match &self.backend {
            DeviceBackend::Gb202(rt) => rt.scanout_state(),
            DeviceBackend::Mock(m) => m.scanout.state(self.tx),
        }
    }

    /// What the pictures are for now.
    pub fn output(&self) -> OutputMode {
        self.output.mode
    }

    /// The size of the pictures `poll_scanout` takes, once a scanout is set up.
    pub fn output_size(&self) -> Option<(u32, u32)> {
        self.output_size_for(self.output.mode)
    }

    /// The presenter prepares its new buffers before the display changes readers.
    pub fn output_size_for(&self, mode: OutputMode) -> Option<(u32, u32)> {
        match mode {
            OutputMode::Physical => self.output.monitor.map(|m| (m.w, m.h)),
            OutputMode::Virtual { w, h, .. } => Some((w, h)),
        }
    }

    /// Takes one step towards `mode`. `Ok(true)`: it is the output, and nothing of the one before
    /// is read any more. `Ok(false)`: call again (with every `poll_scanout` the step is taken too);
    /// meanwhile no picture is taken to show or to encode. On an error the output stays what it
    /// was. After a switch to `Physical` the monitor is black until it gets its first picture.
    pub fn set_output(&mut self, mode: OutputMode) -> Result<bool, NvError> {
        mode.validate()?;
        self.output.goal = (mode != self.output.mode).then_some(mode);
        self.advance_output()?;
        Ok(self.output.goal.is_none())
    }

    fn advance_output(&mut self) -> Result<(), NvError> {
        let Some(goal) = self.output.goal else { return self.drop_cover() };
        if self.nvenc_reading() {
            return Ok(());
        }
        if let OutputMode::Physical = self.output.mode {
            match self.cover_monitor() {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(err) => {
                    self.output.goal = None;
                    return Err(err);
                }
            }
            self.output.submitted = self.display_completed() + self.output.offset;
        }
        self.output.completed = self.output.submitted;
        match goal {
            // The monitor's count goes on where the virtual display's ended.
            OutputMode::Physical => self.output.offset = self.output.submitted - self.display_completed(),
            OutputMode::Virtual { refresh_mhz, .. } => {
                let origin = self.output.beat.map_or_else(|| self.tx.monotonic_ns(), |beat| beat.origin_ns);
                self.output.beat = Some(Beat::new(origin, refresh_mhz));
            }
        }
        (self.output.mode, self.output.goal) = (goal, None);
        Ok(())
    }

    /// Puts a black surface on the monitor in place of the caller's. True once it is there, or
    /// when the display never left the firmware's surface.
    fn cover_monitor(&mut self) -> Result<bool, NvError> {
        let (state, done, _) = self.display_poll(None)?;
        let Some(monitor) = self.output.monitor.filter(|_| state != ScanoutState::Firmware) else { return Ok(true) };
        if state != ScanoutState::Live {
            return Err(NvError::InvalidArg("the display still reads the surfaces it was given"));
        }
        let cover = match self.output.cover {
            // A cover a later flip took off the screen is a new one's memory.
            Some(Cover { flip: Some(n), .. }) if done > n => {
                self.drop_cover()?;
                return self.cover_monitor();
            }
            Some(cover) => cover,
            None => {
                let mut surface = Surface3d::color_blocklinear(GpuPtr(0), monitor.w, monitor.h, monitor.format)?;
                let bytes = surface.byte_len().next_multiple_of(SURFACE_ALIGN);
                let words = u32::try_from(bytes / 4).map_err(|_| NvError::InvalidArg("monitor cover too large"))?;
                let ptr = self.alloc_surface_vram(bytes, SURFACE_ALIGN)?;
                surface.ptr = ptr;
                let built = self.memset32(ptr, 0, words).map(|cleared| Cover { surface, cleared, flip: None });
                match built {
                    Ok(cover) => *self.output.cover.insert(cover),
                    Err(err) => {
                        self.free_vram(ptr)?;
                        return Err(err);
                    }
                }
            }
        };
        if cover.flip.is_none() && self.completed_fence() >= cover.cleared {
            let (_, _, flip) = self.display_poll(Some(&cover.surface))?;
            self.output.cover = Some(Cover { flip, ..cover });
        }
        Ok(cover.flip.is_some_and(|n| done >= n))
    }

    /// Frees the cover once a flip of the caller's has replaced it, or if it was never shown.
    fn drop_cover(&mut self) -> Result<(), NvError> {
        let Some(cover) = self.output.cover.filter(|_| self.output.mode == OutputMode::Physical) else { return Ok(()) };
        let unread = match cover.flip {
            Some(n) => self.display_completed() > n,
            None => self.completed_fence() >= cover.cleared,
        };
        if unread {
            self.output.cover = None;
            self.free_vram(cover.surface.ptr)?;
        }
        Ok(())
    }

    /// After the display gave the screen back to the firmware (`restored`), or may still read it.
    pub(crate) fn output_released(&mut self, restored: bool) -> Result<(), NvError> {
        if let OutputMode::Virtual { .. } = self.output.mode {
            self.output.offset = self.output.submitted - self.display_completed().min(self.output.submitted);
        }
        (self.output.mode, self.output.goal) = (OutputMode::Physical, None);
        match self.output.cover.take() {
            Some(cover) if restored => self.free_vram(cover.surface.ptr),
            _ => Ok(()),
        }
    }

    pub(crate) fn output_monitor(&mut self, mode: FirmwareMode) {
        self.output.monitor = Some(mode);
    }

    /// No picture is taken while the output changes.
    pub(crate) fn output_settled(&self) -> bool {
        self.output.goal.is_none()
    }

    /// Physical GB202 can queue an unfinished render. Other outputs need
    /// CPU-visible completion before they may read the surface.
    pub fn poll_rendered_scanout(&mut self, front: &Surface3d, channel: DomainChannelId, fence: u64)
        -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        if self.output_settled() && self.output.mode == OutputMode::Physical {
            if let DeviceBackend::Gb202(rt) = &mut self.backend {
                let (state, done, issued) = rt.poll_scanout_after(Some(front), Some((channel, fence)))?;
                let offset = self.output.offset;
                return Ok((state, done + offset, issued.map(|seq| seq + offset)));
            }
        }
        let ready = self.domain_completed_fence(channel)? >= fence;
        self.poll_scanout(ready.then_some(front))
    }

    /// Samples the reader fence once and optionally submits the completed front. The bridge
    /// uses that same sample to release its next back buffer.
    pub fn poll_scanout(&mut self, front: Option<&Surface3d>) -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        self.advance_output()?;
        let front = front.filter(|_| self.output_settled());
        let OutputMode::Virtual { w, h, .. } = self.output.mode else {
            let offset = self.output.offset;
            let (state, done, issued) = self.display_poll(front)?;
            return Ok((state, done + offset, issued.map(|n| n + offset)));
        };
        let now = self.tx.monotonic_ns();
        let out = &mut self.output;
        if now >= out.latch_ns {
            out.completed = out.submitted;
        }
        let mut issued = None;
        if let Some(s) = front {
            if !matches!(s.format, SurfaceFormat::Bgra8 | SurfaceFormat::Rgba8) || *s != Surface3d::color_blocklinear(s.ptr, w, h, s.format)? {
                return Err(NvError::InvalidArg("expected a block-linear surface of the virtual display's size"));
            }
            if out.completed == out.submitted {
                out.submitted += 1;
                out.latch_ns = out.beat.map_or(now, |beat| beat.next_after(now));
                issued = Some(out.submitted);
            }
        }
        Ok((ScanoutState::Live, out.completed, issued))
    }

    /// The sequence number of the newest flip the display latched (one memory read). It only
    /// grows over the device's life, across `release_scanout` and a new `ensure_scanout` too.
    /// The display's fence as a `SwapChain` reader: `mark_read(n + 1)` after flip `n` keeps
    /// the buffer flip `n` shows away from the renderer until the flip after it latched.
    pub fn flip_completed(&self) -> u64 {
        let out = &self.output;
        match out.mode {
            OutputMode::Physical => self.display_completed() + out.offset,
            OutputMode::Virtual { .. } if self.tx.monotonic_ns() >= out.latch_ns => out.submitted,
            OutputMode::Virtual { .. } => out.completed,
        }
    }

    /// The output's frame period, where the monitor's timing is known.
    pub fn scanout_interval_ns(&self) -> Option<u64> {
        match self.output.mode {
            OutputMode::Physical => self.display_interval_ns(),
            OutputMode::Virtual { .. } => self.output.beat.map(|beat| beat.interval_ns),
        }
    }

    /// A physical latch may also signal the completion vector. Virtual
    /// displays advance only on the host's refresh clock.
    pub fn scanout_wakes_on_latch(&self) -> bool {
        self.output.mode == OutputMode::Physical && self.fence_irq_handle().is_some() && match &self.backend {
            DeviceBackend::Mock(m) => m.scanout.wakes_on_latch(),
            DeviceBackend::Gb202(_) => false,
        }
    }

    /// The display state from the release semaphore and its deadline. A virtual display is live.
    pub fn scanout_state(&self) -> ScanoutState {
        match self.output.mode {
            OutputMode::Physical => self.display_state(),
            OutputMode::Virtual { .. } => ScanoutState::Live,
        }
    }

    /// The rate an encoder of this output's pictures is set up for.
    pub(crate) fn output_fps(&self) -> u32 {
        let hz = self.scanout_interval_ns().map_or(60, |ns| (1_000_000_000 + ns / 2) / ns.max(1));
        (hz as u32).clamp(MIN_FPS, MAX_FPS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_disp::rig::Rig;
    use crate::nvenc_gb202::{FrameKind, Gb202NvencSession, SETUP_BYTES};
    use crate::tic::Tic;
    use crate::SimNvTransport;

    type Dev<'a> = NvDevice<'a, SimNvTransport>;

    fn virtual_mode(w: u32, h: u32, hz: u32) -> OutputMode {
        OutputMode::Virtual { w, h, refresh_mhz: hz * 1000 }
    }

    /// A caller's render targets of the output's size, whose texture headers say so.
    fn targets(dev: &mut Dev<'_>) -> [Surface3d; SWAP_BUFS] {
        let (w, h) = dev.output_size().unwrap();
        std::array::from_fn(|_| {
            let bytes = Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Bgra8);
            let surface = Surface3d::color_blocklinear(dev.alloc_surface_vram(bytes, 4096).unwrap(), w, h, SurfaceFormat::Bgra8).unwrap();
            let header = Tic::from_surface(&surface);
            let words = header.encode().unwrap();
            assert_eq!(Tic::decode(&words), Ok(header), "a valid texture header for {w}x{h}");
            surface
        })
    }

    fn free(dev: &mut Dev<'_>, targets: [Surface3d; SWAP_BUFS]) {
        for t in targets {
            dev.free_vram(t.ptr).unwrap();
        }
    }

    fn switch(rig: &Rig, dev: &mut Dev<'_>, mode: OutputMode) -> u32 {
        (0..16).find(|_| {
            let done = dev.set_output(mode).unwrap();
            if !done { rig.vblank(); }
            done
        }).expect("a switch ends within a few vblanks")
    }

    /// Shows `n` pictures of the output; the last one's number, which is latched.
    fn show(rig: &Rig, dev: &mut Dev<'_>, targets: &[Surface3d; SWAP_BUFS], n: usize) -> u64 {
        let mut last = dev.flip_completed();
        for i in 0..n {
            let (_, _, issued) = dev.poll_scanout(Some(&targets[i % SWAP_BUFS])).unwrap();
            let seq = issued.expect("an idle output takes the picture");
            assert!(seq > last, "flip numbers grow");
            assert_eq!(dev.poll_scanout(Some(&targets[(i + 1) % SWAP_BUFS])).unwrap().2, None, "one flip at a time");
            match dev.output() {
                OutputMode::Physical => rig.vblank(),
                OutputMode::Virtual { .. } => rig.tx.delay_us(dev.scanout_interval_ns().unwrap() / 1000 + 1),
            }
            assert_eq!(dev.flip_completed(), seq);
            last = seq;
        }
        last
    }

    #[test]
    fn presenter_allocates_three_mapped_surfaces_and_rolls_back_partial_resizes() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let ch = dev.create_domain_channel().unwrap();
        let before = (dev.free_vram_bytes(), dev.vram_live_allocs());
        let mode = FirmwareMode { w: 517, h: 271, ..rig.mode() };
        let chain = dev.alloc_scanout_chain(ch, mode).unwrap();
        assert_eq!(chain.buffers().len(), 3);
        for &s in chain.buffers() {
            assert_eq!(s, Surface3d::color_blocklinear(s.ptr, mode.w, mode.h, mode.format).unwrap());
            assert!(dev.free_vram(s.ptr).is_err(), "the presenter still maps this surface");
        }
        let live = (dev.free_vram_bytes(), dev.vram_live_allocs());
        let (w, h) = dev.output_size_for(virtual_mode(1280, 1024, 60)).unwrap();
        let large = FirmwareMode { w, h, ..mode };
        let bytes = Surface3d::blocklinear_bytes(large.w, large.h, large.format);
        assert!(bytes < live.0 && live.0 < 3 * bytes);
        assert_eq!(dev.alloc_scanout_chain(ch, large), Err(NvError::VramOutOfMemory));
        assert_eq!((dev.free_vram_bytes(), dev.vram_live_allocs()), live);
        assert_eq!(dev.output(), OutputMode::Physical);
        assert_eq!(dev.output_size(), Some((rig.mode().w, rig.mode().h)));
        dev.free_scanout_chain(ch, chain).unwrap();
        assert_eq!((dev.free_vram_bytes(), dev.vram_live_allocs()), before);
        dev.release_domain_channel(ch).unwrap();
        rig.finish(dev);
    }

    #[test]
    fn outputs_follow_one_another_without_leaks_or_stale_headers() {
        let rig = Rig::with_vram(0, None, 128 << 20);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let free_bytes = dev.free_vram_bytes();
        let live = dev.vram_live_allocs();
        let waits = dev.fence_waits();
        let mut last = 0;
        let order = [(1920, 1080, 120), (2560, 1440, 120), (1440, 900, 60), (3840, 2160, 240)];
        for round in 0..4 {
            let mut current = targets(&mut dev);
            last = show(&rig, &mut dev, &current, 3).max(last + 3);
            for (i, (w, h, hz)) in order.into_iter().enumerate() {
                // every other round goes back to the monitor between two sizes
                if round % 2 == 1 && i > 0 {
                    switch(&rig, &mut dev, OutputMode::Physical);
                    free(&mut dev, current);
                    current = targets(&mut dev);
                    assert_eq!(dev.output_size(), Some((rig.mode().w, rig.mode().h)));
                    last = show(&rig, &mut dev, &current, 2).max(last + 2);
                    assert_eq!(dev.vram_live_allocs(), live + SWAP_BUFS, "the cover went with the monitor's second picture");
                }
                switch(&rig, &mut dev, virtual_mode(w, h, hz));
                assert!(rig.scanout().chunks(4).all(|px| px[..3] == [0; 3]), "the monitor is black");
                free(&mut dev, current);
                current = targets(&mut dev);
                assert_eq!(dev.output_size(), Some((w, h)));
                assert_eq!(dev.output_size_for(OutputMode::Physical), Some((rig.mode().w, rig.mode().h)));
                assert_eq!(dev.vram_live_allocs(), live + SWAP_BUFS + 1, "three targets and the monitor's cover");
                assert_eq!(dev.scanout_interval_ns(), Some((1_000_000_000 + u64::from(hz) / 2) / u64::from(hz)));
                assert_eq!((dev.output_fps(), dev.scanout_state()), (hz, ScanoutState::Live));
                last = show(&rig, &mut dev, &current, 5).max(last + 5);
            }
            switch(&rig, &mut dev, OutputMode::Physical);
            free(&mut dev, current);
            let back = targets(&mut dev);
            last = show(&rig, &mut dev, &back, 2).max(last + 2);
            assert_eq!(rig.scanout(), rig.read_surface(&dev, &back[1]), "the monitor shows the caller's picture again");
            dev.poll_scanout(None).unwrap();
            free(&mut dev, back);
            assert_eq!((dev.vram_live_allocs(), dev.free_vram_bytes()), (live, free_bytes), "round {round} left VRAM behind");
        }
        assert_eq!(dev.fence_waits(), waits, "no switch waited for the GPU");
        assert_eq!(rig.release(&mut dev), Ok(true));
        rig.finish(dev);
    }

    /// The old output's surfaces are the caller's again only once neither the display nor a
    /// later switch reads them, and an aborted switch leaves the monitor the caller's.
    #[test]
    fn a_switch_takes_no_picture_until_the_monitor_let_go() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let t = targets(&mut dev);
        show(&rig, &mut dev, &t, 2);
        let live = dev.vram_live_allocs();
        let before = rig.scanout();
        assert!(!dev.set_output(virtual_mode(1280, 720, 60)).unwrap());
        assert_eq!(dev.output(), OutputMode::Physical);
        assert_eq!(dev.poll_scanout(Some(&t[0])).unwrap().2, None, "no picture between two outputs");
        assert_eq!(rig.scanout(), before, "the monitor still reads the caller's surface");
        assert!(dev.set_output(OutputMode::Physical).unwrap(), "never mind");
        rig.vblank();
        let seq = dev.poll_scanout(Some(&t[0])).unwrap().2.unwrap();
        rig.vblank();
        assert_eq!(dev.poll_scanout(None).unwrap().1, seq);
        assert_eq!(rig.scanout(), rig.read_surface(&dev, &t[0]));
        assert_eq!(dev.vram_live_allocs(), live, "the cover is freed");

        // a surface of the wrong size, and a display nothing can draw
        switch(&rig, &mut dev, virtual_mode(1280, 720, 60));
        assert!(dev.poll_scanout(Some(&t[0])).is_err());
        for bad in [virtual_mode(1281, 720, 60), virtual_mode(4096, 4096, 60), virtual_mode(32, 720, 60), virtual_mode(1280, 720, 500)] {
            assert!(dev.set_output(bad).is_err());
            assert_eq!(dev.output(), virtual_mode(1280, 720, 60));
        }
        // giving the screen back ends the virtual display
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!(dev.output(), OutputMode::Physical);
        free(&mut dev, t);
        rig.finish(dev);
    }

    /// What a resize asks of the encoder: the stream of each output starts over with an IDR of
    /// its size and rate, in the buffers it has.
    #[test]
    fn the_encoder_follows_the_output() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        let specs = Gb202NvencMemoryPlan::largest();
        let mut encoder = Gb202NvencSession::over_test_memory(1920, 1080, 120, specs);
        for mode in [virtual_mode(1920, 1080, 120), virtual_mode(2560, 1440, 120), virtual_mode(1440, 900, 60), virtual_mode(3840, 2160, 240)] {
            switch(&rig, &mut dev, mode);
            let (w, h) = dev.output_size().unwrap();
            encoder.restart([w, h, dev.output_fps()]).unwrap();
            let mut setup = vec![0; SETUP_BYTES];
            assert!(encoder.prepare_frame(FrameKind::P, 23, &mut setup).is_err(), "nothing to predict from");
            let idr = encoder.prepare_frame(FrameKind::Idr, 23, &mut setup).unwrap();
            assert_eq!((idr.picture.index, idr.picture.frame_num, idr.picture.poc), (0, 0, 0));
            assert_eq!(setup[0x24..0x28], ((h - 1) << 16 | (w - 1)).to_le_bytes());
        }
        rig.finish(dev);
    }

    #[test]
    fn any_viewer_window_has_a_display_that_fits() {
        let exact = |w, h, hz| assert_eq!(OutputMode::fitting(w, h, hz * 1000), virtual_mode(w, h, hz));
        for (w, h) in [(1920, 1080), (1440, 900), (3840, 2160), (1440, 2560), (4096, 2304), (3440, 1440)] {
            exact(w, h, 120);
        }
        assert_eq!(OutputMode::fitting(1367, 901, 59_940), OutputMode::Virtual { w: 1364, h: 900, refresh_mhz: 59_940 });
        assert_eq!(OutputMode::fitting(0, 0, 0), virtual_mode(64, 64, 24));
        for (w, h) in [(5120, 2880), (7680, 4320), (6016, 3384), (2160, 7680), (4096, 4096), (u32::MAX, 3), (5120, 1440), (3841, 2401)] {
            let mode = OutputMode::fitting(w, h, 1_000_000);
            mode.validate().unwrap();
            let OutputMode::Virtual { w: vw, h: vh, refresh_mhz } = mode else { unreachable!() };
            assert_eq!((vw % 4, vh % 2, refresh_mhz), (0, 0, 240_000));
            if h >= 1000 && w >= 1000 {
                let (asked, got) = (f64::from(w) / f64::from(h), f64::from(vw) / f64::from(vh));
                assert!((asked / got - 1.0).abs() < 0.02, "{w}x{h} became {vw}x{vh}");
                assert!(vw.max(vh) > 4000 || vw.next_multiple_of(16) * vh.next_multiple_of(16) > 9_000_000, "{vw}x{vh} is needlessly small");
            }
        }
        assert!(Surface3d::color_blocklinear(GpuPtr(0), 4096, 2304, SurfaceFormat::Bgra8).is_ok());
    }

    #[test]
    fn a_virtual_display_keeps_its_beat() {
        let beat = Beat::new(1_000, 120_000);
        assert_eq!(beat.interval_ns, 8_333_333);
        assert_eq!((beat.next_after(0), beat.next_after(1_000)), (8_334_333, 8_334_333));
        assert_eq!(beat.next_after(8_334_333), 1_000 + 2 * 8_333_333, "a picture never latches in the blank it came in");
        assert_eq!(Beat::new(0, 240_000).interval_ns, 4_166_667);
        assert_eq!(Beat::new(0, 59_940).interval_ns, 16_683_350);
    }
}
