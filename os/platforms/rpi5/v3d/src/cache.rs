use crate::{poll, regs::*, Result, V3dMmio};

fn flush(io: &mut impl V3dMmio, mode: u32) -> Result<()> {
    io.write(L2TCACTL, TMUWCF);
    poll(io, L2TCACTL, |v| v & TMUWCF == 0)?;
    io.write(L2TCACTL, L2TFLS | (mode << 1));
    poll(io, L2TCACTL, |v| v & L2TFLS == 0)?;
    io.barrier();
    Ok(())
}

pub fn invalidate(io: &mut impl V3dMmio) -> Result<()> {
    io.write(SLCACTL, 0x0f0f_0f0f);
    flush(io, 0)
}

pub fn clean(io: &mut impl V3dMmio) -> Result<()> {
    flush(io, FLM_CLEAN)
}
