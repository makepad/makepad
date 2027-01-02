//! Shared DMA RAM visible both to the mock controller and through its host-side lease.
use super::{tests::Card, *};
use crate::mmio::{MockMmio, MockRegs};
use std::sync::{Arc, Mutex};

const DESC_BASE: u32 = 0x1000;
const BUF_BASE: u32 = 0x2000;
pub(super) type Ram = Arc<Mutex<DmaRam>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault { Fbe, FbeStuckFsm, Dcrc, Own, Stall, Corrupt, NoRi }

pub(super) struct DmaRam {
    desc: Vec<IdmacDesc>,
    buf: Vec<u8>,
    prepared: Option<usize>,
    pub faults: std::collections::VecDeque<Fault>,
    pub retired: bool,
    /// The card gets other bytes than the buffer holds.
    corrupt_write: bool,
    pub copies: usize,
}

pub(super) struct MockIdmacMem {
    pub ram: Ram,
    pub desc_bus: u32,
    pub buf_bus: u32,
    pub capacity: usize,
    pub len: usize,
}

impl MockIdmacMem {
    pub fn new() -> Self {
        Self {
            ram: Arc::new(Mutex::new(DmaRam {
                desc: vec![IdmacDesc::default(); 256], buf: vec![0; DMA_MIN_BYTES],
                prepared: None, faults: Default::default(), retired: false, corrupt_write: false, copies: 0,
            })),
            desc_bus: DESC_BASE, buf_bus: BUF_BASE, capacity: 256, len: DMA_MIN_BYTES,
        }
    }
}

impl IdmacMemory for MockIdmacMem {
    fn desc_bus(&self) -> u32 { self.desc_bus }
    fn desc_capacity(&self) -> usize { self.capacity }
    fn write_desc(&mut self, i: usize, desc: IdmacDesc) { self.ram.lock().unwrap().desc[i] = desc; }
    fn read_desc0(&self, i: usize) -> u32 { self.ram.lock().unwrap().desc[i].des0 }
    fn buf_bus(&self) -> u32 { self.buf_bus }
    fn buf_len(&self) -> usize { self.len }
    fn fill(&mut self, byte: u8) { self.ram.lock().unwrap().buf.fill(byte); }
    fn begin_device_write(&mut self, len: usize) {
        let mut ram = self.ram.lock().unwrap();
        assert_ne!(ram.desc[0].des0 & IDMAC_OWN, 0, "descriptor publication precedes cache maintenance");
        ram.prepared = Some(len);
    }
    fn finish_device_write(&mut self, out: &mut [u8]) {
        let mut ram = self.ram.lock().unwrap();
        assert_eq!(ram.prepared.take(), Some(out.len()));
        out.copy_from_slice(&ram.buf[..out.len()]);
        ram.copies += 1;
    }
    fn begin_device_read(&mut self, data: &[u8]) {
        let mut ram = self.ram.lock().unwrap();
        assert_ne!(ram.desc[0].des0 & IDMAC_OWN, 0, "descriptor publication precedes cache maintenance");
        ram.buf[..data.len()].copy_from_slice(data);
        ram.prepared = Some(data.len());
    }
    fn retire(&mut self) { self.ram.lock().unwrap().retired = true; }
}

pub(super) fn window(m: &MockMmio<Card>) -> (MockIdmacMem, Ram) {
    let mem = MockIdmacMem::new();
    let ram = mem.ram.clone();
    m.dev.borrow_mut().dma_ram = Some(ram.clone());
    (mem, ram)
}

pub(super) fn device_read(card: &Card, regs: &mut MockRegs, lba: u64) -> u32 {
    let ram = card.dma_ram.clone().unwrap();
    follow_chain(&ram, regs, IDSTS_RI, |buf, at| {
        let sector = card.sector(lba + (at / SECTOR) as u64);
        let start = at % SECTOR;
        let n = (SECTOR - start).min(buf.len());
        buf[..n].copy_from_slice(&sector[start..start + n]);
        n
    })
}

pub(super) fn device_write(card: &mut Card, regs: &mut MockRegs, lba: u64) -> u32 {
    let ram = card.dma_ram.clone().unwrap();
    let mut data = Vec::new();
    let st = follow_chain(&ram, regs, IDSTS_TI, |buf, _| {
        data.extend_from_slice(buf);
        buf.len()
    });
    ram.lock().unwrap().prepared = None;
    if ram.lock().unwrap().corrupt_write { data[0] ^= 0x80; }
    card.write_bytes(lba, &data);
    st
}

/// Follows bus addresses and the published length in each descriptor, as the engine does.
/// `copy` moves what it can of the rest of one buffer, at an offset into the transfer.
fn follow_chain(ram: &Ram, regs: &mut MockRegs, ended: u32, mut copy: impl FnMut(&mut [u8], usize) -> usize) -> u32 {
    let base = SDMMC_BASE;
    assert_eq!(regs.get(base + CTRL) & (CTRL_USE_IDMAC | CTRL_DMA_ENABLE), CTRL_USE_IDMAC | CTRL_DMA_ENABLE);
    assert_eq!(regs.get(base + BMOD), BMOD_DE | BMOD_FB);
    assert_eq!(regs.get(base + PLDMND), 1);
    assert_eq!(regs.get(base + IDINTEN), IDINTEN_ALL);
    let mut ram = ram.lock().unwrap();
    let total = regs.get(base + BYTCNT) as usize;
    assert_eq!(ram.prepared, Some(total));
    let fault = ram.faults.pop_front();
    match fault {
        Some(Fault::Fbe) => { regs.set(base + IDSTS, IDSTS_FBE); return 0; }
        Some(Fault::FbeStuckFsm) => { regs.set(base + IDSTS, IDSTS_FBE | (1 << 13)); return 0; }
        Some(Fault::Dcrc) => return INT_DCRC,
        Some(Fault::Stall) => return 0,
        _ => {}
    }
    let mut bus = regs.get(base + DBADDR);
    let mut transferred = 0;
    loop {
        assert_eq!(bus % 16, 0);
        let i = (bus - DESC_BASE) as usize / size_of::<IdmacDesc>();
        let d = ram.desc[i];
        let len = (d.des1 & 0x1FFF) as usize;
        assert!(len != 0 && len <= total - transferred);
        assert_ne!(d.des0 & IDMAC_OWN, 0);
        assert_eq!(d.des0 & IDMAC_FS != 0, transferred == 0);
        let dst = (d.des2 - BUF_BASE) as usize;
        let mut copied = 0;
        while copied < len {
            copied += copy(&mut ram.buf[dst + copied..dst + len], transferred + copied);
        }
        let last = d.des0 & IDMAC_LD != 0;
        if !last || fault != Some(Fault::Own) { ram.desc[i].des0 &= !IDMAC_OWN; }
        transferred += len;
        if last {
            assert_eq!(d.des0 & (IDMAC_CH | IDMAC_DIC), 0);
            assert_eq!(d.des3, 0);
            assert_eq!(transferred, total);
            break;
        }
        assert_eq!(d.des0 & (IDMAC_CH | IDMAC_DIC), IDMAC_CH | IDMAC_DIC);
        bus = d.des3;
    }
    if fault == Some(Fault::Corrupt) { ram.buf[transferred - 1] ^= 0x80; }
    ram.corrupt_write = fault == Some(Fault::Corrupt);
    regs.set(base + TCBCNT, transferred as u32);
    regs.set(base + TBBCNT, transferred as u32);
    if fault != Some(Fault::NoRi) { regs.set(base + IDSTS, ended); }
    INT_DTO
}
