//! Battery and power source, read-only, and the low-battery advisory.
//!
//! Every field is decoded by the type and width the SMC reports for its key on each read: firmware
//! updates have changed widths under unchanged key names. A field is `None` when the key is absent,
//! refused, short, all ones or out of range, so a bad read never looks like an empty battery.
//!
//! Cost: [`Smc::read_power`] makes at most two requests per field and stops at the first timeout.

use makepad_os_core::drv::Clock;

use crate::key;
use crate::smc::{Smc, SmcError, SmcLink};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSource {
    External,
    Battery,
}

/// The `CHNC` status mask. Bits without a method here are kept in the raw value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChargeStatus(pub u64);

impl ChargeStatus {
    pub const fn battery_full(self) -> bool {
        self.0 & (1 << 0 | 1 << 18) != 0
    }
    pub const fn charger_absent(self) -> bool {
        self.0 & 1 << 7 != 0
    }
    pub const fn manager_busy(self) -> bool {
        self.0 & 1 << 23 != 0
    }
    pub const fn at_charge_limit(self) -> bool {
        self.0 & 1 << 24 != 0
    }
}

/// One sample of the power keys. A desktop has no battery fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerReading {
    pub source: Option<PowerSource>,
    pub adapter_mv: Option<u32>,
    /// Input current limit.
    pub adapter_ma: Option<u32>,
    /// Input power limit.
    pub adapter_mw: Option<u32>,
    pub battery_mv: Option<u32>,
    pub percent: Option<u8>,
    pub full: Option<bool>,
    pub minutes_to_empty: Option<u16>,
    pub minutes_to_full: Option<u16>,
    pub charge_status: Option<ChargeStatus>,
}

impl<L: SmcLink, C: Clock> Smc<L, C> {
    /// Samples the battery and the power source. An error means the SMC did not answer.
    pub fn read_power(&mut self) -> Result<PowerReading, SmcError> {
        let word = |v: Option<u64>| v.and_then(|v| u32::try_from(v).ok());
        // 0xffff means unavailable at any key width.
        let minutes = |v: Option<u64>| v.and_then(|v| u16::try_from(v).ok()).filter(|&m| m != u16::MAX);
        Ok(PowerReading {
            source: self.read_flag(key::EXTERNAL_POWER)?.map(|on| if on { PowerSource::External } else { PowerSource::Battery }),
            adapter_mv: word(self.read_quantity(key::ADAPTER_MILLIVOLTS)?),
            adapter_ma: word(self.read_quantity(key::ADAPTER_MILLIAMPS)?),
            adapter_mw: word(self.read_quantity(key::ADAPTER_MILLIWATTS)?),
            battery_mv: self.battery_millivolts()?,
            percent: self.read_quantity(key::BATTERY_PERCENT)?.filter(|&p| p <= 100).map(|p| p as u8),
            full: self.read_flag(key::BATTERY_FULL)?,
            minutes_to_empty: minutes(self.read_quantity(key::MINUTES_TO_EMPTY)?),
            minutes_to_full: minutes(self.read_quantity(key::MINUTES_TO_FULL)?),
            charge_status: self.read_quantity(key::CHARGE_STATUS)?.map(ChargeStatus),
        })
    }
}

/// Reports changes of power source between samples.
#[derive(Clone, Copy, Debug, Default)]
pub struct PowerSourceTracker {
    last: Option<PowerSource>,
}

impl PowerSourceTracker {
    /// The new source when it differs from the last known one. An unknown source is no change,
    /// and neither is the first known one.
    pub fn observe(&mut self, source: Option<PowerSource>) -> Option<PowerSource> {
        let source = source?;
        let last = self.last.replace(source);
        last.is_some_and(|last| last != source).then_some(source)
    }
}

/// A charge level: reached only when both indicators are at or below their limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChargeLevel {
    pub percent: u8,
    pub minutes_to_empty: u16,
}

/// MakepadOS policy, not a hardware property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowBatteryPolicy {
    pub low: ChargeLevel,
    pub critical: ChargeLevel,
    /// Consecutive agreeing samples before an advisory; less than 2 counts as 2.
    pub samples: u8,
}

impl Default for LowBatteryPolicy {
    fn default() -> Self {
        Self {
            low: ChargeLevel { percent: 10, minutes_to_empty: 20 },
            critical: ChargeLevel { percent: 2, minutes_to_empty: 5 },
            samples: 3,
        }
    }
}

/// Advice only: this crate never powers the machine off on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryAdvisory {
    None,
    Low,
    /// Charge is critical: save state and shut down cleanly.
    Shutdown,
}

/// Turns samples into advice. A sample counts only when the machine is known to run on battery,
/// the battery voltage is plausible, and the charge percentage and the time to empty agree.
/// Any other sample, or a failed read, starts the count again.
#[derive(Clone, Copy, Debug)]
pub struct LowBatteryMonitor {
    policy: LowBatteryPolicy,
    low: u8,
    critical: u8,
}

impl LowBatteryMonitor {
    pub fn new(policy: LowBatteryPolicy) -> Self {
        Self { policy, low: 0, critical: 0 }
    }

    /// Feeds one sample, or `None` for a failed read. Space samples seconds apart, so that one
    /// glitch cannot fill the whole count.
    pub fn observe(&mut self, sample: Option<&PowerReading>) -> BatteryAdvisory {
        let at_or_below = |level: ChargeLevel| sample.is_some_and(|s| {
            s.source == Some(PowerSource::Battery)
                && s.battery_mv.is_some_and(|mv| mv != 0)
                && s.percent.is_some_and(|p| p <= level.percent)
                && s.minutes_to_empty.is_some_and(|m| m <= level.minutes_to_empty)
        });
        let next = |count: u8, reached: bool| if reached { count.saturating_add(1) } else { 0 };
        self.low = next(self.low, at_or_below(self.policy.low));
        self.critical = next(self.critical, at_or_below(self.policy.critical));
        let needed = self.policy.samples.max(2);
        if self.critical >= needed {
            BatteryAdvisory::Shutdown
        } else if self.low >= needed {
            BatteryAdvisory::Low
        } else {
            BatteryAdvisory::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BatteryAdvisory::{Low, Shutdown};

    fn on_battery(percent: u8, minutes: u16) -> PowerReading {
        PowerReading {
            source: Some(PowerSource::Battery),
            battery_mv: Some(11_000),
            percent: Some(percent),
            minutes_to_empty: Some(minutes),
            ..Default::default()
        }
    }

    fn advise(samples: &[Option<PowerReading>]) -> Vec<BatteryAdvisory> {
        let mut monitor = LowBatteryMonitor::new(LowBatteryPolicy::default());
        samples.iter().map(|s| monitor.observe(s.as_ref())).collect()
    }

    #[test]
    fn corroborated_low_battery_advises() {
        const NONE: BatteryAdvisory = BatteryAdvisory::None;
        assert_eq!(advise(&[Some(on_battery(9, 18)); 4]), [NONE, NONE, Low, Low]);
        assert_eq!(advise(&[Some(on_battery(1, 2)); 3]), [NONE, NONE, Shutdown]);
        let (low, critical) = (Some(on_battery(3, 6)), Some(on_battery(2, 5)));
        assert_eq!(advise(&[low, low, low, critical, critical, critical]), [NONE, NONE, Low, Low, Low, Shutdown]);
        let plugged = Some(PowerReading { source: Some(PowerSource::External), ..on_battery(1, 2) });
        assert_eq!(advise(&[critical, critical, critical, plugged]), [NONE, NONE, Shutdown, NONE], "external power withdraws it");
    }

    #[test]
    fn one_bad_sample_or_indicator_never_advises() {
        let (good, bad) = (Some(on_battery(80, 400)), Some(on_battery(0, 0)));
        let quiet = |samples: &[Option<PowerReading>]| advise(samples).iter().all(|&a| a == BatteryAdvisory::None);
        assert!(quiet(&[good, bad, good, bad, bad, good]));
        assert!(quiet(&[bad, bad, None, bad, bad]), "a failed read starts the count again");
        let one_indicator = [
            on_battery(0, 400),
            on_battery(80, 0),
            PowerReading { percent: None, ..on_battery(0, 0) },
            PowerReading { minutes_to_empty: None, ..on_battery(0, 0) },
            PowerReading { source: None, ..on_battery(0, 0) },
            PowerReading { battery_mv: None, ..on_battery(0, 0) },
            PowerReading { battery_mv: Some(0), ..on_battery(0, 0) },
            PowerReading::default(),
        ];
        for sample in one_indicator {
            assert!(quiet(&[Some(sample); 10]), "{sample:?}");
        }
        let mut eager = LowBatteryMonitor::new(LowBatteryPolicy { samples: 0, ..Default::default() });
        assert_eq!(eager.observe(bad.as_ref()), BatteryAdvisory::None, "no policy acts on one sample");
        assert_eq!(eager.observe(bad.as_ref()), Shutdown);
    }

    #[test]
    fn power_source_changes_are_reported_once() {
        use PowerSource::{Battery, External};
        let mut tracker = PowerSourceTracker::default();
        let seen = [None, Some(External), Some(External), Some(Battery), None, Some(Battery), Some(External)].map(|s| tracker.observe(s));
        assert_eq!(seen, [None, None, None, Some(Battery), None, None, Some(External)]);
    }
}
