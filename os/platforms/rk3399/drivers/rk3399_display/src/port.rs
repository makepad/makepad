//! The two display settings a user changes while the system runs, as apps see them: what the HDMI
//! output shows and whether the built-in screen is on.
//!
//! The kernel's display worker holds the settings and the state ([`crate::multi_head`]).
//! [`DisplaySettings`] is the resident's side: it answers apps from the kernel's newest report and
//! carries their changes to the kernel ([`DisplayLink`]). [`DisplayPort`] is an app's side, one
//! host function that takes and returns numbers. No side keeps a copy of its own, so every app
//! shows the same settings.
use crate::multi_head::{HdmiAsk, HdmiOutputMode, HdmiReport, HdmiSink, PanelPower};
use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};

/// The host function's name ([`DisplayCall`]).
pub const SYMBOL: &str = "mkp_dho900_display";
pub type DisplayCall = extern "C" fn(op: u32, arg: u32) -> i64;

/// The version `OP_VERSION` answers. Operations and state bits are only added.
pub const PORT_VERSION: i64 = 1;
pub const OP_VERSION: u32 = 0;
/// A [`DisplayState`], as [`DisplayState::to_bits`] packs it.
pub const OP_STATE: u32 = 1;
/// The argument is a [`HdmiOutputMode`].
pub const OP_SET_OUTPUT: u32 = 2;
/// The argument is 0 (on) or 1 (off).
pub const OP_SET_PANEL: u32 = 3;

pub const EPERM: i64 = -1;
/// The kernel has not reported its heads yet.
pub const EAGAIN: i64 = -11;
pub const EINVAL: i64 = -22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayState {
    pub output: HdmiOutputMode,
    /// The built-in screen's setting.
    pub panel: PanelPower,
    /// Whether it is dark now. An `Off` setting waits for a monitor that shows a picture.
    pub panel_dark: bool,
    /// A monitor is plugged in and driven.
    pub monitor: bool,
}

impl DisplayState {
    pub fn to_bits(self) -> u32 {
        u32::from(self.output.to_u8()) | u32::from(self.panel == PanelPower::Off) << 8 | u32::from(self.panel_dark) << 9 | u32::from(self.monitor) << 10
    }

    pub fn from_bits(bits: u32) -> Option<Self> {
        Some(Self {
            output: HdmiOutputMode::from_u8(bits as u8)?,
            panel: if bits & 1 << 8 != 0 { PanelPower::Off } else { PanelPower::On },
            panel_dark: bits & 1 << 9 != 0,
            monitor: bits & 1 << 10 != 0,
        })
    }
}

/// An app's side.
#[derive(Clone, Copy)]
pub struct DisplayPort(DisplayCall);

impl DisplayPort {
    pub fn new(call: DisplayCall) -> Option<Self> {
        (call(OP_VERSION, 0) >= PORT_VERSION).then_some(Self(call))
    }

    /// None until the kernel has reported its heads.
    pub fn state(&self) -> Option<DisplayState> {
        DisplayState::from_bits(u32::try_from((self.0)(OP_STATE, 0)).ok()?)
    }

    /// Asks for `mode`; whether it was taken. [`Self::state`] shows it at once, and the state
    /// before it again should the kernel refuse it.
    pub fn set_output(&self, mode: HdmiOutputMode) -> bool {
        (self.0)(OP_SET_OUTPUT, u32::from(mode.to_u8())) == 0
    }

    /// As [`Self::set_output`], for the built-in screen.
    pub fn set_panel(&self, power: PanelPower) -> bool {
        (self.0)(OP_SET_PANEL, u32::from(power == PanelPower::Off)) == 0
    }
}

/// A change on its way to the kernel. Values are stored plus one, 0 is none.
struct Change {
    wanted: AtomicU32,
    sent: AtomicU32,
}

impl Change {
    const fn new() -> Self {
        Self { wanted: AtomicU32::new(0), sent: AtomicU32::new(0) }
    }

    fn want(&self, value: u32) {
        self.wanted.store(value + 1, Ordering::Release);
    }

    fn wanted(&self) -> Option<u32> {
        self.wanted.load(Ordering::Acquire).checked_sub(1)
    }

    /// The wanted value, once.
    fn take(&self) -> Option<u32> {
        let wanted = self.wanted.load(Ordering::Acquire);
        if self.sent.swap(wanted, Ordering::Relaxed) == wanted { return None; }
        wanted.checked_sub(1)
    }

    /// The kernel answered the value sent: no longer wanted, unless a newer one is.
    fn answered(&self) -> Option<u32> {
        let sent = self.sent.swap(0, Ordering::Relaxed);
        let _ = self.wanted.compare_exchange(sent, 0, Ordering::AcqRel, Ordering::Relaxed);
        sent.checked_sub(1)
    }
}

/// The resident's side. Every call returns at once and takes no lock.
pub struct DisplaySettings {
    /// The kernel's newest [`DisplayState`], with [`Self::KNOWN`] once there is one.
    state: AtomicU32,
    output: Change,
    panel: Change,
}

impl DisplaySettings {
    const KNOWN: u32 = 1 << 31;

    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self { state: AtomicU32::new(0), output: Change::new(), panel: Change::new() }
    }

    /// The state with the changes on their way in place.
    pub fn state(&self) -> Option<DisplayState> {
        let bits = self.state.load(Ordering::Acquire);
        if bits & Self::KNOWN == 0 { return None; }
        let mut state = DisplayState::from_bits(bits)?;
        if let Some(mode) = self.output.wanted().and_then(|v| HdmiOutputMode::from_u8(v as u8)) { state.output = mode; }
        if let Some(off) = self.panel.wanted() { state.panel = panel_power(off); }
        Some(state)
    }

    /// Answers a [`DisplayCall`]. After an accepted change wake the thread that runs the
    /// [`DisplayLink`].
    pub fn call(&self, op: u32, arg: u32) -> i64 {
        match op {
            OP_VERSION => PORT_VERSION,
            OP_STATE => self.state().map_or(EAGAIN, |s| i64::from(s.to_bits())),
            OP_SET_OUTPUT if u8::try_from(arg).ok().and_then(HdmiOutputMode::from_u8).is_some() => {
                self.output.want(arg);
                0
            }
            OP_SET_PANEL if arg <= 1 => {
                self.panel.want(arg);
                0
            }
            _ => EINVAL,
        }
    }
}

fn panel_power(off: u32) -> PanelPower {
    if off == 0 { PanelPower::On } else { PanelPower::Off }
}

/// The exchange's sink with the settings' changes ahead of `sink`'s own requests. `save` gets
/// each change the kernel accepted.
pub struct DisplayLink<'a, S, F> {
    pub settings: &'a DisplaySettings,
    pub sink: &'a S,
    pub save: F,
}

/// Tickets of the settings; `sink` counts its own up from 1.
const OUTPUT_TICKET: u32 = u32::MAX;
const PANEL_TICKET: u32 = u32::MAX - 1;

impl<S: HdmiSink, F: Fn(HdmiAsk)> HdmiSink for DisplayLink<'_, S, F> {
    fn next_request(&self) -> Option<(u32, Option<(u32, u32, Option<u32>)>)> {
        self.sink.next_request()
    }

    fn next_ask(&self) -> Option<(u32, HdmiAsk)> {
        // The panel first: it may be the only screen the user can still switch on.
        if let Some(off) = self.settings.panel.take() {
            return Some((PANEL_TICKET, HdmiAsk::Panel(panel_power(off))));
        }
        if let Some(mode) = self.settings.output.take().and_then(|v| HdmiOutputMode::from_u8(v as u8)) {
            return Some((OUTPUT_TICKET, HdmiAsk::Output(mode)));
        }
        self.sink.next_ask()
    }

    fn publish(&self, report: HdmiReport) {
        let state = DisplayState { output: report.output_mode, panel: report.panel, panel_dark: report.panel_dark, monitor: report.live };
        self.settings.state.store(state.to_bits() | DisplaySettings::KNOWN, Ordering::Release);
        self.sink.publish(report);
    }

    fn answer(&self, ticket: u32, result: Result<(), String>) {
        let ask = match ticket {
            PANEL_TICKET => self.settings.panel.answered().map(|v| HdmiAsk::Panel(panel_power(v))),
            OUTPUT_TICKET => self.settings.output.answered().and_then(|v| HdmiOutputMode::from_u8(v as u8)).map(HdmiAsk::Output),
            _ => return self.sink.answer(ticket, result),
        };
        if let (Ok(()), Some(ask)) = (result, ask) { (self.save)(ask); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multi_head::HdmiAnswer;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Hal {
        mode: RefCell<Option<u32>>,
        answers: RefCell<Vec<u32>>,
        reports: RefCell<u32>,
    }

    impl HdmiSink for Hal {
        fn next_request(&self) -> Option<(u32, Option<(u32, u32, Option<u32>)>)> {
            self.mode.borrow_mut().take().map(|ticket| (ticket, None))
        }
        fn publish(&self, _: HdmiReport) { *self.reports.borrow_mut() += 1; }
        fn answer(&self, ticket: u32, _: Result<(), String>) { self.answers.borrow_mut().push(ticket); }
    }

    static SETTINGS: DisplaySettings = DisplaySettings::new();
    extern "C" fn call(op: u32, arg: u32) -> i64 { SETTINGS.call(op, arg) }

    #[test]
    fn two_apps_change_one_setting() {
        let (dso, wm) = (DisplayPort::new(call).unwrap(), DisplayPort::new(call).unwrap());
        let (hal, saved) = (Hal::default(), RefCell::new(Vec::new()));
        let link = DisplayLink { settings: &SETTINGS, sink: &hal, save: |ask| saved.borrow_mut().push(ask) };
        assert_eq!((dso.state(), link.next_ask()), (None, None), "no report yet");

        let report = HdmiReport {
            generation: 1, output_mode: HdmiOutputMode::MakepadOsDesktop, connected: true, live: true, panel: PanelPower::On, panel_dark: false, fingerprint: 0,
            monitor: String::new(), native: None, active: None, edid_modes: 0, modes: Vec::new(), status: String::new(), answer: HdmiAnswer::default(),
        };
        link.publish(report.clone());
        assert_eq!(*hal.reports.borrow(), 1);
        let shown = |p: &DisplayPort| p.state().map(|s| (s.output, s.panel, s.panel_dark, s.monitor)).unwrap();
        assert_eq!(shown(&wm), (HdmiOutputMode::MakepadOsDesktop, PanelPower::On, false, true));

        // One app's change shows in the other at once, goes out once, and is saved when accepted.
        assert!(wm.set_panel(PanelPower::Off) && dso.set_output(HdmiOutputMode::Scope1080p));
        assert_eq!(shown(&dso), (HdmiOutputMode::Scope1080p, PanelPower::Off, false, true));
        *hal.mode.borrow_mut() = Some(1);
        let panel = link.next_ask().unwrap();
        assert_eq!(panel.1, HdmiAsk::Panel(PanelPower::Off));
        let output = link.next_ask().unwrap();
        assert_eq!(output.1, HdmiAsk::Output(HdmiOutputMode::Scope1080p));
        assert_eq!((link.next_ask(), link.next_ask()), (Some((1, HdmiAsk::Mode(None))), None));
        assert!(saved.borrow().is_empty());
        link.answer(panel.0, Ok(()));
        link.answer(1, Ok(()));
        assert_eq!((&*saved.borrow(), &*hal.answers.borrow()), (&vec![panel.1], &vec![1]));

        // Refused: the kernel's state shows again and nothing is saved.
        link.publish(HdmiReport { panel: PanelPower::Off, panel_dark: true, ..report.clone() });
        link.answer(output.0, Err("no".into()));
        assert_eq!(shown(&dso), (HdmiOutputMode::MakepadOsDesktop, PanelPower::Off, true, true));
        assert_eq!(saved.borrow().len(), 1);

        // Changed again while on its way: the newer one follows.
        dso.set_panel(PanelPower::On);
        let first = link.next_ask().unwrap();
        wm.set_panel(PanelPower::Off);
        assert_eq!(first.1, HdmiAsk::Panel(PanelPower::On));
        link.answer(first.0, Ok(()));
        assert_eq!((shown(&dso).1, link.next_ask()), (PanelPower::Off, Some((first.0, HdmiAsk::Panel(PanelPower::Off)))));
        assert_eq!([call(OP_SET_OUTPUT, 3), call(OP_SET_OUTPUT, 256), call(OP_SET_PANEL, 2), call(9, 0)], [EINVAL; 4]);
    }
}
