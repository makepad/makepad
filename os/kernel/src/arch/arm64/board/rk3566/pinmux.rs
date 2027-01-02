//! Pin routes of the Radxa ZERO 3W, rk3566.rk3566-soc-io-map "GPIO and pin routing" and "40-pin
//! header", and the MicroDuck's head bus. A route sets the mux of its pins, their pulls and the group whose input reaches the
//! controller: with the wrong group the receive pins stay dead.
#![forbid(unsafe_code)]

use super::{cru::hiword, gpio::Pin};
use makepad_os_rk3399_soc::{mmio::MmioSpace, SocError, SocResult};

pub const PMU_GRF: u64 = 0xfdc2_0000;
pub const SYS_GRF: u64 = 0xfdc6_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull { None = 0, Up = 1 }

#[derive(Clone, Copy, Debug)]
struct Mux {
    pin: Pin,
    function: u32,
    pull: Pull,
}

/// A field of `SYS_GRF` that picks pin group M0, M1 or M2.
#[derive(Clone, Copy, Debug)]
struct Group {
    reg: u64,
    shift: u32,
    mask: u32,
    value: u32,
}

const fn mux(bank: u8, group: char, n: u8, function: u32, pull: Pull) -> Mux {
    Mux { pin: Pin::new(bank, group, n), function, pull }
}

const fn group(reg: u64, shift: u32, mask: u32, value: u32) -> Option<Group> {
    Some(Group { reg, shift, mask, value })
}

/// What a set of pins is used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// UART2_M0, header pins 8 and 10.
    Console,
    /// I2C4_M0, header pins 27 and 28, with pull-ups on the board.
    Imu,
    /// I2C5_M0, header pins 31 and 29. It needs external pull-ups.
    ImuAlternative,
    /// UART4_M1, header pins 18 and 16.
    ServoUart4,
    /// UART5_M1, header pins 32 and 33.
    ServoUart5,
    /// SPI3_M1, header pins 19, 21, 23 and 24.
    Spi3,
    /// The microSD slot's card detect, low with a card.
    CardDetect,
    /// I2C3_M1 of the MicroDuck's face board, on no header pin.
    HeadBus,
    /// UART3_M1, the MicroDuck's servo bus, on no header pin.
    ServoBus,
    /// PWM8_M0, the MicroDuck's fan.
    Fan,
    /// The speed signal of the MicroDuck's fan, as a GPIO.
    Tach,
    /// The MicroDuck's face button, low while pressed. The board has no use for a pull.
    FaceButton,
    /// I2C2_M1, with the MicroDuck's head camera alone.
    CameraBus,
    /// The head camera's input clock.
    CameraMclk,
    /// The head camera's reset and PWDN, as GPIOs. Both are high while it works.
    CameraControl,
}

/// The routes the boot survey reports. The MicroDuck's later ones connect with their drivers.
pub const ROUTES: [Route; 8] = [Route::Console, Route::Imu, Route::ImuAlternative, Route::ServoUart4,
    Route::ServoUart5, Route::Spi3, Route::CardDetect, Route::HeadBus];

impl Route {
    fn table(self) -> (&'static [Mux], Option<Group>) {
        use Pull::{None as Float, Up};
        match self {
            Self::Console => (const { &[mux(0, 'D', 1, 1, Float), mux(0, 'D', 0, 1, Up)] }, group(0x30c, 10, 3, 0)),
            Self::Imu => (const { &[mux(4, 'B', 2, 1, Float), mux(4, 'B', 3, 1, Float)] }, group(0x304, 2, 1, 0)),
            Self::ImuAlternative => (const { &[mux(3, 'B', 4, 4, Float), mux(3, 'B', 3, 4, Float)] }, group(0x304, 4, 1, 0)),
            Self::ServoUart4 => (const { &[mux(3, 'B', 2, 4, Float), mux(3, 'B', 1, 4, Up)] }, group(0x30c, 14, 1, 1)),
            Self::ServoUart5 => (const { &[mux(3, 'C', 2, 4, Float), mux(3, 'C', 3, 4, Up)] }, group(0x310, 0, 1, 1)),
            Self::Spi3 => (const { &[mux(4, 'C', 3, 2, Float), mux(4, 'C', 5, 2, Float), mux(4, 'C', 2, 2, Float), mux(4, 'C', 6, 2, Float)] },
                group(0x30c, 6, 1, 1)),
            Self::CardDetect => (const { &[mux(0, 'A', 4, 0, Up)] }, None),
            Self::HeadBus => (const { &[mux(3, 'B', 5, 4, Float), mux(3, 'B', 6, 4, Float)] }, group(0x304, 0, 1, 1)),
            Self::ServoBus => (const { &[mux(3, 'B', 7, 4, Float), mux(3, 'C', 0, 4, Up)] }, group(0x30c, 12, 1, 1)),
            Self::Fan => (const { &[mux(3, 'B', 1, 5, Float)] }, None),
            Self::Tach => (const { &[mux(3, 'B', 0, 0, Up)] }, None),
            Self::FaceButton => (const { &[mux(4, 'D', 0, 0, Float)] }, None),
            Self::CameraBus => (const { &[mux(4, 'B', 4, 1, Float), mux(4, 'B', 5, 1, Float)] }, group(0x300, 14, 1, 1)),
            Self::CameraMclk => (const { &[mux(4, 'C', 0, 1, Float)] }, None),
            Self::CameraControl => (const { &[mux(4, 'C', 1, 0, Float), mux(3, 'C', 6, 0, Float)] }, None),
        }
    }

    /// The route that uses exactly these header pins, in any order.
    pub fn on_header(pins: &[u8]) -> SocResult<Self> {
        for &p in pins { header_pin(p)?; }
        ROUTES.into_iter().find(|r| {
            let used = r.table().0;
            used.len() == pins.len() && used.iter().all(|m| pins.iter().any(|&p| header_pin(p) == Ok(m.pin)))
        }).ok_or(SocError::InvalidArg)
    }

    /// The GPIO pads of the route.
    pub fn pins(self) -> impl Iterator<Item = Pin> { self.table().0.iter().map(|m| m.pin) }

    /// Connects the route. The mux comes last, so a pin meets a controller that already listens
    /// to it. The console's belongs to the loader and is only ever checked.
    pub fn connect(self, io: &impl MmioSpace) -> SocResult<()> {
        if self == Self::Console { return Err(SocError::ReadOnly); }
        let (pins, group) = self.table();
        if let Some(g) = group { io.write32(SYS_GRF + g.reg, hiword(g.mask << g.shift, g.value << g.shift)); }
        for m in pins {
            let (reg, shift) = pull_field(m.pin);
            io.write32(reg, hiword(3 << shift, (m.pull as u32) << shift));
        }
        for m in pins {
            let (reg, shift) = mux_field(m.pin);
            io.write32(reg, hiword(0x7 << shift, m.function << shift));
        }
        Ok(())
    }

    /// The writes that bring the route's pins and its group back to how they are now, the muxes first. Only
    /// reads.
    pub fn undo(self, io: &impl MmioSpace) -> [Option<(u64, u32)>; 9] {
        let (pins, group) = self.table();
        let now = |(reg, shift): (u64, u32), mask: u32| (reg, hiword(mask << shift, io.read32(reg) & mask << shift));
        let mut writes = pins.iter().map(|m| now(mux_field(m.pin), 7))
            .chain(pins.iter().map(|m| now(pull_field(m.pin), 3)))
            .chain(group.map(|g| now((SYS_GRF + g.reg, g.shift), g.mask)));
        core::array::from_fn(|_| writes.next())
    }

    /// Whether the mux and the group are as the route wants them. Only reads.
    pub fn is_connected(self, io: &impl MmioSpace) -> bool {
        let (pins, group) = self.table();
        group.is_none_or(|g| io.read32(SYS_GRF + g.reg) >> g.shift & g.mask == g.value)
            && pins.iter().all(|m| { let (reg, shift) = mux_field(m.pin); io.read32(reg) >> shift & 7 == m.function })
    }

    /// Whether any pad of the route has the route's function, whatever the group says. Only reads.
    pub fn has_connected_pad(self, io: &impl MmioSpace) -> bool {
        self.table().0.iter().any(|m| { let (reg, shift) = mux_field(m.pin); io.read32(reg) >> shift & 7 == m.function })
    }
}

/// The register and first bit of a pin's function: 3 bits in a slot of 4, four pins a register.
fn mux_field(pin: Pin) -> (u64, u32) {
    let (bank, index) = (u64::from(pin.bank()), u64::from(pin.index()));
    let base = if bank == 0 { PMU_GRF } else { SYS_GRF + 0x20 * (bank - 1) };
    (base + index / 4 * 4, (index % 4 * 4) as u32)
}

/// The register and first bit of a pin's pull: 2 bits, eight pins a register.
fn pull_field(pin: Pin) -> (u64, u32) {
    let (bank, index) = (u64::from(pin.bank()), u64::from(pin.index()));
    let base = if bank == 0 { PMU_GRF + 0x20 } else { SYS_GRF + 0x80 + 0x10 * (bank - 1) };
    (base + index / 8 * 4, (index % 8 * 2) as u32)
}

/// The pad behind a pin of the 40-pin header. Power and ground have none. Pin 26 is refused: the
/// schematic connects GPIO4_D1, the vendor's pin table nothing.
pub fn header_pin(number: u8) -> SocResult<Pin> {
    Ok(match number {
        3 => Pin::new(1, 'A', 0),
        5 => Pin::new(1, 'A', 1),
        7 => Pin::new(3, 'C', 4),
        8 => Pin::new(0, 'D', 1),
        10 => Pin::new(0, 'D', 0),
        11 => Pin::new(3, 'A', 1),
        12 => Pin::new(3, 'A', 3),
        13 => Pin::new(3, 'A', 2),
        15 => Pin::new(3, 'B', 0),
        16 => Pin::new(3, 'B', 1),
        18 => Pin::new(3, 'B', 2),
        19 => Pin::new(4, 'C', 3),
        21 => Pin::new(4, 'C', 5),
        22 => Pin::new(3, 'C', 1),
        23 => Pin::new(4, 'C', 2),
        24 => Pin::new(4, 'C', 6),
        27 => Pin::new(4, 'B', 2),
        28 => Pin::new(4, 'B', 3),
        29 => Pin::new(3, 'B', 3),
        31 => Pin::new(3, 'B', 4),
        32 => Pin::new(3, 'C', 2),
        33 => Pin::new(3, 'C', 3),
        35 => Pin::new(3, 'A', 4),
        36 => Pin::new(3, 'A', 7),
        37 => Pin::new(1, 'A', 4),
        38 => Pin::new(3, 'A', 6),
        40 => Pin::new(3, 'A', 5),
        26 => return Err(SocError::NoDevice),
        _ => return Err(SocError::InvalidArg),
    })
}
