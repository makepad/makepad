//! The MicroDuck's face button, rk3566.microduck-face-board-v1 "Button, fan and temperature":
//! GPIO4_D0, low while pressed.
#![forbid(unsafe_code)]

use super::{cru::{Block, Cru}, gpio::{Bank, Pin}, pinmux::Route};
use makepad_os_rk3399_soc::{mmio::MmioSpace, SocResult};

pub const PIN: Pin = Pin::new(4, 'D', 0);
/// How long a level must stay to count. At 50 Hz that is the second equal sample.
pub const DEBOUNCE_NS: u64 = 15_000_000;
/// From here on a press is long.
pub const LONG_NS: u64 = 1_000_000_000;
/// Held this long, it ends the kernel: from the start of the boot on or at any later time.
pub const ESCAPE_HOLD_NS: u64 = 3_000_000_000;
/// Nobody knows what the button did in a longer time without a sample, as a log flush can cause one.
pub const MAX_GAP_NS: u64 = 250_000_000;
const BOOT_POLL_US: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    /// It went down. Comes before every other event.
    Down,
    /// It came up before `LONG_NS`.
    Short,
    /// It has been down for `LONG_NS`. Comes once, while it is still held.
    Long,
    /// It has been down for as long as [`Debounce::with_escape`] was told, without a gap above [`MAX_GAP_NS`]
    /// between two samples. Comes once.
    Escape,
}

/// Turns samples of the contact into presses. A button held from the start counts as pressed.
#[derive(Clone, Copy, Debug, Default)]
pub struct Debounce {
    raw: bool,
    raw_since_ns: u64,
    pressed: bool,
    pressed_since_ns: u64,
    long: bool,
    sampled_ns: u64,
    /// No gap between two samples was too long since.
    watched_since_ns: u64,
    escape_ns: Option<u64>,
}

impl Debounce {
    /// One that also reports a press of `hold_ns`.
    pub fn with_escape(hold_ns: u64) -> Self { Self { escape_ns: Some(hold_ns), ..Self::default() } }

    pub fn is_pressed(&self) -> bool { self.pressed }

    pub fn sample(&mut self, raw: bool, now_ns: u64) -> Option<Press> {
        // It may have been let go and pressed again in between, so an escape takes its whole time anew.
        if now_ns.saturating_sub(self.sampled_ns) > MAX_GAP_NS { self.watched_since_ns = now_ns; }
        self.sampled_ns = now_ns;
        if raw != self.raw { (self.raw, self.raw_since_ns) = (raw, now_ns); }
        if raw != self.pressed && now_ns.saturating_sub(self.raw_since_ns) >= DEBOUNCE_NS {
            self.pressed = raw;
            if raw {
                (self.pressed_since_ns, self.long) = (self.raw_since_ns, false);
                return Some(Press::Down);
            }
            return (!self.long).then_some(Press::Short);
        }
        if !(self.pressed && raw) { return None; }
        let held_ns = now_ns.saturating_sub(self.pressed_since_ns);
        if !self.long && held_ns >= LONG_NS {
            self.long = true;
            return Some(Press::Long);
        }
        let watched_ns = held_ns.min(now_ns.saturating_sub(self.watched_since_ns));
        self.escape_ns.take_if(|hold_ns| watched_ns >= *hold_ns).map(|_| Press::Escape)
    }
}

/// The pin itself.
pub struct FaceButton<M: MmioSpace>(Bank<M>);

impl<M: MmioSpace + Copy> FaceButton<M> {
    pub fn open(io: M) -> SocResult<Self> {
        Cru::new(io).enable(Block::Gpio(PIN.bank()))?;
        let bank = Bank::open(io, PIN.bank())?;
        bank.set_input(PIN)?;
        Route::FaceButton.connect(&io)?;
        Ok(Self(bank))
    }

    /// The contact as it is now. A pin that cannot be read counts as pressed.
    pub fn is_down(&self) -> bool { !self.0.read(PIN).unwrap_or(false) }
}

/// Whether the button is down now and stays so for [`ESCAPE_HOLD_NS`], counted from the first look. Returns at
/// once if it is up, and as soon as it is let go. `waiting` gets the time of every look that found it down,
/// once that look counts. What it takes is part of the hold, up to [`MAX_GAP_NS`] at once. A clock that stands
/// still counts as let go.
pub fn boot_escape_held<M: MmioSpace + Copy>(io: M, button: &FaceButton<M>, mut waiting: impl FnMut(u64)) -> bool {
    let mut press = Debounce::with_escape(ESCAPE_HOLD_NS);
    loop {
        let (down, now_ns) = (button.is_down(), io.now_us() * 1000);
        if press.sample(down, now_ns) == Some(Press::Escape) { return true; }
        if !down && !press.is_pressed() { return false; }
        waiting(now_ns);
        if io.try_delay_us(BOOT_POLL_US).is_err() { return false; }
    }
}
