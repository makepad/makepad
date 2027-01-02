//! Gate 0, the power domain and gate 1.

use super::*;

/// PD_VI as it is when off: gated, without power, its bus idle.
fn powered_off() -> MockIo {
    let mut io = MockIo::new();
    io.regs.extend(PD_VI_STOPPED);
    io
}

#[test]
fn survey_reads_the_phy_only_with_power_and_clock() {
    let mut io = MockIo::new();
    io.regs.extend([(CRU_GATE_PHY, 0), (CRU_CLKSEL_VI, 0x4000), (CRU_CLKSEL_CIF_OUT, 0xc001)]);
    io.regs.extend([(GRF_VI_CON0, 0x130), (GRF_VI_CON1, 0x80), (PMU_GRF_VSEL_LOW, 0x54), (PMU_GRF_VSEL_3V3, 0xab)]);
    io.regs.extend([(0xfe87_0000, 0x4d), (0xfe87_0080, 1), (0xfe87_0128, 0x30)]);
    io.regs.extend([(0xfe87_0160, 0x10), (0xfe87_01e0, 0x11), (0xfe87_0260, 0x12)]);
    let phy = PhySurvey { lane_enable: 0x4d, clock_mode: 1, clock_lane_mode: 0x30, settle: [0x10, 0x11, 0x12] };
    let found = Survey {
        clksel_vi: 0x4000,
        clksel_cif_out: 0xc001,
        vi_con: [0x130, 0x80],
        pad_voltage: [0x54, 0xab],
        pads: Ok(()),
        phy: Ok(phy),
    };
    assert_eq!(survey(&mut io), found);

    // The mock fails any access to a PHY without power, clock or release.
    for (address, value) in PD_VI_STOPPED {
        let before = io.regs.insert(address, value);
        assert_eq!(survey(&mut io), Survey { phy: Err(PhyUnread::PowerDomainOff), ..found });
        io.regs.insert(address, before.unwrap_or(0));
    }
    for (address, value) in [(CRU_GATE_PHY, GATE_PHY), (CRU_RESET_PHY, RESET_PHY)] {
        io.regs.insert(address, value);
        assert_eq!(survey(&mut io).phy, Err(PhyUnread::ClockOrReset));
        io.regs.insert(address, 0);
    }
    io.regs.insert(PMU_GRF_VSEL_3V3, 0x40);
    assert_eq!(survey(&mut io).pads, Err(CameraError::UnsafeIoVoltage { low: 0x54, high: 0x40 }));
    assert!(io.writes.is_empty());
}

#[test]
fn power_domain_goes_up_and_down_in_order() {
    let (mut camera, mut io) = (Camera::new(), powered_off());
    camera.power_up_domain(&mut io).unwrap();
    assert_eq!(io.writes, [(CRU_GATE_VI, 0x003f_0000), (0xfdd9_00a0, 0x0040_0000), (0xfdd9_0050, 0x0008_0000)]);
    camera.power_up_domain(&mut io).unwrap();
    assert_eq!(io.writes.len(), 3);

    // Not while the sensor or the receiver is in use.
    camera.power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
    assert_eq!(camera.power_down_domain(&mut io), Err(CameraError::WrongPhase(Phase::SensorReady)));
    assert_eq!(camera.power_up_domain(&mut io), Err(CameraError::WrongPhase(Phase::SensorReady)));
    camera.power_off(&mut io).unwrap();

    io.writes.clear();
    camera.power_down_domain(&mut io).unwrap();
    let down = [(CRU_GATE_VI, 0x003f_0000), (0xfdd9_0050, 0x0008_0008), (0xfdd9_00a0, 0x0040_0040)];
    assert_eq!(io.writes, down);
    assert_eq!(check_power_domain(&mut io), Err(CameraError::PowerDomainOff));
    camera.power_down_domain(&mut io).unwrap();
    assert_eq!(io.writes, down);
}

#[test]
fn power_states_that_do_not_follow_end_after_a_millisecond() {
    for (stuck, found) in [(PMU_PWR_DOMAIN_STATUS, 1 << 6), (PMU_BUS_IDLE_ACK, 1 << 3), (PMU_BUS_IDLE_STATE, 1 << 3)] {
        let mut io = powered_off();
        io.stuck = Some(stuck);
        assert_eq!(Camera::new().power_up_domain(&mut io), Err(CameraError::PowerState { address: stuck, found }));
        assert_eq!(io.delayed_us, 1000);
        // The bus stays idle as long as the power is not proven.
        assert_eq!(io.get(PMU_BUS_IDLE_REQUEST) != 0, stuck == PMU_PWR_DOMAIN_STATUS);
    }
    // A bus that stays busy keeps its power and is released again.
    for stuck in [PMU_BUS_IDLE_ACK, PMU_BUS_IDLE_STATE] {
        let mut io = MockIo::new();
        io.stuck = Some(stuck);
        assert_eq!(Camera::new().power_down_domain(&mut io), Err(CameraError::PowerState { address: stuck, found: 0 }));
        assert_eq!((io.delayed_us, io.get(PMU_BUS_IDLE_REQUEST), io.get(PMU_PWR_GATE)), (1000, 0, 0));
        assert_eq!(check_power_domain(&mut io), Ok(()));
    }
}

/// A sensor that answers with its ID until it fails after this many good reads.
struct FailingI2c {
    good: u32,
    reads: u32,
}

impl CameraI2c for FailingI2c {
    fn write(&mut self, _: u8, _: &[u8]) -> Result<(), I2cError> {
        panic!("gate 1 writes no sensor register");
    }

    fn write_read(&mut self, address: u8, out: &[u8], input: &mut [u8]) -> Result<(), I2cError> {
        self.reads += 1;
        if self.reads > self.good * 2 {
            return Err(I2cError::Nack);
        }
        gc2093().write_read(address, out, input)
    }
}

#[test]
fn gate_1_reads_the_id_a_hundred_times() {
    for (good, failure, bytes) in [(u32::MAX / 2, None, 200), (37, Some(CameraError::I2c(I2cError::Nack)), 75)] {
        let (mut camera, mut io, mut i2c) = (Camera::new(), MockIo::new(), FailingI2c { good, reads: 0 });
        let probe = camera.probe_chip_id(&mut io, &mut i2c, MclkSource::Osc24Mhz).unwrap();
        assert_eq!((probe, i2c.reads), (ChipIdProbe { good: good.min(100), failure }, bytes));
        assert_eq!(probe.passed(), failure.is_none());
        // The sensor is in reset without a clock again.
        assert_eq!((camera.phase(), io.get(GPIO4_DATA_H) & PIN_RESET, io.get(GPIO3_DATA_H) & PIN_PWDN), (Phase::Off, 0, 0));
        assert_eq!(io.get(CRU_GATE_CSI) & GATE_CIF_OUT, GATE_CIF_OUT);
    }
    let (mut io, mut i2c) = (MockIo::new(), gc2093());
    io.regs.insert(PMU_GRF_VSEL_3V3, VCCIO6_3V3);
    let error = CameraError::UnsafeIoVoltage { low: VCCIO6_1V8, high: VCCIO6_3V3 };
    assert_eq!(Camera::new().probe_chip_id(&mut io, &mut i2c, MCLK_27M), Err(error));
    assert!(io.writes.is_empty() && i2c.reads.is_empty());
}
