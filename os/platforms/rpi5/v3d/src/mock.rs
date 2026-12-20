//! Deterministic register and DMA model. It acknowledges command lists,
//! without simulating QPU execution or producing synthetic pixels.
use crate::{irq, regs::*, Dma, Error, Result, V3dMmio, V3dPhysAlloc};
use std::collections::{BTreeMap, VecDeque};

pub struct Allocator {
    pub next_pa: u64,
}

impl Default for Allocator {
    fn default() -> Self { Self { next_pa: 0x2_0000_0000 } }
}

pub struct Block {
    pa: u64,
    data: Vec<u8>,
}

impl Dma for Block {
    fn pa(&self) -> u64 { self.pa }
    fn bytes(&self) -> &[u8] { &self.data }
    fn bytes_mut(&mut self) -> &mut [u8] { &mut self.data }
}

impl V3dPhysAlloc for Allocator {
    type Block = Block;
    fn allocate(&mut self, bytes: usize) -> Result<Block> {
        let pa = self.next_pa;
        self.next_pa = pa.checked_add(bytes as u64).filter(|&p| p <= 1 << 40)
            .ok_or(Error::OutOfMemory)?;
        Ok(Block { pa, data: vec![0xa5; bytes] })
    }
}

pub struct Hardware {
    pub writes: Vec<(u64, u32)>,
    pub regs: BTreeMap<u64, u32>,
    pub reads: BTreeMap<u64, VecDeque<u32>>,
    pub overflows: usize,
    pub fault: u32,
    pub hang: bool,
    pub barriers: usize,
    pub clock: bool,
    pub time: u64,
    pub isr: bool,
    captured: irq::Pending,
}

impl Default for Hardware {
    fn default() -> Self {
        Self {
            writes: Vec::new(), regs: BTreeMap::from([
                (HUB_IDENT0, 0x4255_4856), (HUB_IDENT1, 0x117), (HUB_IDENT2, 0x100),
                (HUB_IDENT3, 10 << 8), (CTL_IDENT0, 0x0744_3356), (CTL_IDENT1, 0x1431),
                (MMU_DEBUG_INFO, 0xa20), (PM_GRAFX, ISPOW),
            ]),
            reads: BTreeMap::new(), overflows: 0, fault: 0, hang: false,
            barriers: 0, clock: false, time: 0, isr: false, captured: irq::Pending::default(),
        }
    }
}

impl Hardware {
    fn signal(&mut self, base: u64, bits: u32) {
        *self.regs.entry(base + INT_STS).or_default() |= bits;
        if self.isr {
            let ack = irq::take(self);
            self.captured.hub |= ack.hub;
            self.captured.core |= ack.core;
        }
    }
}

impl V3dMmio for Hardware {
    fn read(&mut self, pa: u64) -> u32 {
        if let Some(value) = self.reads.get_mut(&pa).and_then(|q| q.pop_front()) {
            return value;
        }
        self.regs.get(&pa).copied().unwrap_or(0)
    }

    fn write(&mut self, pa: u64, value: u32) {
        self.writes.push((pa, value));
        if pa == HUB + INT_CLR || pa == CORE + INT_CLR {
            *self.regs.entry(pa - INT_CLR + INT_STS).or_default() &= !value;
            return;
        }
        self.regs.insert(pa, match pa {
            PM_GRAFX => value & 0x00ff_ffff | POWOK,
            L2TCACTL => 0,
            MMU_CTL => value & !TLB_CLEAR,
            MMUC_CONTROL => value & MMUC_ENABLE,
            _ => value,
        });
        if self.hang { return; }
        match pa {
            CT0QEA if self.fault != 0 => {
                let fault = core::mem::take(&mut self.fault);
                self.signal(HUB, fault);
            }
            CT0QEA | BPOS if self.overflows > 0 => {
                self.overflows -= 1;
                self.signal(CORE, OUTOMEM);
            }
            CT0QEA | BPOS => self.signal(CORE, FLDONE),
            CT1QEA => self.signal(CORE, FRDONE),
            _ => {}
        }
    }

    fn enable_clock(&mut self) -> Result<()> { self.clock = true; Ok(()) }
    fn now_us(&self) -> u64 { self.time }
    fn delay_us(&mut self, us: u32) { self.time += us as u64; }
    fn barrier(&mut self) { self.barriers += 1; }
    fn wait_irq(&mut self, _: u64) -> irq::Pending {
        self.time += 1;
        core::mem::take(&mut self.captured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cache, golden, job::*, mmu, reset, Buffer, V3dStepping};

    #[test]
    fn cold_start_and_sms_isolation() {
        assert_eq!(APERTURES.map(|a| a.0), [0x1002000000,0x1002008000,0x1002030800,0x107d200000]);
        let mut io = Hardware::default();
        io.reads.insert(GMP_STATUS, [8, 1 << 16, 1 << 24, 0].into());
        io.reads.insert(SMS_REE_CS, [0x1a, 0xb, 4].into());
        reset::power_on(&mut io).unwrap();
        assert!(io.clock);
        reset::soft_reset(&mut io).unwrap();
        assert_eq!(io.time, 15);
        assert_eq!(&io.writes[..8], &[
            (0x107d20010c,0x5a00_0005), (PM_GRAFX,0x5a00_0003), (PM_GRAFX,0x5a00_0043),
            (CORE + 0x604,2), (SMS,4), (PM_GRAFX,0x5a00_0003), (PM_GRAFX,0x5a00_0043),
            (CORE + 0x604,0),
        ]);
        assert_eq!(reset::probe(&mut io).unwrap().stepping, V3dStepping::D0);
        io.regs.insert(HUB_IDENT3, 0x0201);
        assert_eq!(reset::probe(&mut io).unwrap().stepping, V3dStepping::C0C1);
        io.regs.insert(HUB_IDENT1, 0x124);
        assert_eq!(reset::probe(&mut io), Err(Error::UnsupportedHardware));
    }

    #[test]
    fn timeouts_prevent_unsafe_progress() {
        let mut io = Hardware::default();
        io.regs.insert(GMP_STATUS, GMP_BUSY);
        assert_eq!(reset::soft_reset(&mut io), Err(Error::Timeout(GMP_STATUS)));
        assert_eq!(io.writes, [(GMP_CFG, 2)]);
        io.regs.insert(GMP_STATUS, 0);
        io.reads.insert(SMS, VecDeque::from(vec![11; 100_001]));
        assert_eq!(reset::soft_reset(&mut io), Err(Error::Timeout(SMS)));
        assert!(!io.writes.iter().any(|&(reg, _)| reg == PM_GRAFX));
    }

    #[test]
    fn flush_order_and_busy_bits() {
        let mut io = Hardware::default();
        io.reads.insert(MMU_CTL, [128, 1, 129, 1].into());
        io.reads.insert(MMUC_CONTROL, [5, 5, 1].into());
        mmu::flush(&mut io).unwrap();
        assert_eq!(io.time, 4);
        io.reads.insert(L2TCACTL, [256, 0, 1, 0, 256, 0, 1, 0].into());
        cache::invalidate(&mut io).unwrap();
        cache::clean(&mut io).unwrap();
        assert_eq!(io.time, 8);
        assert_eq!(io.writes, [
            (HUB+0x1200,5), (HUB+0x1000,3), (CORE+0x24,0x0f0f_0f0f),
            (CORE+0x30,256), (CORE+0x30,1), (CORE+0x30,256), (CORE+0x30,5),
        ]);
    }

    fn setup(io: Hardware) -> (Device<Hardware, Allocator>, Buffer) {
        let interrupts = io.isr;
        let mut dev = Device::new(io, Allocator::default(), interrupts).unwrap();
        let fb = dev.map_scanout(0x1_8000_0000, 128 * 64 * 4).unwrap();
        (dev, fb)
    }

    #[test]
    fn golden_triangle_poll_and_irq() {
        for isr in [false, true] {
            let (mut dev, fb) = setup(Hardware { isr, overflows: 2, ..Hardware::default() });
            let job = golden::triangle(&mut dev, fb, [128,64], 512, true, 0, 1000).unwrap();
            assert_eq!(job.overflows, 2);
            assert_eq!(&job.bcl[..14], &[120,4,27,0,0,127,0,63,0,6,119,0,56,2]);
            assert_eq!(&job.bcl[job.bcl.len()-11..], &[36,4,3,0,0,0,0,0,0,0,4]);
            assert_eq!(&job.rcl[..6], &[121,0,128,0,64,0]);
            assert_eq!(&job.rcl[34..], &[
                124,0,0,0,25,21,0,29,0,176,17,0,32,0,64,0,0,16,0,0,27,
                124,1,0,0,25,21,0,29,0,176,17,0,32,0,64,0,0,16,0,0,27,13
            ]);
            let log = &dev.io().writes;
            assert!(log.contains(&(MMU_PT_PA_BASE, 0x20_0000)));
            assert!(log.contains(&(MMUC_CONTROL, 0x801)));
            assert_eq!(log.contains(&(HUB + INT_MSK_CLR, 0x7a)), isr);
            assert_eq!(log.contains(&(CORE + INT_MSK_CLR, 0x47)), isr);
            let q: Vec<_> = log.iter().copied().filter(|(r, _)| (CT0QTS..=CT0QMS).contains(r)
                || *r == BPOA || *r == BPOS).collect();
            assert_eq!(q.iter().map(|(r,_)| r-CORE).collect::<Vec<_>>(),
                [0x170,0x174,0x15c,0x160,0x168,0x308,0x30c,0x308,0x30c,0x164,0x16c]);
            assert_eq!((q[1].1, q[2].1 & 4095, q[6].1, q[8].1), (4096,2,4096,4096));
            assert_ne!(q[5].1, q[7].1);
            assert_eq!((q[4].1-q[3].1) as usize, job.bcl.len());
            assert_eq!((q[10].1-q[9].1) as usize, job.rcl.len());
            assert_eq!(log.last(), Some(&(L2TCACTL, 5)));
            assert_eq!(dev.allocate(4096, true).unwrap().va(), q[0].1);
        }
    }

    #[test]
    fn hub_fault_captures_then_restores_device() {
        let mut io = Hardware { fault: MMU_PTI | GMPV, ..Hardware::default() };
        io.regs.insert(MMU_VIO_ID, 0x37);
        io.regs.insert(MMU_VIO_ADDR, 0x1234);
        io.regs.insert(GMP_VIO_ADDR, 0x9876);
        let (mut dev, fb) = setup(io);
        let Err(Error::Fault(f)) = golden::triangle(&mut dev, fb, [128,64],512,true,0,10)
            else { panic!("missing fault") };
        assert_eq!((f.client,f.va,f.gmp_va), (irq::Client::Cle,0x1234,0x9876));
        assert_eq!(dev.io().writes.iter().filter(|&&(r,_)| r == SMS).count(), 2);
        golden::triangle(&mut dev, fb, [128,64],512,true,0,10).unwrap();
    }

    #[test]
    fn stalled_binner_never_launches_renderer() {
        let (mut dev, fb) = setup(Hardware { hang: true, ..Hardware::default() });
        let result = golden::triangle(&mut dev, fb, [128,64],512,true,0,20);
        assert!(matches!(result, Err(Error::Timeout(CT0CA))));
        assert!(!dev.io().writes.iter().any(|&(r,_)| r == CT1QEA));
    }

    #[test]
    fn tile_ladder_and_headroom() {
        let colors = [Color::rgba8(Default::default(), None); 8];
        let pass = Pass { size: [1920,1080], colors: &colors[..1], depth: None, scanout: None };
        let grid = pass.grid(0).unwrap();
        assert_eq!((grid.count, grid.tsda, grid.initial), ([30,17], 24576, 65536));
        assert_eq!(pass.grid(1000).unwrap().initial, 65536 + 524288);
        assert_eq!(tile_size(&colors[..2],false,false), Ok([64,32]));
        assert_eq!(tile_size(&colors,true,true), Ok([8,8]));
    }
}
