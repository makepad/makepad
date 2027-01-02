//! Moving the native display from one output to another, and the monitor from one mode to
//! another: the window leaves the display, the device switches, and the presenter's own
//! surfaces come back at the new size. No step waits but the monitor's own change of mode.

use makepad_os_nv::{disp_gb202::ModesetOutcome, eng3d::Push3d, pushbuf::PushBuf, surface::{Surface3d, SwapChain, SWAP_BUFS}, FirmwareMode, NvError, OutputMode};

type ScreenChain = SwapChain<SWAP_BUFS>;

/// How far the pictures are on their way from one output or mode to another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OutputStep {
    #[default]
    Settled,
    /// The window's frames leave the display for the presenter's own surface.
    Leaving,
    /// The first surface of the mode's size is cleared, before the monitor is touched.
    Preparing(Target),
    /// The device changes its output.
    Switching(Target),
    /// The first, cleared surface of the new size goes to the display.
    Arriving,
}

/// Keep the prepared size together with its request while further resizes arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Output(OutputMode),
    /// The monitor's mode of this size nearest to this refresh in mHz.
    Mode(u32, u32, u32),
}

/// A change of the monitor's mode on its way.
#[derive(Default)]
pub(crate) struct ModeChange {
    /// The presenter's surfaces of the mode's size, and the fence of the first one's clear.
    surfaces: Option<(ScreenChain, u64)>,
    outcome: Option<ModesetOutcome>,
}

impl super::GpuBridgeState {
    pub(crate) fn output_changing(&self) -> bool {
        self.output_step != OutputStep::Settled
    }

    /// Takes the output towards `mode` as far as that goes without waiting. `Ok(true)`: it is
    /// the output, `screen_mode` has its size, and a window of that size can be selected.
    pub(crate) fn change_output(&mut self, mode: OutputMode) -> Result<bool, NvError> {
        self.step_output(Target::Output(mode))
    }

    /// Takes the monitor towards its listed mode of that size nearest to `refresh_mhz`.
    /// `Ok(None)`: call again. With an outcome the display shows the presenter's surface in the
    /// mode the outcome names, `screen_mode` has its size, and a window can be selected.
    ///
    /// The step that switches waits for the monitor (`NvDevice::set_display_mode`); the
    /// surfaces of another size are made and cleared before it, and the ones no mode shows
    /// any more are freed after it.
    pub(crate) fn change_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32) -> Result<Option<ModesetOutcome>, NvError> {
        if self.output_step == OutputStep::Settled && self.dev.output() != OutputMode::Physical {
            return Ok(Some(ModesetOutcome::Refused("the monitor is not the output".into())));
        }
        let done = self.step_output(Target::Mode(width, height, refresh_mhz))?;
        Ok(if done { self.mode_change.outcome.take() } else { None })
    }

    fn step_output(&mut self, target: Target) -> Result<bool, NvError> {
        let result = self.advance_output(target);
        if result.is_err() {
            self.output_step = OutputStep::Settled;
            self.mode_change.outcome = None;
            if let Some((surfaces, _)) = self.mode_change.surfaces.take() {
                self.quarantine_screen_surfaces(surfaces);
            }
        }
        result
    }

    fn advance_output(&mut self, target: Target) -> Result<bool, NvError> {
        self.dev.poll_events()?;
        loop {
            self.output_step = match self.output_step {
                OutputStep::Settled if matches!(target, Target::Output(mode) if self.dev.output() == mode) => return Ok(true),
                OutputStep::Settled => {
                    if self.native_latched_sequence()?.is_none() { return Ok(false) }
                    if let Some(owner) = self.screen_window_owner() { self.deselect_screen_window(owner)?; }
                    OutputStep::Leaving
                }
                OutputStep::Leaving => {
                    if self.continuing.is_some() || !self.presenter_settled()? { return Ok(false) }
                    let prepare = match target {
                        Target::Mode(w, h, _) => (self.dev.output_size() != Some((w, h))).then_some((w, h)),
                        Target::Output(mode) => Some(self.dev.output_size_for(mode).ok_or(NvError::NoDevice)?),
                    };
                    if let Some((w, h)) = prepare {
                        self.mode_change.surfaces = Some(self.cleared_screen_surfaces(w, h)?);
                        OutputStep::Preparing(target)
                    } else {
                        OutputStep::Switching(target)
                    }
                }
                OutputStep::Preparing(goal) => {
                    let channel = self.screen.as_ref().ok_or(NvError::NoDevice)?.channel;
                    let drawn = self.dev.domain_completed_fence(channel)?;
                    if self.mode_change.surfaces.as_ref().is_some_and(|(_, fence)| drawn < *fence) { return Ok(false) }
                    OutputStep::Switching(goal)
                }
                OutputStep::Switching(goal) => {
                    let switched = match goal {
                        Target::Output(mode) => match self.dev.set_output(mode) {
                            Ok(false) => return Ok(false),
                            result => {
                                let (new, fence) = self.mode_change.surfaces.take().ok_or(NvError::NoDevice)?;
                                if let Err(error) = result {
                                    let channel = self.screen.as_ref().ok_or(NvError::NoDevice)?.channel;
                                    self.dev.free_scanout_chain(channel, new)?;
                                    Err(error)
                                } else {
                                    self.install_screen_surfaces(new, fence)
                                }
                            }
                        },
                        Target::Mode(w, h, refresh_mhz) => self.switch_display_mode(w, h, refresh_mhz),
                    };
                    let latched = self.dev.flip_completed();
                    let s = self.screen.as_mut().ok_or(NvError::NoDevice)?;
                    (s.reader_done, s.front_sent) = (latched, latched);
                    switched?;
                    OutputStep::Arriving
                }
                OutputStep::Arriving => {
                    if !self.presenter_settled()? { return Ok(false) }
                    // A newer virtual resize may have replaced the request while the flip was pending.
                    if matches!(target, Target::Output(wanted) if self.dev.output() != wanted) {
                        OutputStep::Leaving
                    } else {
                        self.output_step = OutputStep::Settled;
                        return Ok(true);
                    }
                }
            };
        }
    }

    /// The display shows the presenter's newest surface, and no window's frame is held for it.
    fn presenter_settled(&mut self) -> Result<bool, NvError> {
        self.poll_presenter()?;
        let s = self.screen.as_ref().ok_or(NvError::NoDevice)?;
        Ok(s.handback.is_none() && s.pending.is_none() && self.native_latched_sequence()?.is_some())
    }

    /// Switches the monitor, then gives the presenter the surfaces of the size the monitor
    /// shows now: the ones made for the mode, the ones it had (their last picture shown
    /// again), or new ones where the monitor fell back to a third size.
    fn switch_display_mode(&mut self, w: u32, h: u32, refresh_mhz: u32) -> Result<(), NvError> {
        let made = self.mode_change.surfaces.take();
        let outcome = match self.dev.set_display_mode(w, h, refresh_mhz, made.as_ref().map(|(new, _)| &new.buffers()[0])) {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some((new, _)) = made { self.quarantine_screen_surfaces(new); }
                return Err(error);
            }
        };
        let size = self.dev.output_size().ok_or(NvError::NoDevice)?;
        let fits = |surface: &Surface3d| (surface.w, surface.h) == size;
        match made {
            Some((new, fence)) if fits(&new.buffers()[0]) => self.install_screen_surfaces(new, fence)?,
            made => {
                let s = self.screen.as_mut().ok_or(NvError::NoDevice)?;
                if let Some((new, _)) = made {
                    self.dev.free_scanout_chain(s.channel, new)?;
                }
                if fits(&s.chain.buffers()[0]) {
                    s.pending = Some((s.last_frame, 0));
                } else {
                    let (new, fence) = self.cleared_screen_surfaces(size.0, size.1)?;
                    self.install_screen_surfaces(new, fence)?;
                }
            }
        }
        self.mode_change.outcome = Some(outcome);
        Ok(())
    }

    /// Three surfaces of that size for the presenter, the first one cleared once the fence that
    /// comes with them completes. On an error none is left.
    fn cleared_screen_surfaces(&mut self, w: u32, h: u32) -> Result<(ScreenChain, u64), NvError> {
        let s = self.screen.as_ref().ok_or(NvError::NoDevice)?;
        let channel = s.channel;
        let mode = FirmwareMode { w, h, format: s.chain.buffers()[0].format };
        let new = self.dev.alloc_scanout_chain(channel, mode)?;
        let mut clear = PushBuf::new();
        let mut p3d = Push3d::new(&mut clear);
        p3d.set_targets(&[&new.buffers()[0]], None);
        p3d.clear(Some((0, [0.06, 0.07, 0.09, 1.0])), None);
        let idle = |fence: Option<u64>| fence.ok_or(NvError::InvalidArg("the screen channel is not idle"));
        match self.dev.try_submit_3d_on(channel, &clear).and_then(idle) {
            Ok(fence) => Ok((new, fence)),
            Err(error) => {
                self.dev.free_scanout_chain(channel, new)?;
                Err(error)
            }
        }
    }

    /// The presenter draws into `new` from now on and shows the first one, cleared at `fence`,
    /// next. Nothing reads or writes the surfaces before: they are freed.
    fn install_screen_surfaces(&mut self, mut new: ScreenChain, fence: u64) -> Result<(), NvError> {
        let s = self.screen.as_mut().ok_or(NvError::NoDevice)?;
        new.commit(fence)?;
        let first = new.buffers()[0];
        let old = std::mem::replace(&mut s.chain, new);
        (s.pending, s.last_frame) = (Some((first, fence)), first);
        self.dev.free_scanout_chain(s.channel, old)
    }

    /// Surfaces a clear may still write or the monitor may still read, after an error that
    /// leaves that unknown: no other owner gets their VRAM.
    fn quarantine_screen_surfaces(&mut self, surfaces: ScreenChain) {
        self.quarantined_vram.extend(surfaces.buffers().map(|surface| (surface.ptr, surface.byte_len().next_multiple_of(4096))));
    }
}
