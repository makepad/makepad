//! GPU card §§2.4 and 3.2. The same dispatch path handles IRQs and polling.
use crate::{regs::*, V3dMmio};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Client {
    L2t, Cle, Ptb, Pse, Csd, Tlb, Mmu, Tfu, Gmp, Unknown,
}

impl Client {
    pub fn decode(id: u32) -> Self {
        match id {
            0..=0x2f => Self::L2t,
            0x30..=0x37 => Self::Cle,
            0x38 => Self::Ptb,
            0x39 => Self::Pse,
            0x3a => Self::Csd,
            0x40..=0x5f => Self::Tlb,
            0x60..=0x6f => Self::Mmu,
            0x7c..=0x7d => Self::Tfu,
            0x7f => Self::Gmp,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Fault {
    pub status: u32,
    pub va: u32,
    pub id: u32,
    pub client: Client,
    pub gmp_va: u32,
    pub ct0: u32,
    pub ct1: u32,
}

impl Fault {
    pub fn capture(io: &mut impl V3dMmio, status: u32) -> Self {
        let id = io.read(MMU_VIO_ID);
        Self {
            status, id, client: Client::decode(id), va: io.read(MMU_VIO_ADDR),
            gmp_va: io.read(GMP_VIO_ADDR), ct0: io.read(CT0CA), ct1: io.read(CT1CA),
        }
    }
}

pub fn configure(io: &mut impl V3dMmio, interrupts: bool) {
    for (base, mask) in [(HUB, HUB_FAULTS | TFUC), (CORE, FRDONE | FLDONE | OUTOMEM | CSDDONE)] {
        io.write(base + INT_MSK_SET, u32::MAX);
        io.write(base + INT_CLR, u32::MAX);
        if interrupts { io.write(base + INT_MSK_CLR, mask); }
    }
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub struct Pending {
    pub hub: u32,
    pub core: u32,
}

pub fn take(io: &mut impl V3dMmio) -> Pending {
    let mut ack = |base| {
        let bits = io.read(base + INT_STS);
        if bits != 0 { io.write(base + INT_CLR, bits); }
        bits
    };
    Pending { hub: ack(HUB), core: ack(CORE) }
}
