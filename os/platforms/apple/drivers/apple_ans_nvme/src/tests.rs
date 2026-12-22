//! A mock ANS2: registers, the linear queues and the NVMMU TCBs, executing commands against an
//! in-memory flash by the TCB (as the hardware's DMA does) and posting standard completions.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use makepad_os_core::gpt::{self, GptEntry, GptRefusal, LbaWrite, NsGeometry, MAKEPADOS_HOME_TYPE_GUID, MAKEPADOS_STORE_TYPE_GUID};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{reg, slots_of, Reaper, Tags, CC_EN, CSTS_RDY};
use makepad_os_core::store::BlockDevice;

use crate::ans::{validate_exec_command, Access, AnsConfig, AnsGen, AnsNvme, Coprocessor, WritePolicy, MIN_STORE_FIRST_LBA};
use crate::io::{Io, IoPort, Op, Partition, Shared, Volume, SLOTS, SLOT_BYTES, TRANSFER_SLOTS};
use crate::mmio::mock::{FakeClock, MockBuf, MockDma, MockMmio};
use crate::regs::*;

const LBAS: u64 = 2048;
const LBA: usize = 4096;
/// APFS container type GUID (7C3457EF-0000-11AA-AA11-00306543ECAC), on-disk byte order.
const APFS_TYPE_GUID: [u8; 16] = [0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const APFS: (u64, u64) = (6, 63);
const STORE: (u64, u64) = (64, 1599);
const HOME: (u64, u64) = (1600, 1983);

struct Flash(Vec<u8>);

impl LbaWrite for Flash {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        let at = lba as usize * LBA;
        self.0[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

/// A disk with this GPT (None: no GPT at all), every LBA filled with a byte pattern of its number.
fn flash(entries: Option<&[GptEntry]>) -> Vec<u8> {
    let mut f = Flash(vec![0; LBAS as usize * LBA]);
    for lba in 0..LBAS as usize {
        f.0[lba * LBA..(lba + 1) * LBA].fill(lba as u8 ^ 0xa5);
    }
    if let Some(entries) = entries {
        gpt::write_table(&mut f, &NsGeometry { lba_count: LBAS, lba_shift: 12 }, [0xd1; 16], entries).unwrap();
    }
    f.0
}

fn entry(type_guid: [u8; 16], unique: u8, (first_lba, last_lba): (u64, u64)) -> GptEntry {
    GptEntry { type_guid, unique_guid: [unique; 16], first_lba, last_lba, attrs: 0 }
}

fn mac_with_store() -> Vec<u8> {
    flash(Some(&[entry(APFS_TYPE_GUID, 1, APFS), entry(MAKEPADOS_STORE_TYPE_GUID, 2, STORE)]))
}

fn mac_only() -> Vec<u8> {
    flash(Some(&[entry(APFS_TYPE_GUID, 1, (6, 505))]))
}

#[derive(Default)]
struct Ans {
    flash: Vec<u8>,
    booted: bool,
    io_sq: u64,
    /// (cq bus, tail, phase) per queue id.
    cq: [(u64, u16, u16); 2],
    /// Every executed command: (queue, opcode, slba, nlb).
    log: Vec<(u16, u8, u64, u32)>,
    tcb_invalidated: Vec<u32>,
    fail_status: Option<u16>,
    stall_next_io: bool,
    hold_ready: bool,
}

fn reg64(regs: &crate::mmio::mock::Regs, off: u32) -> u64 {
    u64::from(regs.get(off)) | u64::from(regs.get(off + 4)) << 32
}

/// The PRP pages of a `len`-byte transfer.
fn prp_pages(dma: &MockDma, prp1: u64, prp2: u64, len: usize) -> Vec<u64> {
    let n = len.div_ceil(4096);
    match n {
        0 => vec![],
        1 => vec![prp1],
        2 => vec![prp1, prp2],
        _ => core::iter::once(prp1).chain((0..n - 1).map(|i| dma.r64(prp2 + 8 * i as u64))).collect(),
    }
}

impl Ans {
    fn execute(&mut self, regs: &crate::mmio::mock::Regs, dma: &MockDma, qid: u16, tag: u32) {
        let (sq, tcb_base) = if qid == 0 { (reg64(regs, reg::ASQ), reg64(regs, NVMMU_ASQ_TCB_BASE)) } else { (self.io_sq, reg64(regs, NVMMU_IOSQ_TCB_BASE)) };
        assert!(regs.get(LINEAR_SQ_CTRL) & LINEAR_SQ_CTRL_EN != 0, "linear submission was enabled first");
        assert!(tag < u32::from(QUEUE_DEPTH), "tags stay below the queue depth");
        let mut sqe = [0u8; 64];
        dma.read(sq + u64::from(tag) * 64, &mut sqe);
        let w = |i: usize| u32::from_le_bytes([sqe[i], sqe[i + 1], sqe[i + 2], sqe[i + 3]]);
        let q = |i: usize| u64::from(w(i)) | u64::from(w(i + 4)) << 32;
        let (opcode, cid, nsid, prp1, prp2) = (sqe[0], (w(0) >> 16) as u16, w(4), q(24), q(32));
        let cdw = |n: usize| w(40 + 4 * (n - 10));

        // The NVMMU does the DMA from the TCB: it must agree with the command.
        let mut tcb = [0u8; TCB_LEN];
        dma.read(tcb_base + u64::from(tag) * TCB_LEN as u64, &mut tcb);
        let tq = |i: usize| u64::from_le_bytes(tcb[i..i + 8].try_into().unwrap());
        assert_eq!((tcb[TCB_OPCODE], u32::from(tcb[TCB_COMMAND_ID]), u32::from(cid)), (opcode, tag, tag), "TCB opcode and command id match the slot");
        assert_eq!((tq(TCB_PRP1), tq(TCB_PRP2)), (prp1, prp2), "TCB PRPs match the command");
        let tcb_len = u32::from_le_bytes(tcb[TCB_LENGTH..TCB_LENGTH + 4].try_into().unwrap());

        let mut status = 0u16;
        let (slba, nlb) = (u64::from(cdw(10)) | u64::from(cdw(11)) << 32, (cdw(12) & 0xffff) + 1);
        match (qid, opcode) {
            (0, 0x06) => {
                assert_eq!(tcb_len, 0, "Admin TCB length mirrors cdw12 == 0");
                let mut page = vec![0u8; 4096];
                if cdw(10) == 1 {
                    page[77] = 5; // MDTS: 32 pages = 128 KiB
                    page[516..520].copy_from_slice(&1u32.to_le_bytes());
                } else if nsid == 1 {
                    page[0..8].copy_from_slice(&LBAS.to_le_bytes());
                    page[128..132].copy_from_slice(&(12u32 << 16).to_le_bytes());
                } else {
                    status = 0x0b << 1;
                }
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_FROM_DEVICE);
                dma.write(prp1, &page);
            }
            (0, 0x05) => {
                assert_eq!(tcb_len, 0);
                self.cq[1] = (prp1, 0, 1);
            }
            (0, 0x01) => {
                assert_eq!(tcb_len, 0);
                assert_ne!(self.cq[1].0, 0, "the I/O CQ exists before its SQ");
                self.io_sq = prp1;
            }
            (1, 0x02) => {
                assert_eq!(tcb_len, nlb - 1, "I/O Read TCB length holds zero-based nlb - 1");
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_FROM_DEVICE);
                for (i, page) in prp_pages(dma, prp1, prp2, nlb as usize * LBA).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.write(page, &self.flash[at..at + 4096]);
                }
            }
            (1, 0x01) => {
                assert_eq!(tcb_len, nlb - 1, "I/O Write TCB length holds zero-based nlb - 1");
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_TO_DEVICE);
                for (i, page) in prp_pages(dma, prp1, prp2, nlb as usize * LBA).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.read(page, &mut self.flash[at..at + 4096]);
                }
            }
            (1, 0x00) => assert_eq!(tcb_len, 0),
            _ => status = 0x01 << 1,
        }
        if let Some(s) = self.fail_status {
            status = s << 1;
        }
        self.log.push((qid, opcode, slba, nlb));

        let cq_bus = if qid == 0 { reg64(regs, reg::ACQ) } else { self.cq[1].0 };
        let (_, tail, phase) = &mut self.cq[qid as usize];
        let mut cqe = [0u8; 16];
        cqe[8..10].copy_from_slice(&(tag as u16).to_le_bytes());
        cqe[10..12].copy_from_slice(&qid.to_le_bytes());
        cqe[12..14].copy_from_slice(&cid.to_le_bytes());
        cqe[14..16].copy_from_slice(&(status | *phase).to_le_bytes());
        dma.write(cq_bus + u64::from(*tail) * 16, &cqe);
        *tail += 1;
        if *tail == QUEUE_DEPTH {
            *tail = 0;
            *phase ^= 1;
        }
    }

    fn writes(&self) -> Vec<(u64, u32)> {
        self.log.iter().filter(|e| e.0 == 1 && e.1 == 0x01).map(|e| (e.2, e.3)).collect()
    }
}

struct MockCoproc {
    ans: Rc<RefCell<Ans>>,
    boots: bool,
    shut_down: bool,
}

impl Coprocessor for MockCoproc {
    fn boot(&mut self) -> Result<(), HalError> {
        self.ans.borrow_mut().booted = self.boots;
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), HalError> {
        self.shut_down = true;
        Ok(())
    }
}

type Dev = AnsNvme<MockMmio, MockDma, FakeClock, MockCoproc>;

fn hardware(disk: Vec<u8>, boots: bool) -> (MockMmio, MockDma, Rc<RefCell<Ans>>, MockCoproc) {
    let ans = Rc::new(RefCell::new(Ans { flash: disk, cq: [(0, 0, 1); 2], ..Ans::default() }));
    let mmio = MockMmio::new();
    let dma = MockDma::new(0x1_0000_0000);
    mmio.set(reg::CAP, 63 | 1 << 24);
    let a = ans.clone();
    mmio.on_read(move |regs, off| match off {
        BOOT_STATUS => Some(if a.borrow().booted { BOOT_STATUS_OK } else { 0 }),
        reg::CSTS => Some(if a.borrow().hold_ready || regs.get(reg::CC) & CC_EN != 0 { CSTS_RDY } else { 0 }),
        NVMMU_TCB_STAT => Some(0),
        _ => None,
    });
    let (a, d) = (ans.clone(), dma.clone());
    mmio.on_write(move |regs, off, v| {
        match off {
            reg::CC if v & CC_EN != 0 => {
                a.borrow_mut().cq = [(0, 0, 1); 2];
                a.borrow_mut().io_sq = 0;
                return false;
            }
            LINEAR_ASQ_DB => a.borrow_mut().execute(regs, &d, 0, v),
            LINEAR_IOSQ_DB => {
                let mut ans = a.borrow_mut();
                if !core::mem::take(&mut ans.stall_next_io) {
                    ans.execute(regs, &d, 1, v);
                }
            }
            NVMMU_TCB_INVAL => a.borrow_mut().tcb_invalidated.push(v),
            _ => return false,
        }
        true
    });
    let coproc = MockCoproc { ans: ans.clone(), boots, shut_down: false };
    (mmio, dma, ans, coproc)
}

fn start(disk: Vec<u8>) -> (Dev, MockMmio, MockDma, Rc<RefCell<Ans>>) {
    let (mmio, dma, ans, coproc) = hardware(disk, true);
    let dev = AnsNvme::start(mmio.clone(), dma.clone(), FakeClock::default(), coproc).expect("the controller comes up");
    (dev, mmio, dma, ans)
}

#[test]
fn bring_up_through_rtkit_and_linear_queues() {
    let (dev, mmio, _, ans) = start(mac_with_store());
    let order: Vec<u32> = mmio.writes().iter().map(|w| w.0).filter(|o| [MAX_PEND_CMDS_CTRL, LINEAR_SQ_CTRL, reg::ASQ, NVMMU_ASQ_TCB_BASE, reg::CC].contains(o)).collect();
    assert_eq!(order, [MAX_PEND_CMDS_CTRL, LINEAR_SQ_CTRL, reg::ASQ, NVMMU_ASQ_TCB_BASE, reg::CC], "limits, linear mode, queues and TCBs, then enable");
    assert_eq!(mmio.get(MAX_PEND_CMDS_CTRL), 64 << 16 | 64);
    assert_eq!(mmio.get(NVMMU_NUM), 63, "NVMMU holds QUEUE_DEPTH TCBs, zero-based");
    assert_eq!(mmio.get(reg::AQA), 63 << 16 | 63);
    let admin: Vec<u8> = ans.borrow().log.iter().filter(|e| e.0 == 0).map(|e| e.1).collect();
    assert_eq!(admin, [0x06, 0x06, 0x05, 0x01], "identify controller and namespace, create I/O CQ then SQ");
    assert_eq!((dev.lba_count(), dev.lba_shift()), (LBAS, 12));
    let n = ans.borrow().log.len() as u32;
    assert_eq!(ans.borrow().tcb_invalidated.len() as u32, n, "every completed command's TCB is invalidated");

    let (mmio, dma, _, coproc) = hardware(mac_with_store(), false);
    assert!(matches!(AnsNvme::start(mmio.clone(), dma.clone(), FakeClock::default(), coproc), Err(HalError::Io)), "firmware that never reports BOOT_STATUS_OK times out");
    assert!(!mmio.writes().iter().any(|w| w.0 == reg::CC), "the controller is not touched before its firmware is up");
    assert_eq!(dma.live_count(), 0, "failed probe returned every buffer after shutdown");
}

#[test]
fn ans_timeout_recovers_tag_lockstep_test() {
    let (mut dev, mmio, dma, ans) = start(mac_with_store());
    let (cq, entry, phase) = ans.borrow().cq[1];
    let tag = 0u16;
    let pending = vec![0x5a; 3 * LBA];
    ans.borrow_mut().stall_next_io = true;
    mmio.clear_writes();
    assert_eq!(dev.write_blocks(0, &pending), Err(HalError::Io));
    assert_eq!(mmio.writes(), [(LINEAR_IOSQ_DB, u32::from(tag))]);

    let tcb = mmio64(&mmio, NVMMU_IOSQ_TCB_BASE) + u64::from(tag) * TCB_LEN as u64;
    let bounce = dma.r64(tcb + TCB_PRP1 as u64);
    let prps = dma.r64(tcb + TCB_PRP2 as u64);
    let spare = dma.r64(prps + 16);
    let next = vec![0xa5; 4 * LBA];
    ans.borrow_mut().hold_ready = true;
    assert_eq!(dev.write_blocks(8, &next), Err(HalError::Io));
    assert_eq!(mmio.writes().len(), 2, "only CC disable can follow the hung request");
    let mut stored = vec![0; pending.len()];
    dma.read(bounce, &mut stored);
    assert_eq!(stored, pending, "unacknowledged DMA still owns its payload");
    assert_eq!(dma.r64(prps + 16), spare, "the live three-page PRP list was not extended");
    assert_eq!(dma.r64(tcb + TCB_PRP1 as u64), bounce, "the live TCB was not cleared");

    // The device finishes late, after disable was requested. No stale CQE may survive reset.
    dma.write(cq + u64::from(entry) * 16 + 12, &(u32::from(phase) << 16 | u32::from(tag)).to_le_bytes());
    ans.borrow_mut().hold_ready = false;
    dev.write_blocks(8, &next).unwrap();
    let mut back = vec![0; next.len()];
    dev.read_blocks(8, &mut back).unwrap();
    assert_eq!(back, next);
    assert_eq!(ans.borrow().writes(), [(STORE.0 + 8, 4)], "no replay of the failed write");
    let tags: Vec<_> = mmio.writes().into_iter().filter_map(|(off, v)| (off == LINEAR_IOSQ_DB).then_some(v)).collect();
    assert!(tags.iter().all(|&tag| (tag as usize) < SLOTS));

    ans.borrow_mut().stall_next_io = true;
    assert_eq!(dev.flush(), Err(HalError::Io));
    ans.borrow_mut().flash = mac_only();
    assert_eq!(dev.write_blocks(8, &next), Err(HalError::Io), "a changed GPT invalidates the old write proof");
    assert_eq!(ans.borrow().writes(), [(STORE.0 + 8, 4)]);
}

#[test]
fn store_partition_round_trip_and_containment() {
    let (mut dev, _, _, ans) = start(mac_with_store());
    let Access::Store(w) = dev.access() else { panic!("a disk with a MakepadOS store partition is writable") };
    assert_eq!((w.first_lba(), w.last_lba()), STORE);
    assert_eq!(dev.block_count(), STORE.1 - STORE.0 + 1, "blocks are the store partition's");
    let apfs_before = ans.borrow().flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA].to_vec();

    // 3 blocks: PRP list. 40 blocks: two commands under this controller's MDTS.
    let data: Vec<u8> = (0..3 * LBA).map(|i| (i * 7 % 251) as u8).collect();
    dev.write_blocks(5, &data).unwrap();
    let mut back = vec![0u8; data.len()];
    dev.read_blocks(5, &mut back).unwrap();
    assert_eq!(back, data, "a write reads back");
    assert_eq!(&ans.borrow().flash[(STORE.0 as usize + 5) * LBA..(STORE.0 as usize + 8) * LBA], &data[..], "block 5 of the store is LBA 69 of the disk");
    let big: Vec<u8> = (0..40 * LBA).map(|i| (i % 253) as u8).collect();
    dev.write_blocks(100, &big).unwrap();
    let mut back = vec![0u8; big.len()];
    dev.read_blocks(100, &mut back).unwrap();
    assert_eq!(back, big, "a transfer over two commands round-trips");
    dev.flush().unwrap();

    let last = dev.block_count() - 1;
    assert_eq!(dev.write_blocks(last, &vec![0u8; 2 * LBA]), Err(HalError::InvalidArg), "a write past the partition's end is refused");
    assert_eq!(dev.write_blocks(0, &[0u8; 100]), Err(HalError::InvalidArg), "whole blocks only");
    let writes = ans.borrow().writes();
    assert!(writes.iter().all(|&(slba, nlb)| slba >= STORE.0 && slba + u64::from(nlb) - 1 <= STORE.1), "every NVMe Write stayed in the store partition: {writes:?}");
    assert_eq!(&ans.borrow().flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA], &apfs_before[..], "the APFS container is untouched");
    assert!(ans.borrow().log.iter().any(|e| e == &(1, 0x00, 0, 1)), "flush went to the device");
}

#[test]
fn foreign_disks_are_read_only() {
    for (name, disk, why) in [("macOS-only GPT", mac_only(), GptRefusal::NoStorePartition), ("no GPT", flash(None), GptRefusal::NoProtectiveMbr)] {
        let before = disk.clone();
        let (mut dev, _, _, ans) = start(disk);
        assert!(matches!(dev.access(), Access::ReadOnly(r) if *r == why), "{name}: read-only, {why:?}");
        assert!(!dev.is_writable());
        assert_eq!(dev.block_count(), LBAS, "{name}: the whole namespace reads");
        let mut b = vec![0u8; LBA];
        dev.read_blocks(300, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 300u64 as u8 ^ 0xa5), "{name}: reads work");
        assert_eq!(dev.write_blocks(300, &vec![0xee; LBA]), Err(HalError::Unsupported), "{name}: writes are refused");
        assert_eq!(dev.write_blocks(0, &vec![0xee; LBA]), Err(HalError::Unsupported), "{name}: also over the partition table");
        assert_eq!(dev.flush(), Ok(()), "{name}: nothing to flush");
        assert!(ans.borrow().writes().is_empty(), "{name}: no NVMe Write ever reached the controller");
        assert!(!ans.borrow().log.iter().any(|e| e.0 == 1 && e.1 == 0x00), "{name}: nor a Flush");
        assert!(ans.borrow().flash == before, "{name}: the disk is byte-identical");
    }
}

#[test]
fn errors_shutdown_and_release() {
    let (mut dev, mmio, _, ans) = start(mac_with_store());
    ans.borrow_mut().fail_status = Some(0x81);
    let mut b = vec![0u8; LBA];
    assert_eq!(dev.read_blocks(0, &mut b), Err(HalError::Io), "a failed completion is an I/O error");
    ans.borrow_mut().fail_status = None;
    dev.read_blocks(0, &mut b).unwrap();
    assert_eq!(dev.read_blocks(dev.block_count(), &mut b), Err(HalError::InvalidArg), "past the end");

    // Over a whole queue lap: tags wrap and the phase flips.
    for i in 0..130 {
        dev.read_blocks(i % 16, &mut b).unwrap();
    }
    mmio.set(reg::CSTS, 0);
    mmio.on_read(|regs, off| (off == reg::CSTS).then(|| if regs.get(reg::CC) & (3 << 14) != 0 { 2 << 2 } else { 0 }));
    dev.shutdown().unwrap();
    assert_eq!(mmio.get(reg::CC) & (3 << 14), 1 << 14, "normal shutdown requested");
    let dma_after = dev.release().unwrap();
    assert_eq!(dma_after.live_count(), 0, "every queue, TCB array and buffer was freed");
}

#[test]
fn sart_v2_and_v3_preserves_iboot_slots_and_cleans_up() {
    use crate::sart::{config_reg, paddr_reg, size_reg, AppleSart, SartGen, SART_MAX_ENTRIES};
    for gen in [SartGen::V2, SartGen::V3] {
        let mmio = MockMmio::new();
        // iBoot's carve-outs in slots 0..4.
        for i in 0..4 {
            mmio.set(config_reg(i), if gen == SartGen::V3 { 0xFF } else { 0xFF00_0010 });
            mmio.set(paddr_reg(i), 0x10_0000 + i as u32);
            mmio.set(size_reg(i), 0x10);
        }
        let iboot: Vec<u32> = (0..4).flat_map(|i| [config_reg(i), paddr_reg(i), size_reg(i)]).map(|r| mmio.get(r)).collect();
        let mut sart = AppleSart::new(mmio.clone(), gen);
        assert_eq!(sart.add_region(0x8_1000_1000 + 0x800, 0x4000), Err(HalError::UnalignedAddress), "{gen:?}: a PA off the 4 KiB granule");
        assert_eq!(sart.add_region(0x8_1000_0000, 0x4100), Err(HalError::UnalignedAddress), "{gen:?}: a length off the granule");
        assert_eq!(sart.add_region(0x8_1000_0000, 0), Err(HalError::InvalidArg));
        mmio.clear_writes();
        assert_eq!(sart.add_region(0x8_1000_0000, 2 << 20), Ok(4), "{gen:?}: the first free slot after iBoot's");
        let order: Vec<u32> = mmio.writes().iter().map(|w| w.0).collect();
        match gen {
            SartGen::V3 => {
                assert_eq!(order, [paddr_reg(4), size_reg(4), config_reg(4)], "V3: PADDR, SIZE, then CONFIG last");
                assert_eq!((mmio.get(paddr_reg(4)), mmio.get(size_reg(4)), mmio.get(config_reg(4))), (0x81_0000, 512, 0xFF));
            }
            SartGen::V2 => {
                assert_eq!(order, [paddr_reg(4), config_reg(4)], "V2: PADDR, then CONFIG (flags | size) last");
                assert_eq!((mmio.get(paddr_reg(4)), mmio.get(config_reg(4))), (0x81_0000, 0xFF00_0200));
            }
        }
        assert_eq!(sart.add_region(0x9_0000_0000, 0x4000), Err(HalError::InvalidArg), "{gen:?}: one OS region at a time");
        sart.remove_os_region();
        assert_eq!((mmio.get(config_reg(4)), mmio.get(paddr_reg(4)), mmio.get(size_reg(4))), (0, 0, 0), "{gen:?}: the OS slot is cleared");
        let after: Vec<u32> = (0..4).flat_map(|i| [config_reg(i), paddr_reg(i), size_reg(i)]).map(|r| mmio.get(r)).collect();
        assert_eq!(after, iboot, "{gen:?}: iBoot's slots were never written");
        assert!(mmio.writes().iter().all(|w| [config_reg(4), paddr_reg(4), size_reg(4)].contains(&w.0)), "{gen:?}: only slot 4 was touched");
        sart.remove_os_region();

        for i in 0..SART_MAX_ENTRIES {
            mmio.set(config_reg(i), 0xFF);
        }
        assert_eq!(AppleSart::new(mmio.clone(), gen).add_region(0x8_1000_0000, 0x4000), Err(HalError::OutOfMemory), "{gen:?}: a full SART");
    }
}

#[test]
fn ans_store_mount_refuses_apfs_and_formats_only_with_mkpfmt01() {
    use crate::store_gate::{store_plan, StorePlan};
    use makepad_os_core::store::{workspace_len, Store};

    // macOS only: refused, nothing mounted, not a byte written.
    let disk = mac_only();
    let (mut dev, _, _, ans) = start(disk.clone());
    assert_eq!(store_plan(&mut dev), Ok(StorePlan::Refused));
    assert!(ans.borrow().writes().is_empty() && ans.borrow().flash == disk, "an APFS-only disk stays byte-identical");

    // A store partition with no store and no request: left alone.
    let disk = mac_with_store();
    let (mut dev, _, _, ans) = start(disk.clone());
    assert_eq!(store_plan(&mut dev), Ok(StorePlan::LeaveUnformatted), "no MKPFMT01: no auto-format");
    assert!(ans.borrow().writes().is_empty() && ans.borrow().flash == disk);

    // A request naming another partition is no request.
    let mut wrong = mac_with_store();
    assert!(gpt::encode_format_request(&mut wrong[STORE.0 as usize * LBA..], &[0xd1; 16], &[9; 16]));
    assert_eq!(store_plan(&mut start(wrong).0), Ok(StorePlan::LeaveUnformatted));

    // A valid request for exactly this disk and partition: formatted, then a KV pair persists.
    let mut disk = mac_with_store();
    assert!(gpt::encode_format_request(&mut disk[STORE.0 as usize * LBA..], &[0xd1; 16], &[2; 16]));
    let apfs = disk[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA].to_vec();
    let (mut dev, _, _, ans) = start(disk);
    assert_eq!(store_plan(&mut dev), Ok(StorePlan::Format));
    let mut ws = vec![0u8; workspace_len(dev.block_count())];
    let mut store = Store::format(dev, &mut ws).expect("format the requested partition");
    store.put_kv(b"hello", b"m4").unwrap();
    store.flush().unwrap();
    let mut dev = store.into_device();
    assert_eq!(store_plan(&mut dev), Ok(StorePlan::Mount), "a formatted partition mounts");
    let mut ws = vec![0u8; workspace_len(dev.block_count())];
    let mut store = Store::mount(dev, &mut ws).unwrap();
    let mut out = [0u8; 8];
    assert_eq!(store.get_kv(b"hello", &mut out).map(|n| &out[..n]), Ok(&b"m4"[..]));
    let flash = &ans.borrow().flash;
    assert_eq!(&flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA], &apfs[..], "the APFS container is byte-identical");
    assert!(ans.borrow().writes().iter().all(|&(slba, nlb)| slba >= STORE.0 && slba + u64::from(nlb) - 1 <= STORE.1), "every write stayed in the store partition");
}

#[test]
fn sart_exclusive_bounds_canary_and_protected_slots() {
    use crate::sart::{config_reg, paddr_reg, size_reg, AppleSart, SartGen, SART_CANARY_MAGIC};
    let mmio = MockMmio::new();
    let canary = MockMmio::new();
    // Boot-populated firmware slots 0 and 2 (slot 1 left empty).
    mmio.set(config_reg(0), 0xFF);
    mmio.set(paddr_reg(0), 0x20_0000);
    mmio.set(size_reg(0), 0x40);
    mmio.set(config_reg(2), 0xEA);
    mmio.set(paddr_reg(2), 0x30_0000);
    mmio.set(size_reg(2), 0x80);

    // M4 t8132 mode: V3 + exclusive-bounds + sart_canary.
    let mut sart = AppleSart::with_options(mmio.clone(), SartGen::V3, Some(canary.clone()), true);
    mmio.clear_writes();
    assert_eq!(sart.add_region(0x8_1000_0000, 2 << 20), Ok(1), "allocates first unprotected free slot");
    assert_eq!(canary.writes(), [(0, SART_CANARY_MAGIC)], "sart_canary written once on first add_region");
    assert_eq!(mmio.get(paddr_reg(1)), 0x81_0000);
    assert_eq!(mmio.get(size_reg(1)), 512, "exclusive-bounds encodes exact 4 KiB page count");
    assert_eq!(mmio.get(config_reg(1)), 0xFF);
    sart.remove_os_region();
    assert_eq!((mmio.get(config_reg(1)), mmio.get(size_reg(1)), mmio.get(paddr_reg(1))), (0, 0, 0));

    // Re-adding a second region must not rewrite the canary, and boot-protected slot 0 stays protected
    // even if its config register ever read back as 0.
    mmio.set(config_reg(0), 0);
    canary.clear_writes();
    assert_eq!(sart.add_region(0x8_2000_0000, 4 << 12), Ok(1), "protected slot 0 skipped");
    assert!(canary.writes().is_empty(), "sart_canary is written only once");
    sart.remove_os_region();

    // Non-exclusive-bounds V3 encodes `pages - 1`.
    let mmio_incl = MockMmio::new();
    let mut sart_incl = AppleSart::with_options(mmio_incl.clone(), SartGen::V3, None, false);
    assert_eq!(sart_incl.add_region(0x8_1000_0000, 512 << 12), Ok(0));
    assert_eq!(mmio_incl.get(size_reg(0)), 511, "inclusive bounds encodes pages - 1");
}

struct Ans3Mock {
    flash: Vec<u8>,
    booted: bool,
    cq: [(u64, u16, u16); 2],
    log: Vec<(u16, u8, u64, u32)>,
    tcb_invalidated: Vec<u32>,
    tcb_stat_polls: [u8; 64],
    hold_tcb: bool,
    /// Answers that many held commands per mailbox poll, in shuffled order. 0: each at once.
    per_poll: usize,
    /// Tags rung and not answered yet, with their commands as they were at the doorbell.
    held: Vec<(u32, [u8; 64])>,
    most_held: usize,
    shuffle: u32,
    /// Tags from their doorbell to their TCB's invalidation.
    live: u64,
    /// The cids of the I/O completions, in order.
    answers: Vec<u32>,
    /// A command that covers this LBA fails, or gets no answer.
    fail_lba: Option<u64>,
    lose_lba: Option<u64>,
    refuse_irq: bool,
}

impl Default for Ans3Mock {
    fn default() -> Self {
        Self {
            flash: Vec::new(),
            booted: false,
            cq: [(0, 0, 0); 2],
            log: Vec::new(),
            tcb_invalidated: Vec::new(),
            tcb_stat_polls: [0; 64],
            hold_tcb: false,
            per_poll: 0,
            held: Vec::new(),
            most_held: 0,
            shuffle: 0x9e37_79b9,
            live: 0,
            answers: Vec::new(),
            fail_lba: None,
            lose_lba: None,
            refuse_irq: false,
        }
    }
}

fn mmio64(mmio: &MockMmio, off: u32) -> u64 {
    u64::from(mmio.get(off)) | u64::from(mmio.get(off + 4)) << 32
}

fn hook64(regs: &dyn Fn(u32) -> u32, off: u32) -> u64 {
    u64::from(regs(off)) | u64::from(regs(off + 4)) << 32
}

impl Ans3Mock {
    fn ring(&mut self, main_regs: &dyn Fn(u32) -> u32, qbar: &MockMmio, dma: &MockDma, tag: u32) {
        assert_eq!(self.live & 1 << tag, 0, "tag {tag} went out again before its TCB was invalidated");
        self.live |= 1 << tag;
        let mut sqe = [0u8; 64];
        dma.read(mmio64(qbar, ANS3_IOSQ_BASE) + u64::from(tag) * 64, &mut sqe);
        self.held.push((tag, sqe));
        self.most_held = self.most_held.max(self.held.len());
        if self.per_poll == 0 {
            self.answer(main_regs, qbar, dma, 1);
        }
    }

    /// Runs `count` held commands, picked anywhere in the queue.
    fn answer(&mut self, main_regs: &dyn Fn(u32) -> u32, qbar: &MockMmio, dma: &MockDma, count: usize) {
        for _ in 0..count.min(self.held.len()) {
            self.shuffle ^= self.shuffle << 13;
            self.shuffle ^= self.shuffle >> 17;
            self.shuffle ^= self.shuffle << 5;
            let (tag, sqe) = self.held.remove(self.shuffle as usize % self.held.len());
            let mut now = [0u8; 64];
            dma.read(mmio64(qbar, ANS3_IOSQ_BASE) + u64::from(tag) * 64, &mut now);
            assert_eq!(now, sqe, "the entry of tag {tag} changed while its command was in flight");
            let word = |i: usize| u32::from_le_bytes(sqe[i..i + 4].try_into().unwrap());
            let lbas = u64::from(word(40))..u64::from(word(40)) + u64::from(word(48) & 0xffff) + 1;
            if sqe[0] != 0 && self.lose_lba.is_some_and(|lba| lbas.contains(&lba)) {
                continue;
            }
            self.answers.push(tag);
            self.execute(main_regs, qbar, dma, 1, tag);
        }
    }

    fn execute(
        &mut self,
        main_regs: &dyn Fn(u32) -> u32,
        qbar: &MockMmio,
        dma: &MockDma,
        qid: u16,
        tag: u32,
    ) {
        let sq = if qid == 0 { mmio64(qbar, reg::ASQ) } else { mmio64(qbar, ANS3_IOSQ_BASE) };
        let tcb_base = if qid == 0 {
            hook64(main_regs, NVMMU_ASQ_TCB_BASE)
        } else {
            hook64(main_regs, NVMMU_IOSQ_TCB_BASE)
        };
        assert_ne!(sq, 0, "ANS3 queue base programmed in queue_bar");
        assert!(main_regs(LINEAR_SQ_CTRL) & LINEAR_SQ_CTRL_EN != 0);
        assert!(tag < u32::from(QUEUE_DEPTH));
        let mut sqe = [0u8; 64];
        dma.read(sq + u64::from(tag) * 64, &mut sqe);
        let w = |i: usize| u32::from_le_bytes([sqe[i], sqe[i + 1], sqe[i + 2], sqe[i + 3]]);
        let q = |i: usize| u64::from(w(i)) | u64::from(w(i + 4)) << 32;
        let (opcode, cid, nsid, prp1, prp2) = (sqe[0], (w(0) >> 16) as u16, w(4), q(24), q(32));
        let cdw = |n: usize| w(40 + 4 * (n - 10));

        let mut tcb = [0u8; TCB_LEN];
        dma.read(tcb_base + u64::from(tag) * TCB_LEN as u64, &mut tcb);
        let tcb_cid = u16::from_le_bytes([tcb[TCB_COMMAND_ID], tcb[TCB_COMMAND_ID + 1]]);
        let tq = |i: usize| u64::from_le_bytes(tcb[i..i + 8].try_into().unwrap());
        assert_eq!((tcb[TCB_OPCODE], u32::from(tcb_cid), u32::from(cid)), (opcode, tag, tag));
        assert_eq!((tq(TCB_PRP1), tq(TCB_PRP2)), (prp1, prp2));
        let tcb_len = u32::from_le_bytes(tcb[TCB_LENGTH..TCB_LENGTH + 4].try_into().unwrap());

        let mut status = 0u16;
        let (slba, nlb) = (u64::from(cdw(10)) | u64::from(cdw(11)) << 32, (cdw(12) & 0xffff) + 1);
        match (qid, opcode) {
            (0, 0x06) => {
                assert_eq!(tcb_len, 0, "ANS3 Admin Identify TCB length is 0");
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_FROM_DEVICE, "ANS3 Read/Identify uses bit 0");
                let mut page = vec![0u8; 4096];
                if cdw(10) == 1 {
                    page[77] = 8; // 1 MiB, as the M4 reports
                    page[516..520].copy_from_slice(&3u32.to_le_bytes());
                } else if nsid == 1 {
                    page[0..8].copy_from_slice(&LBAS.to_le_bytes());
                    page[128..132].copy_from_slice(&(12u32 << 16).to_le_bytes());
                } else {
                    status = 0x0b << 1;
                }
                dma.write(prp1, &page);
            }
            (0, 0x05) => {
                assert_eq!(tcb_len, 0);
                assert_eq!(tcb[TCB_DMA_FLAGS], 0);
                assert_eq!(mmio64(qbar, ANS3_IOCQ_BASE), 0, "IOCQ mirror happens AFTER Admin Create CQ");
                if self.refuse_irq && cdw(11) & 2 != 0 {
                    status = 0x02 << 1;
                }
            }
            (0, 0x01) => {
                assert_eq!(tcb_len, 0);
                assert_eq!(tcb[TCB_DMA_FLAGS], 0);
                assert_eq!(mmio64(qbar, ANS3_IOSQ_BASE), 0, "IOSQ mirror happens AFTER Admin Create SQ");
            }
            (0, 0x00) | (0, 0x04) => {
                assert_eq!(tcb_len, 0);
                assert_eq!(tcb[TCB_DMA_FLAGS], 0);
            }
            (1, 0x02) => {
                assert_eq!(tcb_len, nlb - 1, "ANS3 I/O Read TCB length holds zero-based nlb - 1");
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_FROM_DEVICE, "ANS3 I/O Read uses bit 0");
                assert_ne!(mmio64(qbar, ANS3_IOCQ_BASE), 0, "IOCQ mirrored before first I/O");
                for (i, page) in prp_pages(dma, prp1, prp2, nlb as usize * LBA).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.write(page, &self.flash[at..at + 4096]);
                }
            }
            (1, 0x01) => {
                assert_eq!(tcb_len, nlb - 1, "ANS3 I/O Write TCB length holds zero-based nlb - 1");
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_TO_DEVICE, "ANS3 I/O Write uses bit 1");
                for (i, page) in prp_pages(dma, prp1, prp2, nlb as usize * LBA).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.read(page, &mut self.flash[at..at + 4096]);
                }
            }
            (1, 0x00) => {
                assert_eq!(tcb_len, 0);
                assert_eq!(tcb[TCB_DMA_FLAGS], 0);
            }
            _ => status = 0x01 << 1,
        }
        if qid == 1 && opcode != 0 && self.fail_lba.is_some_and(|lba| (slba..slba + u64::from(nlb)).contains(&lba)) {
            status = 0x81 << 1;
        }
        self.log.push((qid, opcode, slba, nlb));
        self.tcb_stat_polls[tag as usize] = 2; // busy for 1 poll, then clears on 2nd poll

        let cq_bus = if qid == 0 { mmio64(qbar, reg::ACQ) } else { mmio64(qbar, ANS3_IOCQ_BASE) };
        let (_, tail, phase) = &mut self.cq[qid as usize];
        let mut cqe = [0u8; 16];
        cqe[8..10].copy_from_slice(&(tag as u16).to_le_bytes());
        cqe[10..12].copy_from_slice(&qid.to_le_bytes());
        cqe[12..14].copy_from_slice(&cid.to_le_bytes());
        cqe[14..16].copy_from_slice(&(status | *phase).to_le_bytes());
        dma.write(cq_bus + u64::from(*tail) * 16, &cqe);
        *tail += 1;
        if *tail == QUEUE_DEPTH {
            *tail = 0;
            *phase ^= 1;
        }
    }

    fn writes(&self) -> Vec<(u64, u32)> {
        self.log.iter().filter(|e| e.0 == 1 && e.1 == 0x01).map(|e| (e.2, e.3)).collect()
    }
}

struct MockAns3Coproc {
    ans: Rc<RefCell<Ans3Mock>>,
    main_bar: MockMmio,
    queue_bar: MockMmio,
    dma: MockDma,
    shut_down: bool,
    polls: u32,
}

impl Coprocessor for MockAns3Coproc {
    fn boot(&mut self) -> Result<(), HalError> {
        self.ans.borrow_mut().booted = true;
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), HalError> {
        self.shut_down = true;
        Ok(())
    }
    /// The driver polls while it waits: time for the flash to answer something.
    fn poll(&mut self) {
        self.polls += 1;
        let mut ans = self.ans.borrow_mut();
        let count = ans.per_poll;
        ans.answer(&|off| self.main_bar.get(off), &self.queue_bar, &self.dma, count);
    }
}

type Dev3 = AnsNvme<MockMmio, MockDma, FakeClock, MockAns3Coproc>;

fn start_ans3(disk: Vec<u8>, write_policy: WritePolicy) -> (Dev3, MockMmio, MockMmio, Rc<RefCell<Ans3Mock>>) {
    start_ans3_with(disk, AnsConfig::ans3(write_policy), false)
}

fn start_ans3_with(disk: Vec<u8>, config: AnsConfig, refuse_irq: bool) -> (Dev3, MockMmio, MockMmio, Rc<RefCell<Ans3Mock>>) {
    let ans = Rc::new(RefCell::new(Ans3Mock {
        flash: disk,
        cq: [(0, 0, 1); 2],
        tcb_stat_polls: [0; 64],
        refuse_irq,
        ..Ans3Mock::default()
    }));
    let main_bar = MockMmio::new();
    let queue_bar = MockMmio::new();
    let dma = MockDma::new(0x1_0000_0000);
    main_bar.set(reg::CAP, 63 | 1 << 24);
    let a = ans.clone();
    main_bar.on_read(move |regs, off| match off {
        BOOT_STATUS => Some(if a.borrow().booted { BOOT_STATUS_OK } else { 0 }),
        reg::CSTS => Some(if regs.get(reg::CC) & CC_EN != 0 { CSTS_RDY } else { 0 }),
        o if (ANS3_NVMMU_TCB_STAT_BASE..ANS3_NVMMU_TCB_STAT_BASE + 64).contains(&o) => {
            let group = ((o - ANS3_NVMMU_TCB_STAT_BASE) / 4) as usize;
            let mut st = a.borrow_mut();
            if st.hold_tcb { return Some(u32::MAX); }
            let mut word = 0u32;
            for lane in 0..4usize {
                let cid = group * 4 + lane;
                if st.tcb_stat_polls[cid] > 0 {
                    st.tcb_stat_polls[cid] -= 1;
                    if st.tcb_stat_polls[cid] > 0 {
                        word |= 1u32 << (lane * 5);
                    }
                }
            }
            Some(word)
        }
        _ => None,
    });
    let (a, d, qb) = (ans.clone(), dma.clone(), queue_bar.clone());
    main_bar.on_write(move |regs, off, v| {
        match off {
            reg::CC if v & CC_EN == 0 => {
                let mut st = a.borrow_mut();
                st.cq = [(0, 0, 1); 2];
                st.held.clear();
                for base in [ANS3_IOSQ_BASE, ANS3_IOCQ_BASE] {
                    qb.set(base, 0);
                    qb.set(base + 4, 0);
                }
                return false;
            }
            LINEAR_ASQ_DB => a.borrow_mut().execute(&|off| regs.get(off), &qb, &d, 0, v),
            LINEAR_IOSQ_DB => a.borrow_mut().ring(&|off| regs.get(off), &qb, &d, v),
            NVMMU_TCB_INVAL => {
                let last_qid = a.borrow().log.last().map(|e| e.0).unwrap_or(0);
                let tcb_base = if last_qid == 0 {
                    reg64(regs, NVMMU_ASQ_TCB_BASE)
                } else {
                    reg64(regs, NVMMU_IOSQ_TCB_BASE)
                };
                let mut tcb = [0xffu8; TCB_LEN];
                d.read(tcb_base + u64::from(v) * TCB_LEN as u64, &mut tcb);
                assert!(tcb.iter().all(|&b| b == 0), "ANS3 clears TCB before ringing NVMMU_TCB_INVAL");
                let mut st = a.borrow_mut();
                st.tcb_invalidated.push(v);
                st.live &= !(1 << v);
            }
            _ => return false,
        }
        true
    });
    let coproc = MockAns3Coproc { ans: ans.clone(), main_bar: main_bar.clone(), queue_bar: queue_bar.clone(), dma: dma.clone(), shut_down: false, polls: 0 };
    let dev = AnsNvme::start_with_config(
        main_bar.clone(),
        Some(queue_bar.clone()),
        dma,
        FakeClock::default(),
        coproc,
        config,
    )
    .expect("ANS3 controller starts cleanly");
    (dev, main_bar, queue_bar, ans)
}

#[test]
fn ans3_busy_tcb_rebuilds_both_queues_without_replaying() {
    let (mut dev, mmio, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    ans.borrow_mut().hold_tcb = true;
    mmio.clear_writes();
    let data = [0x73; LBA];
    assert_eq!(dev.write_blocks(3, &data), Err(HalError::Io));
    assert_eq!(mmio.writes().len(), 2, "submit and TCB invalidate only, no CQ reuse");
    ans.borrow_mut().hold_tcb = false;
    let mut back = [0; LBA];
    dev.read_blocks(3, &mut back).unwrap();
    assert_eq!(back, data);
    assert_eq!(ans.borrow().writes(), [(STORE.0 + 3, 1)]);
    assert!(!mmio.writes().iter().any(|&(off, _)| off == LINEAR_SQ_CTRL));
}

#[test]
fn ans3_dual_bar_swapped_tcb_dma_packed_status_and_round_trip() {
    let (mut dev, main_bar, queue_bar, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    assert_eq!(dev.gen(), AnsGen::Ans3);
    assert_eq!(dev.write_policy(), WritePolicy::StorePartitionOnly);
    assert!(dev.is_writable());
    assert_eq!(dev.controller_nn(), 3);
    assert_eq!((dev.lba_count(), dev.lba_shift()), (LBAS, 12));

    // Queue registers must go to `queue_bar` (`reg[9]`), NOT `main_bar`, and ANS3 init order
    // writes LINEAR_SQ_CTRL + NVMMU before CC.EN, IOQA + AQA/ASQ/ACQ before IOCQ/IOSQ mirror.
    assert_eq!(queue_bar.get(reg::AQA), 63 << 16 | 63);
    assert_eq!(queue_bar.get(ANS3_IOQA), 63 << 16 | 63);
    assert_ne!(mmio64(&queue_bar, reg::ASQ), 0);
    assert_ne!(mmio64(&queue_bar, ANS3_IOSQ_BASE), 0);
    assert_ne!(mmio64(&queue_bar, ANS3_IOCQ_BASE), 0);
    assert!(!main_bar.writes().iter().any(|w| [reg::AQA, reg::ASQ, reg::ACQ, MAX_PEND_CMDS_CTRL, UNKNOWN_CTRL].contains(&w.0)),
        "ANS3 must keep AQA/ASQ/ACQ/IOQA on queue_bar and skip ANS2-only main_bar regs");
    let main_order: Vec<u32> = main_bar.writes().iter().map(|w| w.0)
        .filter(|o| [LINEAR_SQ_CTRL, NVMMU_NUM, NVMMU_ASQ_TCB_BASE, NVMMU_IOSQ_TCB_BASE, reg::CC].contains(o))
        .collect();
    assert_eq!(
        main_order,
        [LINEAR_SQ_CTRL, NVMMU_NUM, NVMMU_ASQ_TCB_BASE, NVMMU_IOSQ_TCB_BASE, reg::CC],
        "ANS3 programs LINEAR_SQ_CTRL and NVMMU before enabling CC"
    );
    let qbar_order: Vec<u32> = queue_bar.writes().iter().map(|w| w.0)
        .filter(|o| [ANS3_IOQA, reg::AQA, reg::ASQ, reg::ACQ, ANS3_IOCQ_BASE, ANS3_IOSQ_BASE].contains(o))
        .collect();
    assert_eq!(
        qbar_order,
        [ANS3_IOQA, reg::AQA, reg::ASQ, reg::ACQ, ANS3_IOCQ_BASE, ANS3_IOSQ_BASE],
        "ANS3 writes IOQA, then Admin queues, then mirrors IOCQ/IOSQ after Admin Create"
    );

    let apfs_before = ans.borrow().flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA].to_vec();
    let payload: Vec<u8> = (0..3 * LBA).map(|i| (i * 13 % 251) as u8).collect();
    dev.write_blocks(4, &payload).unwrap();
    let mut back = vec![0u8; payload.len()];
    dev.read_blocks(4, &mut back).unwrap();
    assert_eq!(back, payload);
    dev.flush().unwrap();
    assert_eq!(&ans.borrow().flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA], &apfs_before[..]);
    assert_eq!(ans.borrow().tcb_invalidated.len(), ans.borrow().log.len());

    main_bar.set(reg::CSTS, 0);
    main_bar.on_read(|regs, off| match off {
        reg::CSTS => Some(if regs.get(reg::CC) & (3 << 14) != 0 { 2 << 2 } else { 0 }),
        o if (ANS3_NVMMU_TCB_STAT_BASE..ANS3_NVMMU_TCB_STAT_BASE + 64).contains(&o) => Some(0),
        _ => None,
    });
    dev.shutdown().unwrap();
    let admin_ops: Vec<u8> = ans.borrow().log.iter().filter(|e| e.0 == 0).map(|e| e.1).collect();
    assert_eq!(admin_ops, [0x06, 0x06, 0x05, 0x01, 0x00, 0x04], "ANS3 shutdown deletes I/O SQ then CQ");

    // Live t8132 hardware boots with LINEAR_SQ_CTRL bit 0 already 1; writing it again asserts
    // an async SError, so ANS3 must not write LINEAR_SQ_CTRL when bit 0 is already set.
    let ans2 = Rc::new(RefCell::new(Ans3Mock {
        flash: mac_with_store(),
        cq: [(0, 0, 1); 2],
        tcb_stat_polls: [0; 64],
        ..Ans3Mock::default()
    }));
    let main2 = MockMmio::new();
    let qbar2 = MockMmio::new();
    let dma2 = MockDma::new(0x2_0000_0000);
    main2.set(reg::CAP, 63 | 1 << 24);
    main2.set(LINEAR_SQ_CTRL, LINEAR_SQ_CTRL_EN);
    let a2 = ans2.clone();
    main2.on_read(move |regs, off| match off {
        BOOT_STATUS => Some(if a2.borrow().booted { BOOT_STATUS_OK } else { 0 }),
        reg::CSTS => Some(if regs.get(reg::CC) & CC_EN != 0 { CSTS_RDY } else { 0 }),
        o if (ANS3_NVMMU_TCB_STAT_BASE..ANS3_NVMMU_TCB_STAT_BASE + 64).contains(&o) => Some(0),
        _ => None,
    });
    let (a2, d2, qb2) = (ans2.clone(), dma2.clone(), qbar2.clone());
    main2.on_write(move |regs, off, v| {
        match off {
            LINEAR_ASQ_DB => a2.borrow_mut().execute(&|off| regs.get(off), &qb2, &d2, 0, v),
            LINEAR_IOSQ_DB => a2.borrow_mut().execute(&|off| regs.get(off), &qb2, &d2, 1, v),
            NVMMU_TCB_INVAL => a2.borrow_mut().tcb_invalidated.push(v),
            _ => return false,
        }
        true
    });
    let coproc = MockAns3Coproc { ans: ans2, main_bar: main2.clone(), queue_bar: qbar2.clone(), dma: dma2.clone(), shut_down: false, polls: 0 };
    let _dev2 = AnsNvme::start_with_config(
        main2.clone(),
        Some(qbar2),
        dma2,
        FakeClock::default(),
        coproc,
        AnsConfig::ans3(WritePolicy::ReadOnly),
    )
    .expect("ANS3 boots when LINEAR_SQ_CTRL is already enabled");
    assert!(
        !main2.writes().iter().any(|w| w.0 == LINEAR_SQ_CTRL),
        "ANS3 must skip writing LINEAR_SQ_CTRL when bit 0 is already set"
    );
}

#[test]
fn ans3_strict_read_only_policy_blocks_all_writes_even_with_store_and_format_request() {
    use crate::store_gate::{store_plan, StorePlan};

    let mut disk = mac_with_store();
    assert!(gpt::encode_format_request(&mut disk[STORE.0 as usize * LBA..], &[0xd1; 16], &[2; 16]));
    let before = disk.clone();
    let (mut dev, _, _, ans) = start_ans3(disk, WritePolicy::ReadOnly);

    assert!(matches!(dev.access(), Access::Store(w) if (w.first_lba(), w.last_lba()) == STORE));
    assert!(!dev.is_writable(), "WritePolicy::ReadOnly forces non-writable even on a MakepadOS-Store disk");
    assert_eq!(store_plan(&mut dev), Ok(StorePlan::LeaveUnformatted), "ReadOnly mode never plans Format");
    assert_eq!(dev.write_blocks(0, &vec![0xaa; LBA]), Err(HalError::Unsupported));
    assert_eq!(dev.flush(), Ok(()));
    assert!(ans.borrow().writes().is_empty(), "zero NVMe Write opcodes emitted");
    assert!(!ans.borrow().log.iter().any(|e| e.0 == 1 && e.1 == 0x00), "zero NVMe Flush opcodes emitted");
    assert_eq!(ans.borrow().flash, before, "disk bytes untouched");
}

#[test]
fn hard_command_layer_write_guard_rejects_out_of_window_overflow_and_destructive_opcodes() {
    use makepad_os_core::nvme::{self, Sqe};

    let (mut dev, _, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    let before_flash = ans.borrow().flash.clone();
    let before_log_len = ans.borrow().log.len();

    let rw = |opcode: u8, nsid: u32, slba: u64, nlb: u32| Sqe {
        cdw0: u32::from(opcode),
        nsid,
        prp1: 0x1_0000_0000,
        cdw10: [slba as u32, (slba >> 32) as u32, nlb.wrapping_sub(1) & 0xffff, 0, 0, 0],
        ..Sqe::default()
    };

    // Out-of-window, off-by-one, overflow, GPT header, wrong nsid, wrong byte count, wrong direction.
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, STORE.0 - 1, 1), LBA as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, STORE.1, 2), (2 * LBA) as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, STORE.1 + 1, 1), LBA as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, u64::MAX, 2), (2 * LBA) as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, 0, 1), LBA as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 2, STORE.0, 1), LBA as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 0xffff_ffff, STORE.0, 1), LBA as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, STORE.0, 1), (2 * LBA) as u32, true), Err(HalError::Unsupported));
    assert_eq!(dev.exec_raw_for_test(true, rw(nvme::NVM_WRITE, 1, STORE.0, 1), LBA as u32, false), Err(HalError::Unsupported));

    // Destructive I/O opcodes (Write Uncorrectable, Compare, Write Zeroes, TRIM/DSM, Apple Unmap).
    for op in [0x04u8, 0x05, 0x08, 0x09, 0x80] {
        assert_eq!(dev.exec_raw_for_test(true, rw(op, 1, STORE.0, 1), LBA as u32, false), Err(HalError::Unsupported));
        assert_eq!(dev.exec_raw_for_test(true, rw(op, 1, STORE.0, 1), 0, false), Err(HalError::Unsupported));
    }
    // Destructive Admin opcodes (FW Commit, Format NVM, Security Send, Sanitize, SecureErase, Neuralize, Tunnel, WriteDescTbl, RollbackFW).
    for op in [0x10u8, 0x11, 0x80, 0x81, 0x84, 0xce, 0xd0, 0xd8, 0xe1, 0xe2] {
        let cmd = Sqe { cdw0: u32::from(op), nsid: 1, ..Sqe::default() };
        assert_eq!(dev.exec_raw_for_test(false, cmd, 0, false), Err(HalError::Unsupported));
    }

    assert_eq!(ans.borrow().log.len(), before_log_len, "no rejected command reached any doorbell");
    assert_eq!(ans.borrow().flash, before_flash, "flash is completely unchanged");

    // Even if a store window ever started below MIN_STORE_FIRST_LBA (34), validate_exec_command refuses it.
    let low_disk = flash(Some(&[entry(MAKEPADOS_STORE_TYPE_GUID, 7, (6, 63))]));
    let low_ns = NsGeometry { lba_count: LBAS, lba_shift: 12 };
    struct SliceRead<'a>(&'a [u8]);
    impl makepad_os_core::gpt::LbaRead for SliceRead<'_> {
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
            let at = lba as usize * LBA;
            buf.copy_from_slice(&self.0[at..at + buf.len()]);
            Ok(())
        }
    }
    let mut scratch = vec![0u8; 2 * LBA];
    let low_win = gpt::examine_namespace(&mut SliceRead(&low_disk), 1, &low_ns, &mut scratch).unwrap();
    assert!(low_win.first_lba() < MIN_STORE_FIRST_LBA);
    let low_access = Access::Store(low_win);
    assert_eq!(
        validate_exec_command(true, &rw(nvme::NVM_WRITE, 1, 6, 1), LBA as u32, true, &low_access, WritePolicy::StorePartitionOnly),
        Err(HalError::Unsupported),
        "writes below LBA 34 are unconditionally rejected"
    );
    assert_eq!(
        validate_exec_command(true, &Sqe { cdw0: u32::from(nvme::NVM_FLUSH), nsid: 1, ..Sqe::default() }, 0, false, &low_access, WritePolicy::StorePartitionOnly),
        Err(HalError::Unsupported),
        "flushes on a window below LBA 34 are unconditionally rejected"
    );
}

impl gpt::LbaRead for Flash {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let at = lba as usize * LBA;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
}

#[test]
fn installer_data_must_be_contiguous_and_unshared() {
    let ns = NsGeometry { lba_count: LBAS, lba_shift: 12 };
    let previous = |disk| gpt::examine_with_predecessor(&mut Flash(disk), 1, &ns, &mut [0; 2 * LBA]).unwrap().1;
    let store = entry(MAKEPADOS_STORE_TYPE_GUID, 2, STORE);
    let data = entry(APFS_TYPE_GUID, 1, APFS);
    assert_eq!(previous(mac_with_store()), Some(data));
    assert_eq!(previous(flash(Some(&[entry(APFS_TYPE_GUID, 1, (6, 62)), store]))), None);
    assert_eq!(previous(flash(Some(&[data, store, entry(APFS_TYPE_GUID, 3, (20, 45))]))), None);
}

fn store_and_home() -> Vec<u8> {
    flash(Some(&[entry(APFS_TYPE_GUID, 1, APFS), entry(MAKEPADOS_STORE_TYPE_GUID, 2, STORE), entry(MAKEPADOS_HOME_TYPE_GUID, 3, HOME)]))
}

/// Bytes that name their own place, so a block or a command that goes astray shows.
fn pattern(blocks: usize, seed: u64) -> Vec<u8> {
    (0..blocks * LBA / 8).flat_map(|i| (seed ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)).to_le_bytes()).collect()
}

fn on_flash(ans: &Rc<RefCell<Ans3Mock>>, first_lba: u64, bytes: usize) -> Vec<u8> {
    let at = first_lba as usize * LBA;
    ans.borrow().flash[at..at + bytes].to_vec()
}

fn resets(mmio: &MockMmio) -> usize {
    mmio.writes().iter().filter(|&&(off, v)| off == reg::CC && v & CC_EN != 0).count()
}

#[test]
fn queued_transfers_answer_out_of_order_and_retire_every_tag() {
    let (mut dev, mmio, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    assert_eq!(dev.xfer_bytes(), SLOT_BYTES, "an MDTS of 1 MiB leaves the slot as the limit");
    ans.borrow_mut().per_poll = 3;
    let before = ans.borrow().tcb_invalidated.len();
    ans.borrow_mut().answers.clear();

    // 5 MiB and three blocks: more commands than lanes, the last one short.
    let data = pattern(1283, 1);
    dev.write_blocks(100, &data).unwrap();
    assert!(on_flash(&ans, STORE.0 + 100, data.len()) == data, "every command wrote its own pages to its own LBAs");
    let mut back = vec![0; data.len()];
    dev.read_blocks(100, &mut back).unwrap();
    assert!(back == data, "and reads them back");
    dev.flush().unwrap();

    let st = ans.borrow();
    assert_eq!(st.most_held, TRANSFER_SLOTS, "the queue was filled");
    let written = st.writes();
    assert_eq!(written.len(), 21);
    assert_eq!(written.iter().map(|w| w.1).max(), Some(64), "256 KiB a command");
    assert!(written.windows(2).any(|w| w[1].0 < w[0].0), "the flash took them out of order");
    assert!(st.answers.windows(2).any(|w| w[1] < w[0]), "and answered out of order");
    assert_eq!(st.tcb_invalidated[before..], st.answers[..], "each answer retired its own TCB, once");
    assert_eq!((st.live, dev.in_flight()), (0, 0));
    assert_eq!(resets(&mmio), 1, "no recovery was needed");
}

#[test]
fn an_answer_that_is_there_costs_no_wait() {
    let (mut dev, _, _, _ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    dev.coprocessor_mut().polls = 0;
    let mut buf = vec![0; LBA];
    for block in 0..50 {
        dev.read_blocks(block, &mut buf).unwrap();
    }
    // Every TCB here is still busy at the first look. At the first pause the mailbox is polled.
    assert!(dev.coprocessor_mut().polls <= 1, "{} waits paused", dev.coprocessor_mut().polls);
}

/// The kernel's port in one thread: callers share the controller through `Tags`. While the
/// first one waits for the disk, `meanwhile` runs as the second.
struct Rig {
    dev: RefCell<Dev3>,
    pages: alloc::sync::Arc<Shared<MockBuf>>,
    tags: Tags,
    meanwhile: RefCell<Option<alloc::boxed::Box<dyn FnOnce(&Rig)>>>,
}

impl Rig {
    fn new(dev: Dev3) -> Self {
        let tags = Tags::new();
        tags.open(SLOTS);
        Self { pages: dev.shared().clone(), dev: RefCell::new(dev), tags, meanwhile: RefCell::new(None) }
    }
    fn volume(&self, part: Partition) -> Volume<RigPort<'_>> {
        let dev = self.dev.borrow();
        Volume { port: RigPort(self), part, blocks: dev.blocks_of(part), writable: dev.is_writable() }
    }
    fn wait_for_flash(&self) {
        self.dev.borrow_mut().coprocessor_mut().poll();
        self.reap();
    }
}

impl Reaper for Rig {
    fn park(&self, _: &core::sync::atomic::AtomicU32, _: u32) {
        self.wait_for_flash();
    }
    fn wake(&self, _: &core::sync::atomic::AtomicU32, _: u32) {}
    fn reap(&self) {
        self.dev.borrow_mut().reap(|tag, ok| self.tags.answer(tag, ok, self));
    }
    fn idle(&self) {
        let other = self.meanwhile.borrow_mut().take();
        if let Some(other) = other {
            other(self);
        }
        self.wait_for_flash();
    }
}

struct RigPort<'a>(&'a Rig);

impl IoPort for RigPort<'_> {
    type Buf = MockBuf;
    fn shared(&self) -> &Shared<MockBuf> { &self.0.pages }
    fn claim(&mut self, want: usize) -> u64 { self.0.tags.claim(want, self.0) }
    fn release(&mut self, tags: u64) { self.0.tags.release(tags, self.0) }
    fn open(&mut self, io: Io) -> Result<usize, HalError> { self.0.dev.borrow_mut().open(io) }
    fn submit(&mut self, tag: usize, io: Io) -> Result<(), HalError> {
        self.0.tags.expect(tag);
        self.0.dev.borrow_mut().submit(tag, io)
    }
    fn wait(&mut self, tag: usize) -> bool { self.0.tags.wait(1 << tag, self.0) == 0 }
}

#[test]
fn store_and_home_callers_share_the_queue_inside_their_own_windows() {
    let (mut dev, _, _, ans) = start_ans3(store_and_home(), WritePolicy::StorePartitionOnly);
    let store_data = pattern(1024, 2);
    dev.write_blocks(0, &store_data).unwrap();
    let before = ans.borrow().flash.clone();
    let sent = ans.borrow().log.len();
    ans.borrow_mut().per_poll = 2;
    ans.borrow_mut().most_held = 0;

    let rig = Rig::new(dev);
    let home_data = pattern(300, 3);
    let home_copy = home_data.clone();
    *rig.meanwhile.borrow_mut() = Some(alloc::boxed::Box::new(move |rig: &Rig| {
        let mut home = rig.volume(Partition::Home);
        assert_eq!(home.block_count(), HOME.1 - HOME.0 + 1);
        home.write_blocks(7, &home_copy).unwrap();
        let mut back = vec![0; home_copy.len()];
        home.read_blocks(7, &mut back).unwrap();
        assert!(back == home_copy);
        // One block past either end of Home, the first of which is the store's last.
        assert_eq!(home.write_blocks(HOME.1 - HOME.0, &vec![0; 2 * LBA]), Err(HalError::InvalidArg));
        assert_eq!(home.write_blocks(u64::MAX, &vec![0; LBA]), Err(HalError::InvalidArg));
        let io = Io { part: Partition::Home, op: Op::Write, block: HOME.1 - HOME.0 + 1, bytes: LBA };
        assert_eq!(rig.dev.borrow_mut().submit(SLOTS - 1, io), Err(HalError::InvalidArg), "nor by a bare command");
        let store = Io { part: Partition::Store, block: STORE.1 - STORE.0 + 1, ..io };
        assert_eq!(rig.dev.borrow_mut().submit(SLOTS - 1, store), Err(HalError::InvalidArg));
        let installer = Io { part: Partition::Installer, block: 0, ..io };
        assert_eq!(rig.dev.borrow_mut().submit(SLOTS - 1, installer), Err(HalError::Unsupported), "the installer's data is never written");
        home.flush().unwrap();
    }));
    let mut back = vec![0; store_data.len()];
    rig.volume(Partition::Store).read_blocks(0, &mut back).unwrap();
    assert!(back == store_data, "the store's reader got its own bytes");
    assert!(rig.meanwhile.borrow().is_none(), "both callers ran");

    let st = ans.borrow();
    assert!(st.most_held > TRANSFER_SLOTS, "commands of both were in flight together: {}", st.most_held);
    for &(_, op, slba, nlb) in st.log[sent..].iter().filter(|e| e.1 == 1) {
        assert!(op == 1 && slba >= HOME.0 && slba + u64::from(nlb) - 1 <= HOME.1, "a Home write at {slba}+{nlb}");
    }
    let (from, to) = ((HOME.0 as usize + 7) * LBA, (HOME.0 as usize + 307) * LBA);
    assert!(st.flash[from..to] == home_data[..] && st.flash[..from] == before[..from] && st.flash[to..] == before[to..]);
    assert_eq!((st.live, rig.dev.borrow().in_flight()), (0, 0));
}

#[test]
fn a_failed_command_ends_its_transfer_and_leaves_no_tag_behind() {
    let (mut dev, mmio, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    ans.borrow_mut().per_poll = 3;
    ans.borrow_mut().fail_lba = Some(STORE.0 + 200);
    let data = pattern(1280, 4);
    assert_eq!(dev.write_blocks(0, &data), Err(HalError::Io));
    {
        let st = ans.borrow();
        assert_eq!((st.live, st.held.len(), dev.in_flight()), (0, 0, 0), "what was in flight was waited for");
        let mut starts: Vec<u64> = st.writes().iter().map(|w| w.0).collect();
        starts.sort_unstable();
        assert!(starts.windows(2).all(|w| w[0] < w[1]), "nothing was sent twice");
        assert!(starts.len() < 20, "and nothing more after the error was seen");
    }
    let mut back = vec![0; data.len()];
    assert_eq!(dev.read_blocks(0, &mut back), Err(HalError::Io));
    ans.borrow_mut().fail_lba = None;
    dev.write_blocks(0, &data).unwrap();
    dev.read_blocks(0, &mut back).unwrap();
    assert!(back == data);
    assert_eq!(resets(&mmio), 1, "an error status is one command's: the controller stays up");
}

#[test]
fn a_lost_command_fails_all_in_flight_and_the_next_one_resets() {
    let (mut dev, mmio, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    ans.borrow_mut().per_poll = 2;
    ans.borrow_mut().lose_lba = Some(STORE.0 + 130);
    let data = pattern(1280, 5);
    assert_eq!(dev.write_blocks(0, &data), Err(HalError::Io));
    assert_ne!(ans.borrow().live, 0, "its TCB is still the controller's");
    assert_eq!((dev.in_flight(), resets(&mmio)), (0, 1));
    let sent = ans.borrow().writes().len();
    ans.borrow_mut().lose_lba = None;

    let mut back = vec![0; 4 * LBA];
    dev.read_blocks(0, &mut back).unwrap();
    assert!(back == data[..back.len()], "the first command had reached the disk");
    assert_eq!(resets(&mmio), 2);
    assert_eq!((ans.borrow().live, ans.borrow().writes().len()), (0, sent), "every tag was retired and no write replayed");
    dev.write_blocks(0, &data).unwrap();
    assert!(on_flash(&ans, STORE.0, data.len()) == data);
}

#[test]
fn the_fatal_path_takes_a_busy_controller_over() {
    let crash = pattern(32, 6);
    // (nobody was inside the driver, the commands in flight are answered) -> resets it needs
    for (intact, answers, expect) in [(true, true, 0), (true, false, 1), (false, true, 1)] {
        let (mut dev, mmio, _, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
        ans.borrow_mut().per_poll = 1;
        ans.borrow_mut().lose_lba = (!answers).then_some(STORE.0 + 65);
        dev.open(Io { part: Partition::Store, op: Op::Read, block: 0, bytes: LBA }).unwrap();
        for tag in 0..SLOTS {
            dev.submit(tag, Io { part: Partition::Store, op: Op::Read, block: 64 * (tag as u64 % 20), bytes: SLOT_BYTES }).unwrap();
        }
        assert_eq!(dev.in_flight().count_ones() as usize, SLOTS);
        dev.take_over(intact);
        dev.write_blocks(1500, &crash).and_then(|()| dev.flush()).unwrap();
        assert!(on_flash(&ans, STORE.0 + 1500, crash.len()) == crash);
        assert_eq!(resets(&mmio) - 1, expect, "intact {intact}, answers {answers}");
        assert_eq!(ans.borrow().live, 0);
    }
}

#[test]
fn tags_and_protocol_errors_are_refused() {
    let (mut dev, _, queue_bar, ans) = start_ans3(mac_with_store(), WritePolicy::StorePartitionOnly);
    ans.borrow_mut().per_poll = 1;
    let io = Io { part: Partition::Store, op: Op::Read, block: 0, bytes: LBA };
    dev.submit(3, io).unwrap();
    assert_eq!(dev.submit(3, io), Err(HalError::InvalidArg), "a tag in flight takes no second command");
    assert_eq!(dev.submit(SLOTS, io), Err(HalError::InvalidArg), "a tag without pages");
    assert_eq!(dev.submit(4, Io { bytes: SLOT_BYTES + LBA, ..io }), Err(HalError::InvalidArg), "more than a tag's pages");
    assert_eq!(slots_of(ans.borrow().live).collect::<Vec<_>>(), [3]);

    // A completion for a tag that has no command.
    let (_, entry, phase) = ans.borrow().cq[1];
    let cqe = mmio64(&queue_bar, ANS3_IOCQ_BASE) + u64::from(entry) * 16;
    let dma = dev.coprocessor_mut().dma.clone();
    dma.write(cqe + 8, &(1u32 << 16).to_le_bytes());
    dma.write(cqe + 12, &(u32::from(phase) << 16 | 9).to_le_bytes());
    let mut answers = Vec::new();
    dev.reap(|tag, ok| answers.push((tag, ok)));
    assert_eq!(answers, [(3, false)], "nothing it says is trusted any more");
    assert_eq!(dev.submit(5, io), Err(HalError::Io), "until a reset");
    dev.open(io).unwrap();
    dev.submit(5, io).unwrap();
}

#[test]
fn the_completion_interrupt_is_optional() {
    let irq = AnsConfig { irq: true, ..AnsConfig::ans3(WritePolicy::ReadOnly) };
    for (config, refuse, expect) in [(irq, false, true), (irq, true, false), (AnsConfig::ans3(WritePolicy::ReadOnly), false, false)] {
        let (mut dev, _, _, _) = start_ans3_with(mac_with_store(), config, refuse);
        assert_eq!(dev.interrupts(), expect);
        dev.read_blocks(0, &mut vec![0; LBA]).unwrap();
    }
}
