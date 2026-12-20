//! The HDMI protocol converter's power and reset lines on t8132 (`dp2hdmi-gpio0`): three SMC
//! keys of the `smc-pmu` provider and the `aop-gpio` hot-plug input, as sequences over
//! [`PconBus`].
//!
//! Each key holds four bytes: the device tree's base payload with bytes `[1:0]` replaced by the
//! line's argument (`0` or `1`). The converter needs `hdmi_pwr_en` and `dp2hdmi_pwr_en` on and
//! its reset released before the DCP can reach it over DP-AUX. [`power_up`] records the boot
//! values first; [`restore`] puts them back before a kexec.
//!
//! Layouts and timing follow `docs/hw-specs/apple-m4-t8132.md` §10.2.
#![forbid(unsafe_code)]

/// One converter control line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PconKey {
    /// `function-hdmi_pwr_en`: the connector's +5 V rail.
    HdmiPower,
    /// `function-dp2hdmi_pwr_en`: the converter's supply.
    ConverterPower,
    /// `function-reset`: active-low reset, argument `1` asserts it.
    Reset,
}

impl PconKey {
    pub const ALL: [Self; 3] = [Self::HdmiPower, Self::ConverterPower, Self::Reset];

    /// The SMC key name.
    pub const fn name(self) -> [u8; 4] {
        match self {
            Self::HdmiPower => *b"gP0f",
            Self::ConverterPower => *b"gP1a",
            Self::Reset => *b"gP10",
        }
    }

    /// The trailing four bytes of the line's device-tree function payload.
    const fn base(self) -> [u8; 4] {
        match self {
            Self::HdmiPower => [0, 0, 0x80, 0],
            Self::ConverterPower => [0, 0, 0, 0],
            Self::Reset => [0, 0, 1, 0],
        }
    }

    /// The key value that drives the line with `arg` (`1` = power on / reset asserted).
    pub const fn value(self, arg: u16) -> [u8; 4] {
        let [lo, hi] = arg.to_le_bytes();
        let [_, _, b2, b3] = self.base();
        [lo, hi, b2, b3]
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// The three key values, indexed by [`PconKey`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PconSnapshot(pub [[u8; 4]; 3]);

impl PconSnapshot {
    pub const fn get(&self, key: PconKey) -> [u8; 4] {
        self.0[key.index()]
    }

    /// True if the line is driven with argument `1`.
    pub const fn is_set(&self, key: PconKey) -> bool {
        self.get(key)[0] & 1 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PconError {
    Read(PconKey),
    Write(PconKey),
}

/// The SMC keys and the hot-plug pin. The kernel binds it to a write-enabled SMC session and
/// the `aop-gpio` pin register; host tests bind it to a model.
pub trait PconBus {
    fn read(&mut self, key: PconKey) -> Result<[u8; 4], PconError>;
    fn write(&mut self, key: PconKey, value: [u8; 4]) -> Result<(), PconError>;
    /// The hot-plug pin (bit 0 of its register), None when it cannot be read.
    fn hpd(&mut self) -> Option<bool>;
    fn delay_ms(&mut self, ms: u32);
}

/// Hot-plug debounce, and the time the converter stays off in a power cycle.
pub const SETTLE_MS: u32 = 100;

/// What [`power_up`] found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PconReport {
    pub boot: PconSnapshot,
    pub hpd_before: Option<bool>,
    pub hpd_after: Option<bool>,
    /// The reset line was asserted at boot and was released.
    pub reset_released: bool,
    /// The hot-plug pin stayed low with power on, so the converter was power-cycled once.
    pub power_cycled: bool,
    /// Key writes made; `0` means the boot firmware had already powered the converter.
    pub writes: u32,
}

fn drive(bus: &mut impl PconBus, key: PconKey, now: [u8; 4], want: [u8; 4], writes: &mut u32) -> Result<(), PconError> {
    if now != want {
        bus.write(key, want)?;
        *writes += 1;
    }
    Ok(())
}

/// Records the boot values, releases a held reset, powers the rail and the converter, and
/// waits one debounce interval for the hot-plug pin. If the pin is still low, the converter is
/// power-cycled once (off, 100 ms, on) without touching the reset line.
pub fn power_up(bus: &mut impl PconBus) -> Result<PconReport, PconError> {
    let mut boot = PconSnapshot::default();
    for key in PconKey::ALL {
        boot.0[key.index()] = bus.read(key)?;
    }
    let hpd_before = bus.hpd();
    let mut writes = 0;
    let reset_released = boot.is_set(PconKey::Reset);
    drive(bus, PconKey::Reset, boot.get(PconKey::Reset), PconKey::Reset.value(0), &mut writes)?;
    drive(bus, PconKey::HdmiPower, boot.get(PconKey::HdmiPower), PconKey::HdmiPower.value(1), &mut writes)?;
    let converter = PconKey::ConverterPower;
    drive(bus, converter, boot.get(converter), converter.value(1), &mut writes)?;
    if writes != 0 {
        bus.delay_ms(SETTLE_MS);
    }
    let mut hpd_after = bus.hpd();
    let power_cycled = hpd_after == Some(false);
    if power_cycled {
        bus.write(converter, converter.value(0))?;
        bus.delay_ms(SETTLE_MS);
        bus.write(converter, converter.value(1))?;
        writes += 2;
        bus.delay_ms(SETTLE_MS);
        hpd_after = bus.hpd();
    }
    Ok(PconReport { boot, hpd_before, hpd_after, reset_released, power_cycled, writes })
}

/// Writes back every key that differs from `boot`, in the reverse of [`power_up`]'s order
/// (converter, rail, reset). Returns how many keys were written.
pub fn restore(bus: &mut impl PconBus, boot: &PconSnapshot) -> Result<u32, PconError> {
    let mut writes = 0;
    for key in [PconKey::ConverterPower, PconKey::HdmiPower, PconKey::Reset] {
        let now = bus.read(key)?;
        drive(bus, key, now, boot.get(key), &mut writes)?;
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Keys as plain values; the hot-plug pin rises once the converter has been on `rise_after`
    /// times.
    struct Model {
        keys: [[u8; 4]; 3],
        log: Vec<(PconKey, [u8; 4])>,
        delays: Vec<u32>,
        powered_ons: u32,
        rise_after: u32,
        fail_write: Option<PconKey>,
    }

    impl Model {
        fn boot(keys: [[u8; 4]; 3], rise_after: u32) -> Self {
            Self { keys, log: Vec::new(), delays: Vec::new(), powered_ons: 0, rise_after, fail_write: None }
        }
    }

    impl PconBus for Model {
        fn read(&mut self, key: PconKey) -> Result<[u8; 4], PconError> {
            Ok(self.keys[key.index()])
        }
        fn write(&mut self, key: PconKey, value: [u8; 4]) -> Result<(), PconError> {
            if self.fail_write == Some(key) {
                return Err(PconError::Write(key));
            }
            if key == PconKey::ConverterPower && value[0] == 1 {
                self.powered_ons += 1;
            }
            self.keys[key.index()] = value;
            self.log.push((key, value));
            Ok(())
        }
        fn hpd(&mut self) -> Option<bool> {
            let on = self.keys[PconKey::ConverterPower.index()][0] == 1 && self.keys[PconKey::HdmiPower.index()][0] == 1;
            Some(on && self.powered_ons >= self.rise_after)
        }
        fn delay_ms(&mut self, ms: u32) {
            self.delays.push(ms);
        }
    }

    const OFF: [[u8; 4]; 3] = [[0, 0, 0x80, 0], [0, 0, 0, 0], [0, 0, 1, 0]];

    #[test]
    fn key_names_and_values_follow_the_device_tree() {
        assert_eq!(PconKey::HdmiPower.name(), *b"gP0f");
        assert_eq!(u32::from_be_bytes(PconKey::ConverterPower.name()), 0x6750_3161);
        assert_eq!(PconKey::Reset.name(), *b"gP10");
        assert_eq!(PconKey::HdmiPower.value(1), [1, 0, 0x80, 0]);
        assert_eq!(PconKey::HdmiPower.value(0), [0, 0, 0x80, 0]);
        assert_eq!(PconKey::ConverterPower.value(1), [1, 0, 0, 0]);
        assert_eq!(PconKey::Reset.value(0), [0, 0, 1, 0], "reset deasserted");
        assert_eq!(PconKey::Reset.value(1), [1, 0, 1, 0], "reset asserted");
    }

    #[test]
    fn powers_rail_and_converter_and_waits_for_hot_plug() {
        let mut m = Model::boot(OFF, 1);
        let r = power_up(&mut m).unwrap();
        assert_eq!(r.boot, PconSnapshot(OFF));
        assert_eq!(m.log, [(PconKey::HdmiPower, [1, 0, 0x80, 0]), (PconKey::ConverterPower, [1, 0, 0, 0])], "reset already released");
        assert_eq!((r.hpd_before, r.hpd_after, r.power_cycled, r.reset_released, r.writes), (Some(false), Some(true), false, false, 2));
        assert_eq!(m.delays, [SETTLE_MS], "one debounce interval");

        m.log.clear();
        assert_eq!(restore(&mut m, &r.boot), Ok(2));
        assert_eq!(m.log, [(PconKey::ConverterPower, OFF[1]), (PconKey::HdmiPower, OFF[0])], "converter, then rail");
        assert_eq!(m.keys, OFF);
        assert_eq!(restore(&mut m, &r.boot), Ok(0), "nothing changed since");
    }

    #[test]
    fn already_powered_converter_is_left_alone() {
        let on = [[1, 0, 0x80, 0], [1, 0, 0, 0], [0, 0, 1, 0]];
        let mut m = Model::boot(on, 0);
        let r = power_up(&mut m).unwrap();
        assert!(m.log.is_empty() && m.delays.is_empty());
        assert_eq!((r.hpd_before, r.hpd_after, r.writes), (Some(true), Some(true), 0));
        assert_eq!(restore(&mut m, &r.boot), Ok(0));
    }

    #[test]
    fn held_reset_is_released_and_a_silent_converter_power_cycled_once() {
        let mut keys = OFF;
        keys[PconKey::Reset.index()] = PconKey::Reset.value(1);
        let mut m = Model::boot(keys, 2);
        let r = power_up(&mut m).unwrap();
        assert!(r.reset_released && r.power_cycled);
        assert_eq!(m.log, [
            (PconKey::Reset, [0, 0, 1, 0]),
            (PconKey::HdmiPower, [1, 0, 0x80, 0]),
            (PconKey::ConverterPower, [1, 0, 0, 0]),
            (PconKey::ConverterPower, [0, 0, 0, 0]),
            (PconKey::ConverterPower, [1, 0, 0, 0]),
        ]);
        assert_eq!(m.delays, [SETTLE_MS; 3], "debounce, off time, debounce");
        assert_eq!((r.hpd_after, r.writes), (Some(true), 5));
        restore(&mut m, &r.boot).unwrap();
        assert_eq!(m.keys, keys, "reset asserted again, as at boot");
    }

    #[test]
    fn a_refused_write_stops_the_sequence() {
        let mut m = Model::boot(OFF, 1);
        m.fail_write = Some(PconKey::HdmiPower);
        assert_eq!(power_up(&mut m), Err(PconError::Write(PconKey::HdmiPower)));
        assert!(m.log.is_empty(), "the converter is not powered without its rail");
    }
}
