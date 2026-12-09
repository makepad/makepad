//! A mock ANS2: registers, the linear queues and the NVMMU TCBs, executing commands against an
//! in-memory flash by the TCB (as the hardware's DMA does) and posting standard completions.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use makepad_os_core::gpt::{self, GptEntry, GptRefusal, LbaWrite, NsGeometry, MAKEPADOS_STORE_TYPE_GUID};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{reg, CC_EN, CSTS_RDY};
use makepad_os_core::store::BlockDevice;

use crate::ans::{Access, AnsNvme, Coprocessor};
use crate::mmio::mock::{FakeClock, MockDma, MockMmio};
use crate::regs::*;

const LBAS: u64 = 512;
const LBA: usize = 4096;
/// APFS container type GUID (7C3457EF-0000-11AA-AA11-00306543ECAC), on-disk byte order.
const APFS_TYPE_GUID: [u8; 16] = [0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const APFS: (u64, u64) = (6, 63);
const STORE: (u64, u64) = (64, 447);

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
        let len = u32::from_le_bytes(tcb[TCB_LENGTH..TCB_LENGTH + 4].try_into().unwrap()) as usize;

        let mut status = 0u16;
        let (slba, nlb) = (u64::from(cdw(10)) | u64::from(cdw(11)) << 32, (cdw(12) & 0xffff) + 1);
        match (qid, opcode) {
            (0, 0x06) => {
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
            (0, 0x05) => self.cq[1] = (prp1, 0, 1),
            (0, 0x01) => {
                assert_ne!(self.cq[1].0, 0, "the I/O CQ exists before its SQ");
                self.io_sq = prp1;
            }
            (1, 0x02) => {
                assert_eq!(len, nlb as usize * LBA);
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_FROM_DEVICE);
                for (i, page) in prp_pages(dma, prp1, prp2, len).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.write(page, &self.flash[at..at + 4096]);
                }
            }
            (1, 0x01) => {
                assert_eq!(len, nlb as usize * LBA);
                assert_eq!(tcb[TCB_DMA_FLAGS], TCB_DMA_TO_DEVICE);
                for (i, page) in prp_pages(dma, prp1, prp2, len).into_iter().enumerate() {
                    let at = slba as usize * LBA + i * 4096;
                    dma.read(page, &mut self.flash[at..at + 4096]);
                }
            }
            (1, 0x00) => {}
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
        reg::CSTS => Some(if regs.get(reg::CC) & CC_EN != 0 { CSTS_RDY } else { 0 }),
        NVMMU_TCB_STAT => Some(0),
        _ => None,
    });
    let (a, d) = (ans.clone(), dma.clone());
    mmio.on_write(move |regs, off, v| {
        match off {
            LINEAR_ASQ_DB => a.borrow_mut().execute(regs, &d, 0, v),
            LINEAR_IOSQ_DB => a.borrow_mut().execute(regs, &d, 1, v),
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
    assert!(matches!(AnsNvme::start(mmio.clone(), dma, FakeClock::default(), coproc), Err(HalError::Io)), "firmware that never reports BOOT_STATUS_OK times out");
    assert!(!mmio.writes().iter().any(|w| w.0 == reg::CC), "the controller is not touched before its firmware is up");
}

#[test]
fn store_partition_round_trip_and_containment() {
    let (mut dev, _, _, ans) = start(mac_with_store());
    let Access::Store(w) = dev.access() else { panic!("a disk with a MakepadOS store partition is writable") };
    assert_eq!((w.first_lba(), w.last_lba()), STORE);
    assert_eq!(dev.block_count(), STORE.1 - STORE.0 + 1, "blocks are the store partition's");
    let apfs_before = ans.borrow().flash[APFS.0 as usize * LBA..(APFS.1 as usize + 1) * LBA].to_vec();

    // 3 blocks: PRP list. 40 blocks: two bounce chunks.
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
    assert_eq!(back, big, "a transfer over two bounce chunks round-trips");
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
    let dma_after = dev.release();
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
