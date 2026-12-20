use crate::{poll, regs::*, Error, Result, V3dMmio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V3dStepping {
    C0C1,
    D0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub hub: [u32; 4],
    pub core: [u32; 3],
    pub uif: u32,
    pub iprev: u8,
    pub stepping: V3dStepping,
    pub pa_bits: u8,
    pub va_bits: u8,
}

pub fn probe(io: &mut impl V3dMmio) -> Result<Identity> {
    let hub = [HUB_IDENT0, HUB_IDENT1, HUB_IDENT2, HUB_IDENT3].map(|pa| io.read(pa));
    if hub[0] != 0x4255_4856 || hub[1] & 0xfff != 0x117 || hub[2] & 0x100 == 0 {
        return Err(Error::UnsupportedHardware);
    }
    let iprev = (hub[3] >> 8) as u8;
    let stepping = match iprev {
        2..=7 => V3dStepping::C0C1,
        10 => V3dStepping::D0,
        _ => return Err(Error::UnsupportedHardware),
    };
    let core = [CTL_IDENT0, CTL_IDENT1, CTL_IDENT2].map(|pa| io.read(pa));
    let debug = io.read(MMU_DEBUG_INFO);
    let va_bits = 30 + ((debug >> 4) & 15) as u8;
    let pa_bits = 30 + ((debug >> 8) & 15) as u8;
    if core[0] & 0xff_ffff != 0x44_3356 || (va_bits, pa_bits) != (32, 40) {
        return Err(Error::UnsupportedHardware);
    }
    Ok(Identity { hub, core, uif: io.read(HUB_UIFCFG), iprev, stepping, pa_bits, va_bits })
}

fn power_write(io: &mut impl V3dMmio, value: u32) {
    io.write(PM_GRAFX, PM_PASSWORD | (value & 0x00ff_ffff));
}

pub fn power_on(io: &mut impl V3dMmio) -> Result<()> {
    let mut pm = io.read(PM_GRAFX);
    if pm & POWOK == 0 {
        power_write(io, pm | POWUP);
        pm = poll(io, PM_GRAFX, |v| v & POWOK != 0)?;
    }
    pm &= !ISPOW;
    power_write(io, pm);
    power_write(io, pm | V3DRSTN);
    io.barrier();
    io.enable_clock()
}

pub fn soft_reset(io: &mut impl V3dMmio) -> Result<()> {
    io.write(GMP_CFG, STOP_REQ);
    poll(io, GMP_STATUS, |v| v & GMP_BUSY == 0)?;
    io.write(SMS_REE_CS, 4);
    poll(io, SMS_REE_CS, |v| !matches!(v & 15, 10 | 11))?;
    let pm = io.read(PM_GRAFX);
    power_write(io, pm & !V3DRSTN);
    io.barrier();
    io.delay_us(10);
    power_write(io, pm | V3DRSTN);
    io.barrier();
    io.write(GMP_CFG, 0);
    io.write(L2TFLSTA, 0);
    io.write(L2TFLEND, u32::MAX);
    Ok(())
}
