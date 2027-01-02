use super::*;
use crate::cru_grf::{Cru, SdmmcClock};

pub const SWITCH_CHECK_HS: u32 = 0x00FF_FFF1;
pub const SWITCH_SET_HS: u32 = 0x80FF_FFF1;
pub const SWITCH_STATUS_BYTES: usize = 64;
pub const CCC_CLASS_SWITCH: u16 = 1 << 10;
const CRU_SETTLE_US: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchStatus {
    pub max_current_ma: u16,
    pub group1_support: u16,
    pub group1_selected: u8,
    pub version: u8,
    pub group1_busy: u16,
}

impl SwitchStatus {
    pub fn parse(b: &[u8; SWITCH_STATUS_BYTES]) -> Self {
        Self {
            max_current_ma: u16::from_be_bytes([b[0], b[1]]),
            group1_support: u16::from_be_bytes([b[12], b[13]]),
            group1_selected: b[16] & 0x0F,
            version: b[17],
            group1_busy: if b[17] >= 1 { u16::from_be_bytes([b[28], b[29]]) } else { 0 },
        }
    }
    pub fn supports_high_speed(&self) -> bool { self.group1_support & 2 != 0 }
    pub fn selected_high_speed(&self) -> bool { self.group1_selected == 1 }
    pub fn busy_high_speed(&self) -> bool { self.group1_busy & 2 != 0 }
}

impl<M: MmioSpace> DwMmc<M> {
    /// CMD6 always transfers a single 64-byte block over PIO.
    pub fn switch_function(&mut self, arg: u32) -> SocResult<SwitchStatus> {
        self.pio_mode()?;
        self.last_error = None;
        let mut buf = [0; SWITCH_STATUS_BYTES];
        let mut off = 0;
        if let Err(e) = self.pio_read(6, arg, SWITCH_STATUS_BYTES as u32, &mut buf, &mut off) {
            self.record_fault(6, 0, buf.len(), off, false);
            self.recover()?;
            return Err(e);
        }
        Ok(SwitchStatus::parse(&buf))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HsEntry { Unsupported(&'static str), Enabled { card_hz: u64 } }

/// What a board does outside the controller to run a card at high speed.
pub trait HighSpeedClock {
    /// Sets the controller's input clock and its sample and drive phases, with the card clock
    /// stopped. Returns the input clock's rate.
    fn set_high_speed(&self) -> SocResult<u64>;
}

/// The RK3399's: its CRU and the clock setting to use.
impl<C: MmioSpace> HighSpeedClock for (&Cru<C>, SdmmcClock) {
    fn set_high_speed(&self) -> SocResult<u64> {
        let (cru, hs) = self;
        cru.set_sdmmc_clock(*hs)?;
        cru.set_sdmmc_hs_phases();
        Ok(hs.ciu_hz)
    }
}

pub fn enter_high_speed<M: MmioSpace, C: MmioSpace>(host: &mut DwMmc<M>, cru: &Cru<C>, hs: SdmmcClock) -> SocResult<HsEntry> {
    enter_high_speed_with(host, &(cru, hs))
}

pub fn enter_high_speed_with<M: MmioSpace>(host: &mut DwMmc<M>, clock: &impl HighSpeedClock) -> SocResult<HsEntry> {
    let card = host.card.ok_or(SocError::NoDevice)?;
    if !card.v2 || card.ccc & CCC_CLASS_SWITCH == 0 { return Ok(HsEntry::Unsupported("card has no CMD6")); }
    let c = host.switch_function(SWITCH_CHECK_HS)?;
    if !c.supports_high_speed() || !c.selected_high_speed() || c.busy_high_speed() {
        return Ok(HsEntry::Unsupported("card refuses high speed"));
    }
    let s = host.switch_function(SWITCH_SET_HS)?;
    if s.max_current_ma == 0 || !s.selected_high_speed() { return Err(SocError::Io); }
    host.disable_clock()?;
    let ciu_hz = clock.set_high_speed()?;
    host.mmio.delay_us(CRU_SETTLE_US);
    host.set_ciu_hz(ciu_hz);
    let card_hz = host.set_clock(SD_HS_HZ)?;
    Ok(HsEntry::Enabled { card_hz })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cru_grf::{sdmmc_clock_from_gpll, CRU_BASE, CRU_SDMMC_CON0, CRU_SDMMC_CON1, SDMMC_SCLK_HS_TARGET_HZ},
        dwmmc::tests::{stock_card, stock_host}, mmio::MockMmio};

    fn hs_clock() -> SdmmcClock {
        sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_HS_TARGET_HZ).unwrap()
    }

    #[test]
    fn enter_high_speed_switches_and_reclocks() {
        let m = stock_card();
        let clocks = MockMmio::new();
        let mut host = stock_host(&m);
        m.clear_writes();
        assert_eq!(enter_high_speed(&mut host, &Cru::new(&clocks), hs_clock()),
            Ok(HsEntry::Enabled { card_hz: SD_HS_HZ }));
        assert_eq!(m.writes_to(SDMMC_BASE + CMDARG), [SWITCH_CHECK_HS, SWITCH_SET_HS]);
        assert_eq!(m.writes_to(SDMMC_BASE + CLKDIV), [0]);
        assert_eq!(host.card_hz(), SD_HS_HZ);
        assert_eq!(host.ciu_hz(), hs_clock().ciu_hz);
        assert_eq!(clocks.writes_to(CRU_BASE + CRU_SDMMC_CON0), [0x0FFE_0004]);
        assert_eq!(clocks.writes_to(CRU_BASE + CRU_SDMMC_CON1), [0x0FFE_0000]);
    }

    #[test]
    fn a_board_supplies_its_own_high_speed_clock() {
        struct Fixed(SocResult<u64>);
        impl HighSpeedClock for Fixed {
            fn set_high_speed(&self) -> SocResult<u64> { self.0 }
        }
        let m = stock_card();
        let mut host = stock_host(&m);
        assert_eq!(enter_high_speed_with(&mut host, &Fixed(Err(SocError::Timeout))), Err(SocError::Timeout));
        assert_eq!(host.card_hz(), 0, "the card clock stays stopped");
        let mut host = stock_host(&m);
        assert_eq!(enter_high_speed_with(&mut host, &Fixed(Ok(100_000_000))), Ok(HsEntry::Enabled { card_hz: SD_HS_HZ }));
        assert_eq!(host.ciu_hz(), 100_000_000);
    }

    #[test]
    fn enter_high_speed_unsupported_changes_nothing() {
        let m = stock_card();
        let clocks = MockMmio::new();
        let cru = Cru::new(&clocks);
        let mut host = stock_host(&m);
        let card = host.card.unwrap();
        for unsupported in [CardInfo { ccc: 0, ..card }, CardInfo { v2: false, ..card }] {
            host.card = Some(unsupported);
            m.clear_writes();
            assert_eq!(enter_high_speed(&mut host, &cru, hs_clock()), Ok(HsEntry::Unsupported("card has no CMD6")));
            assert!(m.writes().is_empty());
        }
        host.card = Some(card);
        let status = m.dev.borrow().switch_check;
        for (offset, value) in [(13, 0), (16, 15), (29, 2)] {
            m.dev.borrow_mut().switch_check = status;
            m.dev.borrow_mut().switch_check[offset] = value;
            m.clear_writes();
            assert_eq!(enter_high_speed(&mut host, &cru, hs_clock()), Ok(HsEntry::Unsupported("card refuses high speed")));
            assert_eq!(m.writes_to(SDMMC_BASE + CMDARG), [SWITCH_CHECK_HS]);
            assert!(m.writes_to(SDMMC_BASE + CLKDIV).is_empty());
        }
        assert!(clocks.writes().is_empty());
        assert_eq!(host.card_hz(), SD_DS_HZ);
    }

    #[test]
    fn clock_gate_failure_prevents_cru_changes() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let clocks = MockMmio::new();
        m.dev.borrow_mut().clock_update_error = true;
        m.clear_writes();
        assert_eq!(enter_high_speed(&mut host, &Cru::new(&clocks), hs_clock()), Err(SocError::Io));
        assert_eq!(m.writes_to(SDMMC_BASE + CMDARG), [SWITCH_CHECK_HS, SWITCH_SET_HS]);
        assert_eq!(m.writes_to(SDMMC_BASE + CLKENA), [0]);
        assert!(clocks.writes().is_empty());
    }

    #[test]
    fn enter_high_speed_rejects_bad_switch_status() {
        let m = stock_card();
        let clocks = MockMmio::new();
        let mut host = stock_host(&m);
        let status = m.dev.borrow().switch_set;
        for offset in [1, 16] {
            m.dev.borrow_mut().switch_set = status;
            m.dev.borrow_mut().switch_set[offset] = 0;
            m.clear_writes();
            assert_eq!(enter_high_speed(&mut host, &Cru::new(&clocks), hs_clock()), Err(SocError::Io));
            assert_eq!(m.writes_to(SDMMC_BASE + CMDARG), [SWITCH_CHECK_HS, SWITCH_SET_HS]);
            assert_eq!(host.card_hz(), SD_DS_HZ);
            assert!(clocks.writes().is_empty());
        }
    }
}
