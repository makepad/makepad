//! Which pipe of a GPU drives which connector. The order of `HeadAllocator::pick_pipe`
//! follows the Linux direct backend's `pick_head`: nothing is taken up front, and another
//! output's pipe is never taken while it is shown.

use super::OutputId;

/// Pipes per GPU, one bit each in a connector's `possible` mask.
pub const MAX_PIPES: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pipe {
    /// The `display_id` this session drives or holds with it.
    owner: Option<u32>,
    /// Held dark for a turned-off output.
    parked: bool,
    /// The `display_id` the firmware's boot raster lights with it.
    boot: Option<u32>,
}

/// The pipe a connector takes, and what has to give it up first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipePick {
    /// The pipe already bound to this connector.
    Own(u8),
    /// A pipe nothing holds and nothing is lit by.
    Unlit(u8),
    /// The pipe of a turned-off output: release `from` first.
    Parked { pipe: u8, from: u32 },
    /// The boot raster of a connector that is not driven: switch it off first.
    BootGop { pipe: u8, from: u32 },
}

impl PipePick {
    pub const fn pipe(self) -> u8 {
        match self {
            Self::Own(p) | Self::Unlit(p) => p,
            Self::Parked { pipe, .. } | Self::BootGop { pipe, .. } => pipe,
        }
    }
}

/// The pipes of one GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadAllocator {
    gpu_id: u16,
    count: usize,
    pipes: [Pipe; MAX_PIPES],
}

impl HeadAllocator {
    pub fn new(gpu_id: u16, pipe_count: u8) -> Self {
        Self { gpu_id, count: usize::from(pipe_count).min(MAX_PIPES), pipes: [Pipe::default(); MAX_PIPES] }
    }

    /// At takeover: the firmware lights `display_id` with `pipe`.
    pub fn set_boot_raster(&mut self, pipe: u8, display_id: u32) {
        if let Some(p) = self.pipes[..self.count].get_mut(usize::from(pipe)) {
            p.boot = Some(display_id);
        }
    }

    /// The pipe held for, or else boot-lighting, `display_id`.
    pub fn pipe_of(&self, display_id: u32) -> Option<u8> {
        let pipes = &self.pipes[..self.count];
        pipes
            .iter()
            .position(|p| p.owner == Some(display_id))
            .or_else(|| pipes.iter().position(|p| p.owner.is_none() && p.boot == Some(display_id)))
            .map(|i| i as u8)
    }

    /// The pipe `want` would take among those in `possible` (bit i: pipe i). `driven`: the
    /// connected outputs this session drives or is about to; their boot raster is left
    /// alone. `None` when every usable pipe shows another output.
    pub fn pick_pipe(&self, want: OutputId, possible: u32, driven: &[OutputId]) -> Option<PipePick> {
        if want.gpu_id != self.gpu_id {
            return None;
        }
        let id = want.display_id;
        let pipes = &self.pipes[..self.count];
        let usable = |i: usize| possible & (1 << i) != 0;
        let find = |f: &dyn Fn(&Pipe) -> bool| pipes.iter().enumerate().find(|&(i, p)| usable(i) && f(p)).map(|(i, p)| (i as u8, *p));
        if let Some(i) = pipes.iter().position(|p| p.owner == Some(id)) {
            return Some(PipePick::Own(i as u8));
        }
        if let Some((i, _)) = find(&|p| p.owner.is_none() && p.boot == Some(id)) {
            return Some(PipePick::Own(i));
        }
        if let Some((i, _)) = find(&|p| p.owner.is_none() && p.boot.is_none()) {
            return Some(PipePick::Unlit(i));
        }
        if let Some((pipe, Pipe { owner: Some(from), .. })) = find(&|p| p.parked) {
            return Some(PipePick::Parked { pipe, from });
        }
        let driven = |d: u32| driven.iter().any(|o| o.gpu_id == self.gpu_id && o.display_id == d);
        match find(&|p| p.owner.is_none() && p.boot.is_some_and(|d| !driven(d))) {
            Some((pipe, Pipe { boot: Some(from), .. })) => Some(PipePick::BootGop { pipe, from }),
            _ => None,
        }
    }

    /// `pick_pipe`, and bind the pipe to `want`. Also turns a parked output on again.
    pub fn acquire(&mut self, want: OutputId, possible: u32, driven: &[OutputId]) -> Option<PipePick> {
        let pick = self.pick_pipe(want, possible, driven)?;
        let p = &mut self.pipes[usize::from(pick.pipe())];
        let boot = p.boot.filter(|&d| d == want.display_id);
        *p = Pipe { owner: Some(want.display_id), parked: false, boot };
        Some(pick)
    }

    /// Blank an output but keep its pipe until another connector finds none free.
    pub fn park(&mut self, output: OutputId) -> Option<u8> {
        let (i, p) = self.held(output)?;
        p.parked = true;
        Some(i)
    }

    /// Return an output's pipe (held or boot-lit) to the pool; returns it for the driver
    /// to switch off.
    pub fn release(&mut self, output: OutputId) -> Option<u8> {
        if output.gpu_id != self.gpu_id {
            return None;
        }
        let pipe = self.pipe_of(output.display_id)?;
        self.pipes[usize::from(pipe)] = Pipe::default();
        Some(pipe)
    }

    fn held(&mut self, output: OutputId) -> Option<(u8, &mut Pipe)> {
        if output.gpu_id != self.gpu_id {
            return None;
        }
        let count = self.count;
        self.pipes[..count].iter_mut().enumerate().find(|(_, p)| p.owner == Some(output.display_id)).map(|(i, p)| (i as u8, p))
    }
}
