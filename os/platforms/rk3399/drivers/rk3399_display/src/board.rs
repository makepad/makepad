//! What the display blocks need from the rest of the board: GPIO lines, the backlight PWM and
//! the pixel clocks (CRU), plus the timing description shared by the VOP, DSI and HDMI.

/// One RK3399 GPIO line: bank 0..4, index 0..31 (`A0` = 0, `B0` = 8, `C0` = 16, `D0` = 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    pub bank: u8,
    pub idx: u8,
}

impl Pin {
    pub const fn new(bank: u8, port: char, n: u8) -> Self {
        let p = match port {
            'A' => 0,
            'B' => 1,
            'C' => 2,
            'D' => 3,
            _ => panic!("GPIO port must be A..D"),
        };
        Self { bank, idx: p * 8 + n }
    }
}

pub const PANEL_RESET: Pin = Pin::new(1, 'C', 4);
pub const BACKLIGHT_EN: Pin = Pin::new(1, 'C', 2);
pub const BACKLIGHT_PERIOD_NS: u32 = 25_000;

pub trait DisplayBoard {
    /// Drives a line (physical level).
    fn set_gpio(&mut self, pin: Pin, high: bool);
    /// Backlight PWM0: period and high time in ns.
    fn set_pwm(&mut self, period_ns: u32, duty_ns: u32);
    /// The VOP's pixel clock (`vop` 0 = VOPB, 1 = VOPL). Returns the rate actually set.
    fn set_dclk(&mut self, vop: u8, hz: u64) -> u64;
}

/// A video mode. Porches and sync widths in pixels / lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub pixel_hz: u64,
    pub hactive: u32,
    pub hfp: u32,
    pub hsync: u32,
    pub hbp: u32,
    pub vactive: u32,
    pub vfp: u32,
    pub vsync: u32,
    pub vbp: u32,
    pub hsync_high: bool,
    pub vsync_high: bool,
}

impl Timing {
    /// The board's panel (JD9365, 1024x600, 68 MHz).
    pub const PANEL_1024X600: Self = Self { pixel_hz: 68_000_000, hactive: 1024, hfp: 20, hsync: 20, hbp: 20, vactive: 600, vfp: 30, vsync: 4, vbp: 10, hsync_high: false, vsync_high: false };
    /// CEA-861 VIC 16.
    pub const CEA_1080P60: Self = Self { pixel_hz: 148_500_000, hactive: 1920, hfp: 88, hsync: 44, hbp: 148, vactive: 1080, vfp: 4, vsync: 5, vbp: 36, hsync_high: true, vsync_high: true };

    pub const fn htotal(&self) -> u32 {
        self.hactive + self.hfp + self.hsync + self.hbp
    }
    pub const fn vtotal(&self) -> u32 {
        self.vactive + self.vfp + self.vsync + self.vbp
    }
    /// Refresh rate in millihertz.
    pub const fn refresh_mhz(&self) -> u64 {
        self.pixel_hz * 1000 / (self.htotal() as u64 * self.vtotal() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_and_refresh() {
        let p = Timing::PANEL_1024X600;
        assert_eq!((p.htotal(), p.vtotal()), (1084, 644));
        assert_eq!(p.refresh_mhz(), 97_407, "68 MHz over 1084 x 644");
        let h = Timing::CEA_1080P60;
        assert_eq!((h.htotal(), h.vtotal(), h.refresh_mhz()), (2200, 1125, 60_000));
        assert_eq!((PANEL_RESET.idx, BACKLIGHT_EN.idx), (20, 18));
    }
}
