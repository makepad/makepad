//! SP5100 watchdog control. FIRED is RW1C, so always write it as zero.
#![forbid(unsafe_code)]

const WDT_START_STOP_BIT: u32 = 1 << 0;
const WDT_FIRED_BIT: u32 = 1 << 1;
const WDT_ACTION_POWER_OFF_BIT: u32 = 1 << 2;
const WDT_DISABLED_BIT: u32 = 1 << 3;
const WDT_TRIGGER_BIT: u32 = 1 << 7;

pub enum Command {
    Arm,
    Feed,
    Disarm,
}

impl Command {
    pub fn control(self, old: u32) -> Option<u32> {
        if old & WDT_DISABLED_BIT != 0 {
            return None;
        }
        let base = old & !(WDT_FIRED_BIT | WDT_TRIGGER_BIT);
        match self {
            Self::Disarm => Some(base & !WDT_START_STOP_BIT),
            Self::Feed if base & WDT_START_STOP_BIT == 0 => None,
            Self::Feed | Self::Arm => Some((base & !WDT_ACTION_POWER_OFF_BIT) | WDT_START_STOP_BIT | WDT_TRIGGER_BIT),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sp5100_feed_disarm_race_test() {
        // The IRQ lock linearizes the two RMWs. Simulate both acquisition
        // orders and a late feed against a register with latched FIRED.
        for commands in [[Command::Feed, Command::Disarm], [Command::Disarm, Command::Feed]] {
            let mut reg = WDT_FIRED_BIT | WDT_ACTION_POWER_OFF_BIT | 0x100;
            for cmd in [Command::Arm].into_iter().chain(commands).chain([Command::Feed]) {
                if let Some(value) = cmd.control(reg) {
                    assert_eq!(value & WDT_FIRED_BIT, 0);
                    reg = (reg & WDT_FIRED_BIT) | (value & !WDT_TRIGGER_BIT);
                }
            }
            assert_eq!(reg, WDT_FIRED_BIT | 0x100);
        }
        assert!(Command::Feed.control(u32::MAX).is_none());
    }
}
