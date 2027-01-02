//! Brings up the ports the robot uses: clock, reset, pins, then the shared driver, in that order.
#![forbid(unsafe_code)]

use super::{cru::{hiword, Block, Cru, UartClock, CRU, XIN24M_HZ}, gpio::Bank, pinmux::{Route, PMU_GRF}};
use makepad_os_rk3399_soc::{i2c::{I2c, CON}, mmio::MmioSpace, uart::{self, Uart}, SocError, SocResult};

/// SCL low for 5 and high for 3 units of 8 input clocks: 375 kHz from the crystal, and the 1.3 us
/// low that fast mode needs.
pub const I2C_LOW: u16 = 4;
pub const I2C_HIGH: u16 = 2;
/// The controller version the register map describes.
const I2C_VERSION: u32 = 3;
/// What I2C2 and I2C3 report on RK3566 silicon.
const RK3566_I2C_VERSION: u32 = 4;
const HEAD_BUS: u64 = 0xfe5c_0000;
/// The MicroDuck's I2C2.
pub const CAMERA_BUS: u64 = 0xfe5b_0000;

/// The I2C port the IMU is on, by the header pins it is wired to.
pub fn imu_bus<M: MmioSpace + Copy>(io: M, header: &[u8]) -> SocResult<I2c<M>> {
    let route = Route::on_header(header)?;
    let (port, base) = match route {
        Route::Imu => (4, 0xfe5d_0000),
        Route::ImuAlternative => (5, 0xfe5e_0000),
        _ => return Err(SocError::InvalidArg),
    };
    i2c_bus(io, route, port, base, |version| version == I2C_VERSION)
}

/// The MicroDuck's I2C3: its LED drivers and the head's IMU.
///
/// The manual says version 3, the silicon 4, with the same registers as far as they are used here.
/// Every user first reads the identity of its chip, which a controller with other registers cannot return.
pub fn head_bus<M: MmioSpace + Copy>(io: M) -> SocResult<I2c<M>> {
    i2c_bus(io, Route::HeadBus, 3, HEAD_BUS, |version| matches!(version, I2C_VERSION | RK3566_I2C_VERSION))
}

/// Whether `VCCIO6`, the camera's pads, is confirmed to be at 1.8 V: 1.8 V on, 2.5 V, 3.3 V and the
/// pads' test mode off. A wrong level can damage the pads, so anything else counts as unconfirmed and is
/// never corrected here. It only reads.
pub fn vccio6_is_1v8(io: &impl MmioSpace) -> bool {
    const V1_8: u32 = 1 << 6;
    const V2_5: u32 = 1 << 13;
    const V3_3: u32 = 1 << 6;
    const IDDQ: u32 = 1 << 13;
    let (low, high) = (io.read32(PMU_GRF + 0x140), io.read32(PMU_GRF + 0x144));
    low & (V1_8 | V2_5) == V1_8 && high & (V3_3 | IDDQ) == 0
}

/// The MicroDuck's I2C2, with the head camera. `ReadOnly`, with nothing written, unless its pads are
/// confirmed at 1.8 V. As for `head_bus`, a user first reads the identity of its chip.
pub fn camera_bus<M: MmioSpace + Copy>(io: M) -> SocResult<I2c<M>> {
    if !vccio6_is_1v8(&io) { return Err(SocError::ReadOnly); }
    i2c_bus(io, Route::CameraBus, 2, CAMERA_BUS, |version| matches!(version, I2C_VERSION | RK3566_I2C_VERSION))
}

/// The `CON` register of I2C3 with its version, for the log. `None` while its clock is off.
pub fn head_bus_con<M: MmioSpace + Copy>(io: M) -> Option<u32> {
    Cru::new(io).is_enabled(Block::I2c(3)).is_ok_and(|on| on).then(|| io.read32(HEAD_BUS + CON))
}

fn i2c_bus<M: MmioSpace + Copy>(io: M, route: Route, port: u8, base: u64, accepts: fn(u32) -> bool) -> SocResult<I2c<M>> {
    let cru = Cru::new(io);
    let hz = cru.set_i2c_24m();
    cru.enable(Block::I2c(port))?;
    cru.reset(Block::I2c(port))?;
    route.connect(&io)?;
    let mut bus = I2c::new(io, base);
    if !accepts(bus.version()) { return Err(SocError::NoDevice); }
    bus.init_divisors(hz, I2C_LOW, I2C_HIGH);
    Ok(bus)
}

/// The UART of a directly wired servo bus. Its external buffer's direction is the caller's.
/// Every rate but the crystal's needs the USB PHY's PLL, which must already run.
pub fn servo_uart<M: MmioSpace + Copy>(io: M, header: &[u8], baud: u64) -> SocResult<Uart<M>> {
    let route = Route::on_header(header)?;
    let (port, base) = match route {
        Route::ServoUart4 => (4, 0xfe68_0000),
        Route::ServoUart5 => (5, 0xfe69_0000),
        _ => return Err(SocError::InvalidArg),
    };
    uart(io, route, port, base, UartClock::for_baud(baud)?, baud)
}

/// The MicroDuck's servo bus.
pub const SERVO_BUS: u64 = 0xfe67_0000;

/// The MicroDuck's UART3, which `imu_to_dxl` shares with the servos. 1 Mbaud comes from the GPLL.
pub fn servo_bus<M: MmioSpace + Copy>(io: M, baud: u64) -> SocResult<()> { uart(io, Route::ServoBus, 3, SERVO_BUS, UartClock::for_servo_baud(baud)?, baud).map(|_| ()) }

/// How the loader left the servo bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServoBusState {
    /// The gates of its bus clock, divided clock and output are open. Whether the selected source runs
    /// is another matter.
    pub gates_open: bool,
    pub held_in_reset: bool,
    /// The raw clock selector, [13:12] output and [9:8] source.
    pub clock_select: u32,
    /// The raw fractional divider.
    pub clock_fraction: u32,
    /// The USB PHY's reference and register clocks run. Its PLL's own state is in no register we know.
    pub usb_phy_clocked: bool,
    pub connected: bool,
    /// The levels at the TX and RX pads. `None`: the bank may not be read.
    pub pads: Option<[bool; 2]>,
    /// Line control and UART status. `None`: the port may not be read, or its clock is not known to run.
    pub port: Option<[u32; 2]>,
}

impl ServoBusState {
    /// Whether the port's clock is set up for [`rt_board::BAUD`](super::rt_board::BAUD) as the stock system does
    /// it, and its gates are open: 480 MHz over 30. It does not say that the PLL behind it runs.
    pub fn is_set_for_1m(&self) -> bool {
        const DIVIDED_USB480M_30: u32 = 2 << 8 | 29;
        self.gates_open && !self.held_in_reset && self.usb_phy_clocked && self.clock_select & (3 << 12 | 3 << 8 | 0x7f) == DIVIDED_USB480M_30
    }

    fn write_clock(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let source = ["gpll", "cpll", "usb480m", "reserved"][(self.clock_select >> 8 & 3) as usize];
        let div = (self.clock_select & 0x7f) + 1;
        match self.clock_select >> 12 & 3 {
            0 => write!(f, "{source}/{div}"),
            1 => write!(f, "{source}/{div}*frac"),
            2 => f.write_str("xin24m"),
            _ => f.write_str("reserved"),
        }
    }
}

/// Looks at the servo bus as the loader left it, by reads alone. rk3566.microduck-face-board-v1 "Servo bus".
pub fn servo_bus_state<M: MmioSpace + Copy>(io: M) -> ServoBusState {
    let cru = Cru::new(io);
    let runs = |block| cru.is_enabled(block).unwrap_or(false);
    let (gates_open, held_in_reset) = (runs(Block::Uart(3)), cru.is_held(Block::Uart(3)).unwrap_or(true));
    let clock_select = cru.uart_clock_select(3).unwrap_or(0);
    // The divided and the fractional clock both come from a PLL, whose state is in no register we know,
    // and the fractional one has a gate of its own. Only the crystal is sure to run.
    let on_crystal = clock_select >> 12 & 3 == 2;
    let level = |bank: &Bank<M>, pin| bank.read(pin).ok();
    ServoBusState {
        gates_open,
        held_in_reset,
        clock_select,
        clock_fraction: cru.uart_clock_fraction(3).unwrap_or(0),
        usb_phy_clocked: runs(Block::Usb3Phy),
        connected: Route::ServoBus.is_connected(&io),
        pads: runs(Block::Gpio(3)).then(|| Bank::open(io, 3).ok()).flatten().and_then(|bank| {
            let mut pins = Route::ServoBus.pins();
            Some([level(&bank, pins.next()?)?, level(&bank, pins.next()?)?])
        }),
        // Neither register changes the line or takes a byte when read.
        port: (gates_open && on_crystal && !held_in_reset).then(|| [uart::LCR, uart::USR].map(|reg| io.read32(SERVO_BUS + reg))),
    }
}

impl core::fmt::Display for ServoBusState {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "nothing sent, gates open={} reset={} select={:#x} frac={:#x} sclk=", self.gates_open, self.held_in_reset, self.clock_select, self.clock_fraction)?;
        self.write_clock(f)?;
        write!(f, " set_for_1mbaud={}, USB PHY clocks on={} (usb480m PLL state: no known register), connected={}", self.is_set_for_1m(),
            self.usb_phy_clocked, self.connected)?;
        if let Some([tx, rx]) = self.pads { write!(f, ", pads TX={} RX={}", u8::from(tx), u8::from(rx))?; }
        match self.port {
            Some([lcr, usr]) => write!(f, ", LCR={lcr:#x} USR={usr:#x}"),
            None => f.write_str(", port not read"),
        }
    }
}

fn uart<M: MmioSpace + Copy>(io: M, route: Route, port: u8, base: u64, clock: UartClock, baud: u64) -> SocResult<Uart<M>> {
    let cru = Cru::new(io);
    let hz = cru.set_uart_clock(port, clock)?;
    cru.enable(Block::Uart(port))?;
    cru.reset(Block::Uart(port))?;
    let mut uart = Uart::new(io, base);
    uart.init(hz, baud)?;
    route.connect(&io)?;
    Ok(uart)
}

/// The microSD controller out of reset on the crystal, to identify a card. Returns its clock.
pub fn sd_slot<M: MmioSpace + Copy>(io: M) -> SocResult<u64> {
    let cru = Cru::new(io);
    let hz = cru.set_sdmmc_source(0, XIN24M_HZ)?;
    cru.enable(Block::Sdmmc(0))?;
    cru.reset(Block::Sdmmc(0))?;
    Ok(hz)
}

/// The USB3 and USB 2.0 host controllers out of reset, if the loader left their domains on.
pub fn usb_hosts<M: MmioSpace + Copy>(io: M) -> SocResult<()> {
    let cru = Cru::new(io);
    for block in [Block::Usb3(1), Block::Usb2Hosts] {
        cru.enable(block)?;
        cru.reset(block)?;
    }
    Ok(())
}

/// Clocks the OTG controller and joins it to its USB 2.0 PHY alone, rk3566.rk3566-soc-io-map
/// "Controllers". Refused while its power domain is off.
pub fn usb_device<M: MmioSpace + Copy>(io: M) -> SocResult<()> {
    /// USBPHY_U3_GRF. Write-masked, bit 0: this register instead of the controller drives the PHY.
    const PHY_CONTROL: u64 = 0xfdca_0000;
    /// Write-masked, bit 0: no SuperSpeed port, 7: clock from the USB 2.0 PHY, [15:12]: SuperSpeed ports.
    const PORT_CONTROL: u64 = 0xfdc5_0104;
    /// The controller's reset.
    const RESET: (u64, u32) = (CRU + 0x424, 1 << 4);
    const RESET_US: u64 = 10;
    let cru = Cru::new(io);
    cru.enable(Block::Usb3(0))?;
    // A write to PHY_CONTROL without its clock can hang the bus. Writes to two blocks may overtake
    // each other, so the wait below also gives the gate its time.
    cru.enable(Block::Usb3Phy)?;
    // The ports change while the core is held in reset, which `Cru::reset` does not stay in.
    io.write32(RESET.0, hiword(RESET.1, RESET.1));
    io.delay_us(RESET_US);
    io.write32(PORT_CONTROL, hiword(0xf << 12 | 1 << 7 | 1, 1 << 7 | 1));
    io.write32(PHY_CONTROL, hiword(1, 0));
    io.delay_us(RESET_US);
    io.write32(RESET.0, hiword(RESET.1, 0));
    io.delay_us(RESET_US);
    Ok(())
}

/// Whether a card is in the microSD slot.
pub fn card_present<M: MmioSpace + Copy>(io: M) -> SocResult<bool> {
    Cru::new(io).enable(Block::Gpio(0))?;
    Route::CardDetect.connect(&io)?;
    let bank = Bank::open(io, 0)?;
    let pin = Route::CardDetect.pins().next().ok_or(SocError::NoDevice)?;
    bank.set_input(pin)?;
    Ok(!bank.read(pin)?)
}
