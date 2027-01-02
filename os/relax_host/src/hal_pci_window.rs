//! Window routing for the PCI backends that complete a GPU submission inline.

#![forbid(unsafe_code)]

use makepad_hal::exec::{self, Gpu};
use makepad_hal::ledger::Kind;
use makepad_hal::session::{Session, World, HOST};
use makepad_hal::types::{target, window_kind, Id, Pass};
use makepad_hal::Pixels;

pub(crate) fn direct(s: &Session) -> bool {
    s.parent == HOST && !s.auxiliary
}

pub(crate) enum Surface {
    Scanout,
    Texture(Id),
}

/// The executor chooses a child window's ring slot before calling the driver.
/// Allocate its storage on first draw, like an ordinary texture. The same
/// texture_destroy path retires it on resize, close, or session teardown.
pub(crate) fn attachment<B: Gpu>(
    gpu: &mut B, s: &mut Session, window: Id, kind: u32, pass: &Pass,
    resident: impl FnOnce(&B, (u32, Id)) -> bool,
) -> Option<Surface> {
    if !pass.color[0].is_none() {
        return Some(Surface::Texture(pass.color[0]));
    }
    if kind & !target::FLAGS != target::WINDOW || !pass.color.iter().all(Id::is_none) {
        s.bad();
        return None;
    }
    let w = s.windows.get(s.id, window).ok()?;
    let Some(em) = w.val.embedded else {
        return direct(s).then_some(Surface::Scanout);
    };
    if !resident(gpu, (s.id, em.tex)) {
        let mut texture = s.textures.get(s.id, em.tex).ok()?.val.clone();
        if let Err(e) = gpu.texture_create(s, em.tex, &mut texture) {
            s.bad();
            eprintln!("[hal] embedded window allocation failed: {e}");
            return None;
        }
        // The driver knows the padded stride and DMA allocation granularity.
        // Charge the child's storage once, leaving the parent's borrowed alias alone.
        s.textures.get_mut(s.id, em.tex).ok()?.val.bytes = texture.bytes;
        if let Some(entry) = s.ledger.get_mut(Kind::Texture, em.tex.index).filter(|e| e.gen == em.tex.gen) {
            entry.bytes = texture.bytes;
        }
    }
    Some(Surface::Texture(em.tex))
}

#[derive(Default)]
pub(crate) struct DisplayWindows {
    pub active: Option<u32>,
    /// The window that finished drawing each physical framebuffer. While a
    /// page flip is pending, the visible slot still has its previous owner.
    owners: [Option<(u32, Id)>; 2],
    next_tick: u64,
}

impl DisplayWindows {
    pub fn session_opened(&mut self, world: &World, sid: u32) {
        if sid != HOST && world.session(sid).is_some_and(direct) {
            self.active = Some(sid);
        }
    }

    pub fn closed(&mut self, sid: u32, window: Option<Id>) {
        if window.is_none() && self.active == Some(sid) {
            self.active = None;
        }
        for owner in &mut self.owners {
            if owner.is_some_and(|(s, w)| s == sid && window.is_none_or(|id| id == w)) {
                *owner = None;
            }
        }
    }

    /// A LOAD on the first pass must never expose another window's pixels.
    /// Keep the slot unowned until all passes have completed successfully.
    pub fn begin_scanout(&mut self, back: usize, sid: u32, window: Id, clear: &mut Option<[f32; 4]>) {
        if self.owners[back].take() != Some((sid, window)) && clear.is_none() {
            *clear = Some([0.; 4]);
        }
    }

    pub fn finish_scanout(&mut self, back: usize, sid: u32, window: Id) {
        self.owners[back] = Some((sid, window));
    }

    pub fn source(&self, s: &Session, window: Option<Id>, front: usize) -> Option<Surface> {
        if direct(s) {
            let (sid, visible) = self.owners[front]?;
            if sid != s.id || window.is_some_and(|w| w != visible) {
                return None;
            }
            s.windows.get(s.id, visible).ok()?;
            return Some(Surface::Scanout);
        }
        let completed = |id| {
            let em = s.windows.get(s.id, id).ok()?.val.embedded?;
            (!em.front.is_none()).then_some(Surface::Texture(em.front))
        };
        match window {
            Some(id) => completed(id),
            None => s.windows.keys_of(s.id).into_iter().find_map(completed),
        }
    }

    /// Embedded sessions have their own beat from Hal::pump. They must never
    /// take the display's beat or consume physical input.
    pub fn step(&mut self, world: &mut World, sid: u32, period_ns: u64) {
        let now = world.now();
        if self.next_tick == 0 {
            self.next_tick = now + period_ns;
        }
        if now < self.next_tick { return }
        self.next_tick = now + period_ns;
        let Some(s) = world.session_mut(sid) else { return };
        s.events.set_time(now);
        for win in s.windows.keys_of(sid) {
            if s.windows.get(sid, win).is_ok_and(|w| w.val.kind & 0xff != window_kind::BADGE) {
                s.events.frame_ready(win, self.next_tick);
            }
        }
    }

    pub fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        let timer = exec::next_timer(world, sid);
        let s = world.session(sid)?;
        if direct(s) && self.next_tick != 0 && s.windows.any_of(sid, |w| w.kind & 0xff != window_kind::BADGE) {
            Some(timer.map_or(self.next_tick, |t| t.min(self.next_tick)))
        } else {
            timer
        }
    }
}

pub(crate) enum Channels { Rgba, Bgra, Xrgb }

/// Read the completed GPU buffer straight into tightly packed RGBA rows.
pub(crate) fn pixels(
    w: u32, h: u32, stride: u32, channels: Channels, available: usize, mut read: impl FnMut(usize, &mut [u8]),
) -> Option<Pixels> {
    let row = (w as usize).checked_mul(4)?;
    let stride = stride as usize;
    let last = (h as usize).checked_sub(1)?.checked_mul(stride)?;
    if row == 0 || stride < row || last.checked_add(row)? > available { return None }
    let len = row.checked_mul(h as usize)?;
    let mut rgba = Vec::new();
    if let Err(e) = rgba.try_reserve_exact(len) {
        eprintln!("[hal] window readback allocation failed ({w}x{h}): {e}");
        return None;
    }
    rgba.resize(len, 0);
    if stride == row {
        read(0, &mut rgba);
    } else {
        for (y, bytes) in rgba.chunks_exact_mut(row).enumerate() {
            read(y * stride, bytes);
        }
    }
    if !matches!(channels, Channels::Rgba) {
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            if matches!(channels, Channels::Xrgb) { pixel[3] = 255; }
        }
    }
    Some(Pixels { w, h, rgba })
}
