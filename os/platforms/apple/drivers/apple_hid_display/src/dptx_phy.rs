//! The `dptx-phy` DisplayPort PHY of the t8132 HDMI path: its power groups, source select,
//! tunables, PLL, lanes and impedance calibration, as register sequences over [`PhyBus`].
//!
//! Two MMIO windows: [`Block::Wrapper`] (`reg[1]`, 16 KiB: version, UFP source select, power
//! groups, shadow latch) and [`Block::Phy`] (`reg[0]`, 64 KiB: PLL `0x1000..0x22a4`, common
//! `0x4000..0x4228`, four lanes at `0x5000 + i * 0x1000`, AUX `0xd000..0xd408`). The kernel
//! implements [`PhyBus`] over its fault-checked MMIO; host tests run the sequences against a
//! register model.
//!
//! [`snapshot`] and [`restore`] bracket a session so a warm kexec hands the next kernel the PHY
//! and source select the boot firmware left (§10.1).
//!
//! Sequences follow `docs/hw-specs/apple-m4-t8132.md` §5.3. The link-rate table there is
//! provisional: only its `0x20b0` value and the fully described half-rate, shadow-latch and
//! power-up steps are applied, and [`snapshot_pll`] records the PLL registers around each
//! change so live telemetry can settle the rest.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

/// Which register window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// `reg[1]` (`block0`): wrapper control.
    Wrapper,
    /// `reg[0]` (`block1`): PLL, common, lanes and AUX.
    Phy,
}

pub trait PhyBus {
    fn read(&mut self, block: Block, off: u32) -> u32;
    fn write(&mut self, block: Block, off: u32, v: u32);
    fn delay_us(&mut self, us: u32);
    /// False once an access faulted: the sequence stops at the next check.
    fn ok(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyError {
    /// A poll did not see its bit in time.
    Timeout(&'static str),
    /// An MMIO access faulted.
    Bus,
    /// A link-rate code outside the table.
    BadRate(u8),
}

pub const WRAPPER_VERSION: u32 = 0x00;
pub const WRAPPER_SOURCE: u32 = 0x10;
pub const WRAPPER_POWER: u32 = 0x48;
pub const WRAPPER_SHADOW: u32 = 0xa0;
pub const AUX_CONTROL: u32 = 0xd000;
pub const LANE_STRIDE: u32 = 0x1000;
pub const LANES: u32 = 4;

/// Power-group bits in `WRAPPER_POWER`: each group is `(on, enable, isolate)`.
pub const POWER_GROUPS: [(u32, u32, u32); 3] = [(0x10, 0x20, 0x40), (0x100, 0x200, 0x400), (0x1, 0x2, 0x4)];

fn rmw(bus: &mut impl PhyBus, b: Block, off: u32, clear: u32, set: u32) {
    let v = bus.read(b, off);
    bus.write(b, off, (v & !clear) | set);
}

fn check(bus: &impl PhyBus) -> Result<(), PhyError> {
    if bus.ok() { Ok(()) } else { Err(PhyError::Bus) }
}

/// Polls `off` until `(v & mask) == want`, in 1 us steps, for at most `max_us`.
fn poll(bus: &mut impl PhyBus, b: Block, off: u32, mask: u32, want: u32, max_us: u32, what: &'static str) -> Result<u32, PhyError> {
    for _ in 0..=max_us {
        let v = bus.read(b, off);
        check(bus)?;
        if v & mask == want {
            return Ok(v);
        }
        bus.delay_us(1);
    }
    Err(PhyError::Timeout(what))
}

/// Brings up the PLL, AUX and PHY power groups: `on`, `enable`, then drop `isolate`, 1 us
/// apart (`0x444` -> `0x333`).
pub fn power_up(bus: &mut impl PhyBus) -> Result<u32, PhyError> {
    for (on, enable, isolate) in POWER_GROUPS {
        rmw(bus, Block::Wrapper, WRAPPER_POWER, 0, on);
        bus.delay_us(1);
        rmw(bus, Block::Wrapper, WRAPPER_POWER, 0, enable);
        bus.delay_us(1);
        rmw(bus, Block::Wrapper, WRAPPER_POWER, isolate, 0);
        bus.delay_us(1);
        check(bus)?;
    }
    Ok(bus.read(Block::Wrapper, WRAPPER_POWER))
}

/// Routes crossbar upstream endpoint `ufp` (`dp-switch-ufp-endpoint`: `0` = `dcp`, `1` =
/// `dcpext0`, `2` = `dcpext1`) to the PHY and its AUX pins (§10.1).
pub fn select_source(bus: &mut impl PhyBus, ufp: u8) -> Result<(), PhyError> {
    rmw(bus, Block::Wrapper, WRAPPER_SOURCE, 0xf, u32::from(ufp & 0xf));
    check(bus)
}

/// Every `block1` register the sequences in this module write, in teardown order: the PHY
/// domain (common block and lanes), then AUX, then the PLL (§10.1 reverse domain order).
/// Registers no sequence writes are never touched, so status bits keep their own state.
pub const SAVED_PHY_REGS: [u32; 40] = [
    0x4000, 0x4004, 0x404c, 0x4200, 0x4224, 0x4228,
    0x5000, 0x5010, 0x5040, 0x5244, 0x6000, 0x6010, 0x6040, 0x6244,
    0x7000, 0x7010, 0x7040, 0x7244, 0x8000, 0x8010, 0x8040, 0x8244,
    0xd000, 0xd00c, 0xd408,
    0x1000, 0x100c, 0x2000, 0x2014, 0x201c, 0x20b0, 0x20b8,
    0x2200, 0x2218, 0x2220, 0x222c, 0x2230, 0x2234, 0x2278, 0x22a4,
];

/// The PHY as the boot firmware left it, taken before the first write of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhySnapshot {
    pub source: u32,
    pub power: u32,
    /// Values of [`SAVED_PHY_REGS`], index for index.
    pub phy: [u32; SAVED_PHY_REGS.len()],
}

pub fn snapshot(bus: &mut impl PhyBus) -> Result<PhySnapshot, PhyError> {
    let source = bus.read(Block::Wrapper, WRAPPER_SOURCE);
    let power = bus.read(Block::Wrapper, WRAPPER_POWER);
    let phy = SAVED_PHY_REGS.map(|off| bus.read(Block::Phy, off));
    check(bus)?;
    Ok(PhySnapshot { source, power, phy })
}

/// Writes `want` unless the register already holds it; returns the number of writes.
fn write_if_changed(bus: &mut impl PhyBus, b: Block, off: u32, want: u32) -> u32 {
    if bus.read(b, off) == want {
        return 0;
    }
    bus.write(b, off, want);
    1
}

/// Puts the PHY back as [`snapshot`] found it, once the DCP is quiesced: `block1` in reverse
/// domain order (PHY, AUX, PLL), the source select, then each power group (PHY, AUX, PLL)
/// undone in the reverse of [`power_up`]'s steps (`isolate`, `enable`, `on`, 1 us apart).
/// Only registers that changed are written. Returns how many were.
pub fn restore(bus: &mut impl PhyBus, saved: &PhySnapshot) -> Result<u32, PhyError> {
    let mut writes = 0;
    for (&off, &v) in SAVED_PHY_REGS.iter().zip(&saved.phy) {
        writes += write_if_changed(bus, Block::Phy, off, v);
    }
    check(bus)?;
    writes += write_if_changed(bus, Block::Wrapper, WRAPPER_SOURCE, saved.source);
    check(bus)?;
    for (on, enable, isolate) in POWER_GROUPS.into_iter().rev() {
        for bit in [isolate, enable, on] {
            let now = bus.read(Block::Wrapper, WRAPPER_POWER);
            if now & bit != saved.power & bit {
                bus.write(Block::Wrapper, WRAPPER_POWER, (now & !bit) | (saved.power & bit));
                writes += 1;
                bus.delay_us(1);
            }
        }
        check(bus)?;
    }
    Ok(writes)
}

/// The fixed PLL, common and lane tunables; `aux_workaround` adds the AUX PHY settings a
/// device tree requests with `require-aux-phy-wa`.
pub fn apply_tunables(bus: &mut impl PhyBus, aux_workaround: bool) -> Result<(), PhyError> {
    let p = Block::Phy;
    rmw(bus, p, 0x2014, 0x00ff_0000, 0x30 << 16);
    rmw(bus, p, 0x20b8, 0x000f_0000, 0x5 << 16);
    rmw(bus, p, 0x2220, 0x7, 0);
    rmw(bus, p, 0x222c, 0, 0x800);
    rmw(bus, p, 0x222c, 0, 0x100);
    rmw(bus, p, 0x2230, 0x003e_0000, 0x10 << 17);
    rmw(bus, p, 0x2278, 0x0800_0000, 0);
    rmw(bus, p, 0x22a4, 0, 0x1);
    if aux_workaround {
        rmw(bus, p, 0x404c, 0x7e, 0x17 << 1);
        rmw(bus, p, 0x404c, 0x1, 1);
        rmw(bus, p, 0xd408, 0xf8, 0x8 << 3);
        rmw(bus, p, 0xd408, 0x4, 0x4);
        rmw(bus, p, 0xd408, 0x1, 1);
        rmw(bus, p, 0xd00c, 0x20, 0);
        rmw(bus, p, 0xd00c, 0x7c0, 0xb << 6);
        rmw(bus, p, AUX_CONTROL, 0x1f8, 0x8 << 3);
        rmw(bus, p, AUX_CONTROL, 0x4, 0x4);
    }
    for i in 0..LANES {
        let lane = 0x5040 + i * LANE_STRIDE;
        rmw(bus, p, lane, 0x00f0_0000, 0);
        rmw(bus, p, lane, 0x00f0_0000, 0x2 << 20);
        rmw(bus, p, lane, 0, 0x0008_0000);
        rmw(bus, p, 0x5244 + i * LANE_STRIDE, 0x10, 0);
    }
    check(bus)
}

/// Enables lanes `0..lanes` and disables the rest (`0x200` then `0x100` per lane, 1 us apart),
/// under the common block's lane-update bit.
pub fn set_active_lanes(bus: &mut impl PhyBus, lanes: u8) -> Result<(), PhyError> {
    let p = Block::Phy;
    rmw(bus, p, 0x4000, 0, 0x0400_0000);
    for i in 0..LANES {
        let at = 0x5000 + i * LANE_STRIDE;
        let disabled = i >= u32::from(lanes);
        let bit = |b: u32| if disabled { (0, b) } else { (b, 0) };
        let (c, s) = bit(0x200);
        rmw(bus, p, at, c, s);
        bus.delay_us(1);
        let (c, s) = bit(0x100);
        rmw(bus, p, at, c, s);
    }
    if lanes != 0 {
        rmw(bus, p, 0x4000, 0x0400_0000, 0);
    }
    check(bus)
}

/// Configures and starts the PLL, parks every lane, enables `lanes` and powers the AUX channel.
pub fn activate(bus: &mut impl PhyBus, lanes: u8) -> Result<(), PhyError> {
    let p = Block::Phy;
    rmw(bus, p, 0x2218, 0, 0x1);
    rmw(bus, p, 0x2234, 0x3, 0);
    rmw(bus, p, 0x2200, 0, 0x2);
    rmw(bus, p, 0x1000, 0x2, 0);
    rmw(bus, p, 0x4004, 0, 0x8);
    for i in 0..LANES {
        rmw(bus, p, 0x5000 + i * LANE_STRIDE, 0, 0x200);
    }
    bus.delay_us(1);
    set_active_lanes(bus, lanes)?;
    rmw(bus, p, AUX_CONTROL, 0x1, 0);
    check(bus)
}

/// Impedance calibration; returns the calibration code programmed into `0x4228`.
pub fn calibrate_impedance(bus: &mut impl PhyBus) -> Result<u8, PhyError> {
    let p = Block::Phy;
    rmw(bus, p, 0x4224, 0x1, 0);
    rmw(bus, p, 0x4224, 0, 0x1);
    rmw(bus, p, 0x4200, 0x3f0, 0x3c << 4);
    rmw(bus, p, 0x4200, 0, 0x1);
    let done = poll(bus, p, 0x4204, 0x1, 0x1, 2000, "impedance calibration");
    rmw(bus, p, 0x4200, 0x1, 0);
    check(bus)?;
    done?;
    let code = ((bus.read(p, 0x4210) >> 18) & 0x7f) as u8;
    rmw(bus, p, 0x4228, 0x7f << 16, u32::from(code) << 16);
    rmw(bus, p, 0x4228, 0, 0x8000);
    check(bus)?;
    Ok(code)
}

/// One row of the link-rate table: `0x20b0` and four further PLL values whose registers the
/// spec leaves open, and whether the rate runs the PLL at half rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateRow {
    pub rate: u8,
    pub r20b0: u32,
    pub f0: u32,
    pub fc: u32,
    pub f18: u32,
    pub f1c: u32,
    pub half: bool,
}

pub const RATE_TABLE: [RateRow; 4] = [
    RateRow { rate: 0x06, r20b0: 0x21c, f0: 2, fc: 0x0000, f18: 5, f1c: 0x13, half: true },
    RateRow { rate: 0x0a, r20b0: 0x1c2, f0: 2, fc: 0x1fff, f18: 5, f1c: 0x09, half: true },
    RateRow { rate: 0x14, r20b0: 0x1c2, f0: 0, fc: 0x1fff, f18: 5, f1c: 0x04, half: false },
    RateRow { rate: 0x1e, r20b0: 0x2a3, f0: 0, fc: 0x2ffd, f18: 6, f1c: 0x04, half: false },
];

pub fn rate_row(rate: u8) -> Option<RateRow> {
    RATE_TABLE.iter().copied().find(|r| r.rate == rate)
}

/// PLL registers recorded around a rate change.
pub const PLL_SNAPSHOT: [u32; 12] = [0x2000, 0x200c, 0x2014, 0x2018, 0x201c, 0x20b0, 0x20b4, 0x20b8, 0x2220, 0x222c, 0x1008, 0x1014];

pub fn snapshot_pll(bus: &mut impl PhyBus) -> Vec<(u32, u32)> {
    PLL_SNAPSHOT.iter().map(|&off| (off, bus.read(Block::Phy, off))).collect()
}

/// Reprograms the PLL for `rate`: the `0x20b0` multiplier, downspread, the half-rate bits, a
/// shadow-latch cycle, then PLL and common-PHY power-up.
/// (Rate-transition bitfields on `0x20b4`, `0x20b8`, and `0x222c` are marked `[PROVISIONAL]` in
/// docs/hw-specs/apple-m4-t8132.md §5.3 without verified masks and await Stage-A live data.)
pub fn set_link_rate(bus: &mut impl PhyBus, rate: u8, downspread: bool) -> Result<RateRow, PhyError> {
    let row = rate_row(rate).ok_or(PhyError::BadRate(rate))?;
    let p = Block::Phy;
    rmw(bus, p, 0x20b0, 0xfff, row.r20b0);
    rmw(bus, p, 0x2220, 0x80, if downspread { 0x80 } else { 0 });
    let full = !row.half;
    rmw(bus, p, 0x2000, 1 << 29, u32::from(full) << 29);
    rmw(bus, p, 0x201c, 1 << 5, u32::from(full) << 5);
    for bit in [0x4, 0x4_0000, 0x8_0000, 0x8] {
        rmw(bus, Block::Wrapper, WRAPPER_SHADOW, 0, bit);
        rmw(bus, Block::Wrapper, WRAPPER_SHADOW, bit, 0);
    }
    rmw(bus, p, 0x100c, 0, 0x7);
    rmw(bus, p, 0x100c, 0, 0x8);
    rmw(bus, p, 0x100c, 0x8, 0);
    poll(bus, p, 0x1014, 0x1, 0x1, 2000, "PLL lock")?;
    poll(bus, p, 0x1008, 0x8, 0, 2000, "PLL busy")?;
    for i in 0..LANES {
        rmw(bus, p, 0x5010 + i * LANE_STRIDE, 0x7 << 27, 3 << 27);
    }
    rmw(bus, p, 0x4000, 0, 0x0100_0000 | 0x0200_0000 | 0x40);
    rmw(bus, p, 0x4004, 0, 0x8);
    rmw(bus, p, 0x4004, 0x1, 0);
    check(bus)?;
    Ok(row)
}

/// What [`bring_up`] read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhyStatus {
    pub power: u32,
    pub source: u32,
    pub lane0: u32,
    pub aux: u32,
    pub impedance_code: Option<u8>,
}

/// The whole activation: power groups, source select, tunables, PLL with `lanes` lanes and
/// impedance calibration. A failed calibration is reported, not fatal: link training is the
/// judge.
pub fn bring_up(bus: &mut impl PhyBus, ufp: u8, lanes: u8, aux_workaround: bool) -> Result<PhyStatus, PhyError> {
    let power = power_up(bus)?;
    select_source(bus, ufp)?;
    apply_tunables(bus, aux_workaround)?;
    activate(bus, lanes)?;
    let impedance_code = match calibrate_impedance(bus) {
        Ok(c) => Some(c),
        Err(PhyError::Timeout(_)) => None,
        Err(e) => return Err(e),
    };
    Ok(PhyStatus {
        power,
        source: bus.read(Block::Wrapper, WRAPPER_SOURCE),
        lane0: bus.read(Block::Phy, 0x5000),
        aux: bus.read(Block::Phy, AUX_CONTROL),
        impedance_code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;

    /// Registers as plain memory, with a log of writes and a few behaviours of the real PHY.
    #[derive(Default)]
    struct Model {
        regs: BTreeMap<(bool, u32), u32>,
        writes: Vec<(Block, u32, u32)>,
        delays: u32,
        cal_ready: bool,
        faulted: bool,
    }

    impl PhyBus for Model {
        fn read(&mut self, b: Block, off: u32) -> u32 {
            let v = *self.regs.get(&(b == Block::Phy, off)).unwrap_or(&0);
            match (b, off) {
                (Block::Phy, 0x4204) => u32::from(self.cal_ready && self.regs.get(&(true, 0x4200)).is_some_and(|v| v & 1 != 0)),
                (Block::Phy, 0x4210) => 0x2b << 18,
                (Block::Phy, 0x1014) => 1,
                _ => v,
            }
        }
        fn write(&mut self, b: Block, off: u32, v: u32) {
            self.regs.insert((b == Block::Phy, off), v);
            self.writes.push((b, off, v));
        }
        fn delay_us(&mut self, us: u32) {
            self.delays += us;
        }
        fn ok(&self) -> bool {
            !self.faulted
        }
    }

    fn reg(m: &Model, b: Block, off: u32) -> u32 {
        *m.regs.get(&(b == Block::Phy, off)).unwrap_or(&0)
    }

    #[test]
    fn power_groups_move_0x444_to_0x333() {
        let mut m = Model::default();
        m.regs.insert((false, WRAPPER_POWER), 0x444);
        assert_eq!(power_up(&mut m), Ok(0x333));
        let order: Vec<u32> = m.writes.iter().map(|w| w.2).collect();
        assert_eq!(order[..3], [0x454, 0x474, 0x434], "PLL: on, enable, then de-isolate");
        assert_eq!(m.delays, 9, "1 us after every step");
    }

    #[test]
    fn source_select_and_tunables() {
        let mut m = Model::default();
        m.regs.insert((false, WRAPPER_SOURCE), 0xf0f3);
        select_source(&mut m, 0).unwrap();
        assert_eq!(reg(&m, Block::Wrapper, WRAPPER_SOURCE), 0xf0f0);
        m.regs.insert((true, 0x2014), 0x00aa_00ff);
        m.regs.insert((true, 0x2220), 0xff);
        m.regs.insert((true, 0x2278), 0xffff_ffff);
        apply_tunables(&mut m, false).unwrap();
        assert_eq!(reg(&m, Block::Phy, 0x2014), 0x0030_00ff);
        assert_eq!(reg(&m, Block::Phy, 0x20b8), 0x0005_0000);
        assert_eq!(reg(&m, Block::Phy, 0x2220), 0xf8);
        assert_eq!(reg(&m, Block::Phy, 0x222c), 0x900);
        assert_eq!(reg(&m, Block::Phy, 0x2230), 0x0020_0000);
        assert_eq!(reg(&m, Block::Phy, 0x2278), 0xf7ff_ffff);
        assert_eq!(reg(&m, Block::Phy, 0x22a4), 1);
        for i in 0..4 {
            assert_eq!(reg(&m, Block::Phy, 0x5040 + i * 0x1000), 0x0028_0000, "lane {i}");
        }
        assert_eq!(reg(&m, Block::Phy, AUX_CONTROL), 0, "no AUX workaround unless asked");
        apply_tunables(&mut m, true).unwrap();
        assert_eq!(reg(&m, Block::Phy, 0x404c), 0x2f);
        assert_eq!(reg(&m, Block::Phy, 0xd408), 0x45);
        assert_eq!(reg(&m, Block::Phy, 0xd00c), 0x2c0);
        assert_eq!(reg(&m, Block::Phy, AUX_CONTROL), 0x44);
    }

    #[test]
    fn activation_lanes_and_calibration() {
        let mut m = Model { cal_ready: true, ..Model::default() };
        m.regs.insert((true, AUX_CONTROL), 0x2003);
        m.regs.insert((true, 0x1000), 0x3);
        activate(&mut m, 2).unwrap();
        assert_eq!((reg(&m, Block::Phy, 0x2218), reg(&m, Block::Phy, 0x2200), reg(&m, Block::Phy, 0x1000)), (1, 2, 1));
        assert_eq!(reg(&m, Block::Phy, 0x4004), 0x8);
        assert_eq!((reg(&m, Block::Phy, 0x5000), reg(&m, Block::Phy, 0x6000)), (0, 0), "lanes 0 and 1 active");
        assert_eq!((reg(&m, Block::Phy, 0x7000), reg(&m, Block::Phy, 0x8000)), (0x300, 0x300), "lanes 2 and 3 off");
        assert_eq!(reg(&m, Block::Phy, 0x4000), 0, "lane update bit dropped once lanes are set");
        assert_eq!(reg(&m, Block::Phy, AUX_CONTROL), 0x2002, "AUX powered (the live readback)");
        set_active_lanes(&mut m, 0).unwrap();
        assert_eq!(reg(&m, Block::Phy, 0x4000), 0x0400_0000, "no lanes: update bit stays");

        assert_eq!(calibrate_impedance(&mut m), Ok(0x2b));
        assert_eq!(reg(&m, Block::Phy, 0x4228), 0x2b << 16 | 0x8000);
        assert_eq!(reg(&m, Block::Phy, 0x4200) & 0x3f1, 0x3c0, "started, then the start bit cleared");
        let mut stuck = Model::default();
        assert_eq!(calibrate_impedance(&mut stuck), Err(PhyError::Timeout("impedance calibration")));
        assert_eq!(reg(&stuck, Block::Phy, 0x4200) & 1, 0, "start bit cleared on timeout too");
    }

    #[test]
    fn link_rate_reprogramming() {
        let mut m = Model::default();
        m.regs.insert((true, 0x20b0), 0xabc0_0000);
        m.regs.insert((true, 0x2000), 0);
        let row = set_link_rate(&mut m, 0x14, false).unwrap();
        assert_eq!((row.r20b0, row.half), (0x1c2, false));
        assert_eq!(reg(&m, Block::Phy, 0x20b0), 0xabc0_01c2);
        assert_eq!(reg(&m, Block::Phy, 0x20b8), 0);
        assert_eq!((reg(&m, Block::Phy, 0x2000), reg(&m, Block::Phy, 0x201c)), (1 << 29, 1 << 5), "full rate");
        assert_eq!(reg(&m, Block::Wrapper, WRAPPER_SHADOW), 0, "every shadow bit cycled back");
        assert_eq!(reg(&m, Block::Phy, 0x5010) >> 27, 3);
        assert_eq!(reg(&m, Block::Phy, 0x4000), 0x0300_0040);
        set_link_rate(&mut m, 0x06, true).unwrap();
        assert_eq!((reg(&m, Block::Phy, 0x2000), reg(&m, Block::Phy, 0x2220) & 0x80), (0, 0x80), "half rate, downspread");
        assert_eq!(set_link_rate(&mut m, 0x07, false), Err(PhyError::BadRate(7)));
        assert_eq!(snapshot_pll(&mut m).len(), PLL_SNAPSHOT.len());
    }

    #[test]
    fn dcpext0_source_select_keeps_the_upper_bits() {
        let mut m = Model::default();
        m.regs.insert((false, WRAPPER_SOURCE), 0xabc0);
        select_source(&mut m, 1).unwrap();
        assert_eq!(reg(&m, Block::Wrapper, WRAPPER_SOURCE), 0xabc1, "(read & !0xf) | 1");
        assert_eq!(m.writes, [(Block::Wrapper, WRAPPER_SOURCE, 0xabc1)], "one read-modify-write");
    }

    #[test]
    fn every_register_the_sequences_write_is_saved() {
        let mut m = Model { cal_ready: true, ..Model::default() };
        power_up(&mut m).unwrap();
        select_source(&mut m, 1).unwrap();
        apply_tunables(&mut m, true).unwrap();
        activate(&mut m, 4).unwrap();
        calibrate_impedance(&mut m).unwrap();
        set_link_rate(&mut m, 0x1e, true).unwrap();
        for &(b, off, _) in &m.writes {
            let saved = match b {
                Block::Phy => SAVED_PHY_REGS.contains(&off),
                Block::Wrapper => matches!(off, WRAPPER_SOURCE | WRAPPER_POWER | WRAPPER_SHADOW),
            };
            assert!(saved, "{b:?} {off:#x} is written but not saved");
        }
    }

    #[test]
    fn restore_undoes_a_session_in_reverse_domain_order() {
        let mut m = Model { cal_ready: true, ..Model::default() };
        m.regs.insert((false, WRAPPER_POWER), 0x444);
        m.regs.insert((false, WRAPPER_SOURCE), 0xf0);
        m.regs.insert((true, AUX_CONTROL), 0x2003);
        m.regs.insert((true, 0x1000), 0x3);
        m.regs.insert((true, 0xd00c), 0x4a03);
        let boot = m.regs.clone();
        let saved = snapshot(&mut m).unwrap();
        assert_eq!((saved.source, saved.power), (0xf0, 0x444));

        power_up(&mut m).unwrap();
        select_source(&mut m, 1).unwrap();
        apply_tunables(&mut m, true).unwrap();
        activate(&mut m, 4).unwrap();
        calibrate_impedance(&mut m).unwrap();
        assert_eq!((reg(&m, Block::Wrapper, WRAPPER_SOURCE), reg(&m, Block::Wrapper, WRAPPER_POWER)), (0xf1, 0x333));

        m.writes.clear();
        m.delays = 0;
        let n = restore(&mut m, &saved).unwrap();
        assert_eq!(n as usize, m.writes.len());
        for (k, v) in &boot {
            assert_eq!(m.regs.get(k), Some(v), "register {k:x?} restored");
        }
        for (k, v) in &m.regs {
            assert!(boot.get(k).is_some_and(|b| b == v) || *v == 0, "register {k:x?} left at {v:#x}");
        }
        assert_eq!(reg(&m, Block::Wrapper, WRAPPER_SOURCE), 0xf0, "source select back to the boot pipe");

        let domain = |w: &(Block, u32, u32)| match w {
            (Block::Phy, 0x4000..=0x8fff, _) => 0,
            (Block::Phy, 0xd000..=0xdfff, _) => 1,
            (Block::Phy, _, _) => 2,
            (Block::Wrapper, WRAPPER_SOURCE, _) => 3,
            (Block::Wrapper, _, _) => 4,
        };
        let order: Vec<u32> = m.writes.iter().map(domain).collect();
        assert!(order.windows(2).all(|p| p[0] <= p[1]), "PHY, AUX, PLL, source, then power: {order:?}");
        let power: Vec<u32> = m.writes.iter().filter(|w| w.0 == Block::Wrapper && w.1 == WRAPPER_POWER).map(|w| w.2).collect();
        assert_eq!(power, [0x337, 0x335, 0x334, 0x734, 0x534, 0x434, 0x474, 0x454, 0x444], "PHY, AUX, PLL: isolate, enable, on");
        assert_eq!(m.delays, 9, "1 us after every power step");

        m.writes.clear();
        assert_eq!(restore(&mut m, &saved), Ok(0), "nothing left to undo");
        assert!(m.writes.is_empty());
        let mut f = Model { faulted: true, ..Model::default() };
        assert_eq!(restore(&mut f, &saved), Err(PhyError::Bus));
    }

    #[test]
    fn bring_up_reports_and_stops_on_bus_faults() {
        let mut m = Model { cal_ready: true, ..Model::default() };
        m.regs.insert((false, WRAPPER_POWER), 0x444);
        m.regs.insert((true, AUX_CONTROL), 0x2003);
        let s = bring_up(&mut m, 0, 4, false).unwrap();
        assert_eq!((s.power, s.source, s.lane0, s.aux, s.impedance_code), (0x333, 0, 0, 0x2002, Some(0x2b)));
        let mut f = Model { faulted: true, ..Model::default() };
        assert_eq!(bring_up(&mut f, 0, 4, false), Err(PhyError::Bus));
        let mut nocal = Model::default();
        assert_eq!(bring_up(&mut nocal, 0, 4, false).map(|s| s.impedance_code), Ok(None));
        let _ = vec![0u8; 1];
    }
}
