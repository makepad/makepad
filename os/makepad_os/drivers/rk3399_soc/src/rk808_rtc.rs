//! RK808 shadow-latched RTC. The PMIC calendar contains a November 31 every year.
#![forbid(unsafe_code)]

use crate::{
    i2c::{rk808::ADDR, I2cBus},
    SocError, SocResult,
};
use makepad_os_core::wall_clock::{civil_to_unix_secs, from_bcd, to_bcd, unix_secs_to_civil, CivilDateTime};

const CTRL: u8 = 0x10;
const STATUS: u8 = 0x11;
const STOP: u8 = 1;
const GET_TIME: u8 = 1 << 6;
const READSEL: u8 = 1 << 7;
const POWER_UP: u8 = 1 << 7;
const DAY: i64 = 86_400;

// The Gregorian and Rockchip calendars agree on 2016-01-01. Every subsequent
// Rockchip year starts one more day behind its Gregorian namesake.
fn start_of_chip_year(year: i32) -> i64 {
    let jan = CivilDateTime { year, month: 1, day: 1, ..Default::default() };
    civil_to_unix_secs(jan).unwrap() + i64::from(year - 2016) * DAY
}

fn decode(data: [u8; 7]) -> SocResult<u64> {
    let bcd = |v| from_bcd(v).ok_or(SocError::Corrupt);
    let mut dt = CivilDateTime {
        year: 2000 + i32::from(bcd(data[5])?),
        month: bcd(data[4] & 0x1f)?,
        day: bcd(data[3] & 0x3f)?,
        hour: bcd(data[2] & 0x3f)?,
        minute: bcd(data[1] & 0x7f)?,
        second: bcd(data[0] & 0x7f)?,
        ..Default::default()
    };
    let mut extra = dt.year - 2016 + i32::from(dt.month == 12);
    if dt.month == 11 && dt.day == 31 {
        dt.day = 30;
        extra += 1;
    }
    let nominal = civil_to_unix_secs(dt).ok_or(SocError::Corrupt)?;
    Ok((nominal + i64::from(extra) * DAY) as u64)
}

fn encode(unix_secs: u64) -> SocResult<[u8; 7]> {
    let utc = i64::try_from(unix_secs).map_err(|_| SocError::InvalidArg)?;
    if !(start_of_chip_year(2000)..start_of_chip_year(2100)).contains(&utc) {
        return Err(SocError::InvalidArg);
    }
    let civil = unix_secs_to_civil(utc);
    let mut year = civil.year;
    if utc < start_of_chip_year(year) {
        year -= 1;
    } else if utc >= start_of_chip_year(year + 1) {
        year += 1;
    }
    let nominal = utc - i64::from(year - 2016) * DAY;
    let mut dt = unix_secs_to_civil(nominal);
    // Nominal December 1 is the extra day. Subsequent chip dates are one day earlier.
    if dt.month == 12 && dt.day == 1 {
        dt.month = 11;
        dt.day = 31;
    } else if dt.month == 12 || dt.year != year {
        dt = unix_secs_to_civil(nominal - DAY);
    }
    Ok([
        to_bcd(dt.second),
        to_bcd(dt.minute),
        to_bcd(dt.hour),
        to_bcd(dt.day),
        to_bcd(dt.month),
        to_bcd((year - 2000) as u8),
        civil.weekday + 1,
    ])
}

pub fn read_utc_secs<B: I2cBus>(i2c: &mut B) -> SocResult<u64> {
    if i2c.read_u8(ADDR, STATUS)? & POWER_UP != 0 {
        return Err(SocError::NoDevice);
    }
    let ctrl = (i2c.read_u8(ADDR, CTRL)? | READSEL) & !GET_TIME;
    for value in [ctrl, ctrl | GET_TIME, ctrl] {
        i2c.write_u8(ADDR, CTRL, value)?;
    }
    let mut data = [0; 7];
    i2c.read_reg(ADDR, 0, &mut data)?;
    decode(data)
}

pub fn write_utc_secs<B: I2cBus>(i2c: &mut B, unix_secs: u64) -> SocResult<()> {
    let data = encode(unix_secs)?;
    let ctrl = i2c.read_u8(ADDR, CTRL)?;
    i2c.write_u8(ADDR, CTRL, ctrl | STOP)?;
    let written = i2c.write_reg(ADDR, 0, &data);
    // Always try to restart the oscillator, including after a partial bus write.
    i2c.write_u8(ADDR, CTRL, ctrl & !STOP)?;
    written?;
    i2c.write_u8(ADDR, STATUS, POWER_UP)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct MockRk808I2cBus {
        regs: [u8; 18],
        shadow: [u8; 7],
        writes: Vec<(u8, Vec<u8>)>,
        fail_write: bool,
    }

    impl I2cBus for MockRk808I2cBus {
        fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> SocResult<()> {
            assert_eq!(addr, 0x1b);
            self.writes.push((reg, data.to_vec()));
            if reg == CTRL && self.regs[CTRL as usize] & GET_TIME == 0 && data[0] & GET_TIME != 0 {
                self.shadow.copy_from_slice(&self.regs[..7]);
            }
            if reg == 0 {
                assert_ne!(self.regs[CTRL as usize] & STOP, 0);
                if self.fail_write {
                    return Err(SocError::Nak);
                }
            }
            if reg == STATUS {
                self.regs[STATUS as usize] &= !data[0];
            } else {
                self.regs[reg as usize..reg as usize + data.len()].copy_from_slice(data);
            }
            Ok(())
        }
        fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> SocResult<()> {
            assert_eq!(addr, 0x1b);
            if reg == 0 {
                assert_eq!(self.regs[CTRL as usize] & (READSEL | GET_TIME), READSEL);
                buf.copy_from_slice(&self.shadow);
            } else {
                buf.copy_from_slice(&self.regs[reg as usize..reg as usize + buf.len()]);
            }
            Ok(())
        }
    }

    #[test]
    fn rk808_rtc_latch_read_write_and_nov31_erratum() {
        let mut bus = MockRk808I2cBus::default();
        bus.regs[CTRL as usize] = 8;
        bus.regs[STATUS as usize] = POWER_UP;
        assert_eq!(read_utc_secs(&mut bus), Err(SocError::NoDevice));
        assert!(bus.writes.is_empty());
        for (year, month, day, chip_month, chip_day) in [
            (2016, 11, 30, 0x11, 0x30),
            (2016, 12, 1, 0x11, 0x31),
            (2016, 12, 2, 0x12, 1),
            (2026, 11, 30, 0x11, 0x20),
            (2026, 12, 1, 0x11, 0x21),
            (2026, 12, 11, 0x11, 0x31),
            (2026, 12, 31, 0x12, 0x20),
            (2027, 1, 1, 0x12, 0x21),
        ] {
            let utc = civil_to_unix_secs(CivilDateTime { year, month, day, hour: 23, minute: 57, second: 42, ..Default::default() })
                .unwrap() as u64;
            write_utc_secs(&mut bus, utc).unwrap();
            assert_eq!(&bus.regs[..5], &[0x42, 0x57, 0x23, chip_day, chip_month]);
            assert_eq!(bus.regs[STATUS as usize] & POWER_UP, 0);
            bus.writes.clear();
            assert_eq!(read_utc_secs(&mut bus), Ok(utc));
            assert_eq!(bus.writes, [(CTRL, vec![0x88]), (CTRL, vec![0xc8]), (CTRL, vec![0x88])]);
        }
        bus.fail_write = true;
        assert_eq!(write_utc_secs(&mut bus, 1_800_000_000), Err(SocError::Nak));
        assert_eq!(bus.regs[CTRL as usize] & STOP, 0);
    }
}
