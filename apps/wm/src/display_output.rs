//! What the desktop is drawn for: a monitor's mode, or the virtual display a Desk Link viewer's
//! window sizes.
//!
//! Derived from the renderer's display inventory each time it is asked, never kept: the
//! inventory is the one truth. The direct Linux backend and a MakepadOS HAL publish the same
//! one (`HalEvent::DirectDisplays`) and take the same commands (`DisplayCommand`), so the
//! Display menu, the saved layout and Desk Link are one code path on both. Where a window
//! system owns the screens, and on a MakepadOS HAL that publishes none, the inventory is empty:
//! no output, nothing to switch, the stream runs at the viewers' rate.

use makepad_hal::direct::{LinuxDisplayOutput, LinuxDisplaySnapshot, VIRTUAL_OUTPUT};
use makepad_hal::display_profiles::connector_suffix;
use makepad_widgets::Cx;

/// The renderer's display inventory, empty where it owns no displays.
pub fn inventory(cx: &Cx) -> LinuxDisplaySnapshot {
    #[cfg(target_os = "linux")]
    return cx.linux_display_snapshot();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cx;
        LinuxDisplaySnapshot::default()
    }
}

/// The output a screen of the desktop is drawn for. A refresh under 1 Hz is not known.
#[derive(Clone, Debug, PartialEq)]
pub enum DisplayOutputMode {
    /// A monitor, at its own mode.
    Physical { connector_label: String, width: u32, height: u32, refresh_hz: f64 },
    /// No monitor's: the size and refresh the viewer's window or the person's choice asks for.
    Virtual { width: u32, height: u32, refresh_hz: f64 },
}

impl DisplayOutputMode {
    fn of(output: &LinuxDisplayOutput) -> DisplayOutputMode {
        let (width, height, refresh_hz) = (output.width, output.height, output.refresh_hz);
        if is_virtual(output) {
            return DisplayOutputMode::Virtual { width, height, refresh_hz };
        }
        let connector_label = screen_kind(output).unwrap_or_else(|| connector_suffix(&output.name)).to_string();
        DisplayOutputMode::Physical { connector_label, width, height, refresh_hz }
    }

    /// Screen `name`'s: the output it is optimised for, whose refresh it runs at.
    pub fn of_screen(inventory: &LinuxDisplaySnapshot, name: &str) -> Option<DisplayOutputMode> {
        let screen = inventory.screens.iter().find(|screen| screen.name == name)?;
        inventory.output(&screen.optimise_for).map(Self::of)
    }

    /// How often the screen is drawn (Hz), when it is known.
    pub fn refresh(&self) -> Option<f64> {
        let (DisplayOutputMode::Physical { refresh_hz, .. } | DisplayOutputMode::Virtual { refresh_hz, .. }) = self;
        Some(*refresh_hz).filter(|hz| *hz >= 1.0)
    }
}

/// `HDMI 3840x2160 at 240 Hz`, `Virtual 2560x1440 at 120 Hz` (the log).
impl std::fmt::Display for DisplayOutputMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisplayOutputMode::Physical { connector_label, width, height, .. } => write!(f, "{connector_label} {width}x{height}")?,
            DisplayOutputMode::Virtual { width, height, .. } => write!(f, "Virtual {width}x{height}")?,
        }
        match self.refresh() {
            Some(hz) => write!(f, " at {} Hz", hz.round()),
            None => Ok(()),
        }
    }
}

/// The virtual display's row (the desktop while Virtual is on): it has no
/// modes to pick, no place to move and no Pace by.
pub fn is_virtual(output: &LinuxDisplayOutput) -> bool {
    output.name == VIRTUAL_OUTPUT
}

/// `HDMI-A` of `card1-HDMI-A-1`.
fn connector_kind(output: &LinuxDisplayOutput) -> &str {
    let connector = connector_suffix(&output.name);
    connector.rsplit_once('-').map_or(connector, |(kind, _)| kind)
}

/// The laptop's own panel.
pub fn is_built_in(output: &LinuxDisplayOutput) -> bool {
    matches!(connector_kind(output), "eDP" | "LVDS" | "DSI")
}

/// `Built-in`, `HDMI`, `DisplayPort`, `DVI`, `VGA`; `None` for anything else.
pub fn screen_kind(output: &LinuxDisplayOutput) -> Option<&'static str> {
    if is_virtual(output) {
        return Some("Virtual");
    }
    if is_built_in(output) {
        return Some("Built-in");
    }
    match connector_kind(output) {
        "HDMI-A" | "HDMI-B" | "HDMI" => Some("HDMI"),
        "DP" => Some("DisplayPort"),
        "DVI-D" | "DVI-I" | "DVI-A" | "DVI" => Some("DVI"),
        "VGA" => Some("VGA"),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_hal::direct::{DisplayInventory, LinuxDisplayScreen, VirtualDisplay, VirtualPanels};

    /// What a renderer with the monitor `connector` publishes, before and while `virtual_display`
    /// is the desktop: the virtual row comes first and is the only screen, the monitor stays
    /// listed. It goes over the HAL's wire as it does in a session.
    pub(crate) fn published(connector: &str, (width, height, refresh_hz): (u32, u32, f64), virtual_display: Option<VirtualDisplay>) -> LinuxDisplaySnapshot {
        let screen = |name: &str, width, height| LinuxDisplayScreen {
            name: name.into(), outputs: vec![name.into()], optimise_for: name.into(), x: 0, y: 0, width, height, primary: true,
        };
        let mut outputs = vec![LinuxDisplayOutput {
            name: connector.into(), width, height, refresh_hz, active: true, status: "active".into(),
            native: Some((width, height, refresh_hz)), modes: vec![(width, height, refresh_hz)], ..Default::default()
        }];
        let mut screens = vec![screen(connector, width, height)];
        if let Some(v) = virtual_display {
            outputs.insert(0, LinuxDisplayOutput { name: VIRTUAL_OUTPUT.into(), width: v.width, height: v.height, refresh_hz: v.refresh_hz(), active: true, status: "active (virtual)".into(), ..Default::default() });
            screens = vec![screen(VIRTUAL_OUTPUT, v.width, v.height)];
        }
        let sent = LinuxDisplaySnapshot { direct: true, outputs, screens, virtual_display, ..Default::default() };
        let read = DisplayInventory::read(&sent.pack(1.0)).expect("the inventory reads back").snapshot;
        assert_eq!(read, sent);
        read
    }

    fn main_output(inventory: &LinuxDisplaySnapshot) -> Option<DisplayOutputMode> {
        DisplayOutputMode::of_screen(inventory, &inventory.main_screen()?.name)
    }

    /// The same turns on Linux (a DRM connector of a card) and on MakepadOS (no DRM cards).
    #[test]
    fn a_monitor_and_the_virtual_display_take_turns_as_the_desktop() {
        for (connector, label) in [("card1-HDMI-A-1", "HDMI"), ("HDMI-A-1", "HDMI"), ("DP-2", "DisplayPort"), ("card0-eDP-1", "Built-in"), ("FW-1", "FW-1")] {
            let monitor = (3840, 2160, 240.0);
            let physical = DisplayOutputMode::Physical { connector_label: label.into(), width: 3840, height: 2160, refresh_hz: 240.0 };
            assert_eq!(main_output(&published(connector, monitor, None)), Some(physical.clone()));
            let window = VirtualDisplay { width: 2560, height: 1440, refresh_mhz: 120_000, panels: VirtualPanels::Mirror };
            let up = published(connector, monitor, Some(window));
            assert_eq!(main_output(&up), Some(DisplayOutputMode::Virtual { width: 2560, height: 1440, refresh_hz: 120.0 }));
            assert_eq!(DisplayOutputMode::of_screen(&up, connector), None, "the monitor has no screen of its own meanwhile");
            assert_eq!(main_output(&published(connector, monitor, None)), Some(physical));
        }
    }

    #[test]
    fn an_unknown_refresh_is_no_rate_and_no_inventory_is_no_output() {
        let unknown = main_output(&published("HDMI-A-1", (1920, 1080, 0.0), None)).unwrap();
        assert_eq!(unknown.refresh(), None);
        assert_eq!(unknown.to_string(), "HDMI 1920x1080");
        let known = main_output(&published("DP-1", (3840, 2160, 239.995), None)).unwrap();
        assert_eq!(known.refresh(), Some(239.995));
        assert_eq!(known.to_string(), "DisplayPort 3840x2160 at 240 Hz");
        assert_eq!(main_output(&LinuxDisplaySnapshot::default()), None);
        assert_eq!(DisplayOutputMode::of_screen(&LinuxDisplaySnapshot::default(), "desktop"), None);
    }
}
