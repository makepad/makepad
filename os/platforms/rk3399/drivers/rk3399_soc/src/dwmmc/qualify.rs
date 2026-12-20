use super::*;
use crate::{boot_control, cru_grf::{Cru, SdmmcClock}};

pub const SELF_TEST_REGIONS: [(u64, usize); 4] = [
    (dho900_card::PARM_LBA, 16),
    (dho900_card::BOOT_LBA, 256),
    (dho900_card::RECOVERY_LBA, 1),
    (dho900_card::RECOVERY_LBA + 1, 3),
];
pub const SELF_TEST_BYTES: usize = 276 * SECTOR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastPath { Dma, Hs }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FastPathOptions {
    pub allow_dma: bool,
    pub allow_hs: bool,
    pub inject: Option<FastPath>,
}

impl FastPathOptions {
    pub fn from_bootargs(args: &str) -> Self {
        let mut opts = Self { allow_dma: true, allow_hs: true, inject: None };
        for token in args.split_ascii_whitespace() {
            match token {
                "mkp_sd_dma=0" => opts.allow_dma = false,
                "mkp_sd_hs=0" => opts.allow_hs = false,
                "mkp_sd_inject=dma" => opts.inject = Some(FastPath::Dma),
                "mkp_sd_inject=hs" => opts.inject = Some(FastPath::Hs),
                _ => {}
            }
        }
        opts
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict { Ok, Refused(&'static str), Failed(&'static str) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QualifyReport {
    pub dma: Verdict,
    pub hs: Verdict,
    pub card_hz: u64,
    pub ciu_hz: u64,
    pub golden_crc: u32,
    pub reinit: bool,
}

fn buffer(bytes: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(bytes).ok()?;
    buf.resize(bytes, 0);
    Some(buf)
}

fn verify<M: MmioSpace>(host: &mut DwMmc<M>, golden: &[u8], scratch: &mut [u8], inject: bool) -> Verdict {
    let mut off = 0;
    for (k, (lba, sectors)) in SELF_TEST_REGIONS.into_iter().enumerate() {
        let len = sectors * SECTOR;
        let sample = &mut scratch[..len];
        sample.fill(0xC3 ^ k as u8);
        host.dma_fill(0x5A ^ k as u8);
        let faults = host.stats().faults;
        let dma = host.dma_attached();
        if host.read_sectors(lba, sample).is_err() || host.stats().faults != faults || host.dma_attached() != dma {
            return Verdict::Failed("transfer fault");
        }
        if inject { sample[0] ^= 1; }
        if *sample != golden[off..off + len] { return Verdict::Failed("mismatch"); }
        off += len;
    }
    Verdict::Ok
}

fn verify_table<M: MmioSpace>(host: &mut DwMmc<M>) -> SocResult<ParmTable> {
    let table = host.read_parm_table()?;
    table.verify_dho900()?;
    boot_control::verify_dho900_for_boot_control(&table)?;
    Ok(table)
}

/// The caller has initialized and verified the card at the default rung in PIO mode.
pub fn qualify_fast_paths<M: MmioSpace, C: MmioSpace>(
    host: &mut DwMmc<M>, cru: &Cru<C>, default_rung: SdmmcClock, hs_rung: Option<SdmmcClock>,
    dma: Option<Box<dyn IdmacMemory + Send>>, opts: FastPathOptions,
) -> SocResult<(QualifyReport, Option<ParmTable>)> {
    let mut report = QualifyReport {
        dma: Verdict::Refused("oom"), hs: Verdict::Refused("oom"),
        card_hz: host.card_hz(), ciu_hz: host.ciu_hz(), golden_crc: 0, reinit: false,
    };
    let Some(mut golden) = buffer(SELF_TEST_BYTES) else { return Ok((report, None)); };
    let Some(mut scratch) = buffer(MAX_SECTORS_PER_CMD * SECTOR) else { return Ok((report, None)); };
    let faults = host.stats().faults;
    let mut off = 0;
    for (lba, sectors) in SELF_TEST_REGIONS {
        let end = off + sectors * SECTOR;
        if host.read_sectors(lba, &mut golden[off..end]).is_err() || host.stats().faults != faults {
            report.dma = Verdict::Refused("default rung faulted");
            report.hs = report.dma;
            return Ok((report, None));
        }
        off = end;
    }
    report.golden_crc = makepad_os_core::abi::crc32_ieee(&golden);

    report.dma = if !opts.allow_dma {
        drop(dma);
        Verdict::Refused("disabled")
    } else if let Some(mem) = dma {
        if host.attach_dma(mem).is_err() {
            Verdict::Refused("no 32-bit IDMAC")
        } else {
            let verdict = verify(host, &golden, &mut scratch, opts.inject == Some(FastPath::Dma));
            if let Verdict::Failed(_) = verdict { host.retire_dma(); }
            verdict
        }
    } else {
        Verdict::Refused("no window")
    };

    report.hs = if !opts.allow_hs {
        Verdict::Refused("disabled")
    } else if report.dma != Verdict::Ok {
        Verdict::Refused("needs dma")
    } else if let Some(hs) = hs_rung {
        match enter_high_speed(host, cru, hs) {
            Ok(HsEntry::Unsupported(why)) => Verdict::Refused(why),
            Err(_) => Verdict::Failed("cmd6/clock"),
            Ok(HsEntry::Enabled { .. }) => {
                let v = verify(host, &golden, &mut scratch, opts.inject == Some(FastPath::Hs));
                let faults = host.stats().faults;
                let hs_verdict = if v == Verdict::Ok && (verify_table(host).is_err() || host.stats().faults != faults || host.card_hz() != SD_HS_HZ) {
                    Verdict::Failed("partition table/clock")
                } else { v };
                if !host.dma_attached() { report.dma = Verdict::Failed("during hs"); }
                hs_verdict
            }
        }
    } else {
        Verdict::Refused("no gpll")
    };

    let refreshed_table = if let Verdict::Failed(_) = report.hs {
        let mem = host.detach_dma();
        // Best-effort clock gate: the HS clock may be dead, and `init_card` right after
        // resets the controller and reinitialises the card once the default rung is restored.
        let _ = host.disable_clock();
        cru.set_sdmmc_clock(default_rung)?;
        cru.set_sdmmc_default_phases();
        host.set_ciu_hz(default_rung.ciu_hz);
        host.init_card(SD_DS_HZ)?;
        let refreshed = verify_table(host)?;
        report.reinit = true;
        if let Some(mem) = mem {
            host.attach_dma(mem)?;
            if verify(host, &golden, &mut scratch, false) != Verdict::Ok {
                host.retire_dma();
                report.dma = Verdict::Failed("after reinit");
            }
        }
        Some(refreshed)
    } else { None };
    report.card_hz = host.card_hz();
    report.ciu_hz = host.ciu_hz();
    Ok((report, refreshed_table))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cru_grf::{
        sdmmc_clock_from_gpll, CRU_BASE, CRU_SDMMC_CON0, CRU_SDMMC_CON1, SDMMC_SCLK_HS_TARGET_HZ, SDMMC_SCLK_TARGET_HZ,
    };
    use crate::dwmmc::{test_dma::{window, Fault, Ram}, tests::{parm_block, stock_card, Card}};
    use crate::mmio::MockMmio;

    struct Outcome {
        report: QualifyReport,
        refreshed_table: Option<ParmTable>,
        stats: SdStats,
        attached: bool,
        ram: Ram,
        clocks: MockMmio,
    }

    fn qualify(m: &MockMmio<Card>, args: &str, faults: impl IntoIterator<Item = Fault>) -> Outcome {
        let default = sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_TARGET_HZ).unwrap();
        let hs = sdmmc_clock_from_gpll(800_000_000, SDMMC_SCLK_HS_TARGET_HZ);
        let mut host = DwMmc::new(m, SDMMC_BASE, default.ciu_hz);
        host.init_card(SD_DS_HZ).unwrap();
        let (mem, ram) = window(m);
        ram.lock().unwrap().faults.extend(faults);
        let clocks = MockMmio::new();
        let (report, refreshed_table) = qualify_fast_paths(&mut host, &Cru::new(&clocks), default, hs, Some(Box::new(mem)),
            FastPathOptions::from_bootargs(args)).unwrap();
        Outcome { report, refreshed_table, stats: host.stats(), attached: host.dma_attached(), ram, clocks }
    }

    #[test]
    fn qualify_enables_dma_and_hs_on_a_good_card() {
        let m = stock_card();
        let mut golden = Vec::new();
        for (k, (lba, sectors)) in SELF_TEST_REGIONS.into_iter().enumerate() {
            if k != 0 {
                let pattern: Vec<_> = (0..sectors * SECTOR).map(|i| (k * 17 + i + i / SECTOR) as u8).collect();
                m.dev.borrow_mut().write_bytes(lba, &pattern);
            }
            for i in 0..sectors { golden.extend_from_slice(&m.dev.borrow().sector(lba + i as u64)); }
        }
        assert_eq!(golden.len(), SELF_TEST_BYTES);
        let o = qualify(&m, "", None);
        assert_eq!(o.report, QualifyReport {
            dma: Verdict::Ok, hs: Verdict::Ok, card_hz: SD_HS_HZ, ciu_hz: SD_HS_HZ,
            golden_crc: makepad_os_core::abi::crc32_ieee(&golden), reinit: false,
        });
        assert!(o.attached);
        assert!(o.refreshed_table.is_none());
        assert_eq!((o.stats.dma_chunks, o.stats.pio_chunks, o.stats.faults), (9, 4, 0));
        assert_eq!(o.ram.lock().unwrap().copies, 9);
        let data_commands: Vec<_> = m.writes_to(SDMMC_BASE + CMD).into_iter().map(|c| c & 63)
            .filter(|&c| c == 17 || c == 18).collect();
        assert_eq!(data_commands, [18, 18, 17, 18, 18, 18, 17, 18, 18, 18, 17, 18, 18]);
    }

    #[test]
    fn qualify_refuses_hs_when_card_lacks_it() {
        let m = stock_card();
        m.dev.borrow_mut().ccc = 0;
        let o = qualify(&m, "", None);
        assert_eq!((o.report.dma, o.report.hs), (Verdict::Ok, Verdict::Refused("card has no CMD6")));
        assert!(o.attached);
        assert!(!o.report.reinit);
        assert_eq!(o.report.card_hz, SD_DS_HZ);
    }

    #[test]
    fn qualify_hs_bus_errors_reinit_at_default_rung() {
        let m = stock_card();
        m.dev.borrow_mut().hs_bus_dcrc_left = 1;
        let o = qualify(&m, "", None);
        assert_eq!((o.report.dma, o.report.hs), (Verdict::Ok, Verdict::Failed("transfer fault")));
        assert!(o.report.reinit && o.attached);
        assert_eq!((o.report.card_hz, o.report.ciu_hz), (SD_DS_HZ, SD_DS_HZ));
        assert_eq!((o.stats.faults, o.stats.hs_demoted), (1, 1));
        assert_eq!(o.clocks.writes_to(CRU_BASE + CRU_SDMMC_CON0), [0x0FFE_0004, 0x0FFE_0002]);
        assert_eq!(o.clocks.writes_to(CRU_BASE + CRU_SDMMC_CON1), [0x0FFE_0000; 2]);
        assert_eq!(o.stats.dma_chunks, 4 + 1 + 4);
    }

    #[test]
    fn hs_dma_retirement_returns_the_table_from_reinit() {
        let new_parm = parm_block(concat!("mtdparts=sd:",
            "0x2000@0x6000(misc),0x10000@0x1c000(boot),0x20000@0x2c000(recovery),",
            "0x38000@0x4c000(backup),0x4000@0x90000(makepad)"));
        let expected = ParmTable::parse(&new_parm, dho900_card::PARM_LBA).unwrap();
        // A fault either at the first HS comparison or at its final PARM read must revoke DMA.
        for successful_reads in [4, 8] {
            let m = stock_card();
            m.dev.borrow_mut().parm_after_hs_reset = Some(new_parm);
            let faults = core::iter::repeat_n(Fault::NoRi, successful_reads).chain([Fault::Fbe]);
            let o = qualify(&m, "", faults);
            assert_eq!(o.report.dma, Verdict::Failed("during hs"));
            assert!(o.report.reinit && !o.attached && o.ram.lock().unwrap().retired);
            assert_eq!(o.refreshed_table.as_ref(), Some(&expected));
        }
    }

    #[test]
    fn qualify_dma_silent_corruption_is_caught() {
        let m = stock_card();
        let o = qualify(&m, "", Some(Fault::Corrupt));
        assert_eq!((o.report.dma, o.report.hs), (Verdict::Failed("mismatch"), Verdict::Refused("needs dma")));
        assert_eq!(o.stats.faults, 0);
        assert!(!o.report.reinit && !o.attached);
        assert!(o.ram.lock().unwrap().retired);
    }

    #[test]
    fn qualify_cmd6_error_reinits() {
        let m = stock_card();
        m.dev.borrow_mut().cmd6_error = true;
        let o = qualify(&m, "", None);
        assert_eq!((o.report.dma, o.report.hs), (Verdict::Ok, Verdict::Failed("cmd6/clock")));
        assert!(o.report.reinit && o.attached);
        assert_eq!(o.report.card_hz, SD_DS_HZ);
        assert_eq!(o.stats.dma_chunks, 8);
        assert_eq!(o.stats.last_fault.unwrap().cmd, 6);
        assert_eq!(m.writes_to(SDMMC_BASE + CTYPE), [0, 1, 0, 1]);
    }

    #[test]
    fn qualify_options_and_injection() {
        use Verdict::{Failed, Ok as Pass, Refused};
        for (args, dma, hs, retired, reinit) in [
            ("mkp_sd_dma=0", Refused("disabled"), Refused("needs dma"), false, false),
            ("mkp_sd_hs=0", Pass, Refused("disabled"), false, false),
            ("mkp_sd_inject=dma", Failed("mismatch"), Refused("needs dma"), true, false),
            ("mkp_sd_inject=hs", Pass, Failed("mismatch"), false, true),
        ] {
            let o = qualify(&stock_card(), args, None);
            assert_eq!((o.report.dma, o.report.hs, o.report.reinit), (dma, hs, reinit), "{args}");
            assert_eq!(o.attached, dma == Pass, "{args}");
            assert_eq!(o.ram.lock().unwrap().retired, retired, "{args}");
            assert_eq!(o.report.card_hz, SD_DS_HZ, "{args}");
        }
        let m = stock_card();
        m.dev.borrow_mut().fail_next_read_crc = true;
        let o = qualify(&m, "", None);
        assert_eq!((o.report.dma, o.report.hs), (Refused("default rung faulted"), Refused("default rung faulted")));
        assert!(!o.ram.lock().unwrap().retired && !o.attached);
    }

    #[test]
    fn qualify_recovers_when_hs_clock_updates_fail_until_reset() {
        let m = stock_card();
        m.dev.borrow_mut().fail_clock_updates_until_reset = true;
        let o = qualify(&m, "", None);
        assert_eq!((o.report.dma, o.report.hs), (Verdict::Ok, Verdict::Failed("cmd6/clock")));
        assert!(o.report.reinit && o.attached);
        assert_eq!((o.report.card_hz, o.report.ciu_hz), (SD_DS_HZ, SD_DS_HZ));
        assert!(o.refreshed_table.is_some());
    }
}
