//! A test peer for the R570 queue, host page tables and one GB202 CE
//! submission. Only a usermode doorbell can execute the submitted methods.

use super::*;
use crate::gsp_rpc::element_checksum;
use crate::mock_hw::MockMem;
use gb202::fsp::tests::Channel;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

const BYTES: usize = 65536;
// Deliberately larger than two pages, with a partial last page.
const METHOD_BYTES: u32 = 0x43f1;
const METHOD_DMA_BYTES: usize = 5 * PAGE;
const CHANNEL_PATHS: [&str; 2] = ["direct", "grouped"];
// Advertise private windows, but leave every read unscripted so it panics.
const RUNLIST: u32 = 0x00d0_0000;
const CHRAM: u32 = 0x00d1_0000;
const RUNLIST_ID: u32 = 0x42;
const READBACK_WORD: u32 = 0x7ac3_490e;
const VRAM_VAS: [u64; 2] = [0x200000, 0x210000];
const SYS_VAS: [u64; 6] = [0x220000, 0x230000, 0x240000, 0x241000, 0x242000, 0x243000];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Reject {
    #[default]
    None,
    Root,
    ExplicitBounds,
    BothPdb,
    DefaultVaAlloc,
    MalformedSetReply,
    Unset,
    TlbDenied,
    MethodQuery,
    ShortMethodSize,
    MethodZero,
    MethodTooLarge,
    ShortChannel,
    BothChannels,
    GroupNoFence,
    DirectAlloc,
    FirstVram,
    SecondVram,
    CachedSysmem,
    BothSysmem,
    BothBinds,
    DirectBind,
    DirectSchedule,
    BothSchedules,
    LostSchedule,
    MalformedSchedule,
    MalformedGroupSchedule,
    Attach,
    Disable,
    DisableAfterTimeout,
    Runlist,
    RunlistMismatch,
    LoneGrce,
    MaskedGrce,
    MaskedUnpaired,
    LastRunlist,
    Guard,
    Rc,
    RcWithFence,
    Mmu,
    Corrupt,
    NoFence,
    PartialFence,
    StalledTimer,
    WprOverlap,
}

impl Reject {
    fn retries_grouped(self) -> bool {
        matches!(self, Self::DirectAlloc | Self::DirectBind | Self::DirectSchedule | Self::BothChannels
            | Self::BothBinds | Self::BothSchedules | Self::GroupNoFence | Self::MalformedGroupSchedule)
    }

    fn missing_fence(self) -> bool {
        matches!(self, Self::NoFence | Self::PartialFence | Self::GroupNoFence | Self::Rc | Self::DisableAfterTimeout)
    }

    fn rejects_disable(self) -> bool {
        matches!(self, Self::Disable | Self::DisableAfterTimeout)
    }
}

// DmaBuf reads are volatile loads outside NvTransport. Observe the actual
// word and GPPut at readback and consume them in the synchronous BAR0 peer.
thread_local! {
    static READBACK: Cell<Option<(u64, u32, u32)>> = const { Cell::new(None) };
}

pub(crate) fn record_readback(userd: u64, word: u32, put: u32) {
    READBACK.set(Some((userd, word, put)));
}

#[derive(Default)]
pub(crate) struct Peer {
    pub(crate) runtime: bool,
    channels: BTreeMap<u32, (u64, u64)>, // engine -> (GPFIFO VA, USERD DMA)
    copies: Vec<(u64, u64, usize)>,
    reject: Reject,
    sequence: u32,
    status_sequence: u32,
    objects: BTreeMap<u32, (u32, u32)>, // handle -> (parent, class)
    sys: BTreeMap<u32, (u64, u64)>, // handle -> (DMA address, length)
    vram: BTreeMap<u64, Vec<u8>>, // physical framebuffer offsets
    vram_rejected: bool,
    retry: Option<Vec<u8>>,
    vaspace: u32,
    pgd: u64,
    bound: bool,
    set_attempts: u8,
    invalidate_writes: usize,
    dma_at_query: Option<u32>,
    methods: u64,
    channel_attempts: usize,
    channel: u32,
    group: u32,
    ring: u64,
    userd: u64,
    engine_bound: bool,
    scheduled: bool,
    enables: usize,
    disables: usize,
    fifo_pages: u32,
    runlist_queries: usize,
    doorbells: usize,
    first_ring_ns: u64,
    unloaded: bool,
}

fn write(tx: &Channel, addr: u64, bytes: &[u8]) {
    assert!(tx.dma.with_hw(|_, mem| mem.sys_write(addr, bytes)));
}

fn read64(tx: &Channel, addr: u64) -> u64 {
    let mut bytes = [0; 8];
    assert!(tx.dma.sys_read(addr, &mut bytes), "unbacked DMA address {addr:#x}");
    u64::from_le_bytes(bytes)
}

impl Peer {
    fn copy_engine(&self) -> u32 {
        // Exercise both a GR0-paired COPY0 and a dedicated COPY7.
        if self.reject == Reject::MaskedGrce { 0x09 } else { 0x10 }
    }

    fn runlist_id(&self) -> u32 {
        match self.reject {
            Reject::MaskedGrce => 0,
            Reject::LastRunlist => 0x3fff,
            _ => RUNLIST_ID,
        }
    }

    // Decode the actual tables as a coherent device would, independently
    // of the driver's page-table builder and the RPC 4 registrations.
    fn translate(&self, tx: &Channel, va: u64, sysmem: bool) -> u64 {
        assert!(self.bound && va < 1 << 57);
        let mut table = self.pgd;
        let synced = tx.synced.lock().unwrap();
        for shift in [56, 47, 38, 29, 21] {
            assert_eq!(synced.get(&table), Some(&PAGE));
            let pde = if shift == 21 {
                let dual = table + 16 * ((va >> 21) & 0xff);
                assert_eq!(read64(tx, dual), 0);
                read64(tx, dual + 8)
            } else {
                read64(tx, table + 8 * ((va >> shift) & 0x1ff))
            };
            assert_eq!(pde & 0xfff, 0x0c);
            table = pde & !0xfff;
        }
        assert_eq!(synced.get(&table), Some(&PAGE));
        let pte = read64(tx, table + 8 * ((va >> 12) & 0x1ff));
        assert_eq!(pte & 0xfff, if sysmem { 0x8d } else { 0x81 }, "VA {va:#x}");
        (pte & !0xfff) | (va & 0xfff)
    }

    fn alloc(&mut self, tx: &Channel, p: &mut [u8]) -> u32 {
        let (client, parent, handle, class) = (le32(p, 0), le32(p, 4), le32(p, 8), le32(p, 12));
        assert_eq!(le32(p, 20) as usize, p.len() - 32);
        let params = &p[32..];
        let parent_class = match class {
            0 => {
                assert_eq!((parent, handle, params.len()), (0, client, 72));
                assert_ne!(client, 0);
                assert_eq!(&p[24..32], &[0; 8]);
                assert_eq!((le32(params, 0), le32(params, 4)), (client, u32::MAX));
                assert_eq!(&params[8..18], b"makepad-os");
                assert_eq!(&params[18..], &[0; 54]);
                if self.reject == Reject::Root { return 1; }
                0
            }
            0x80 => 0,
            0x2080 => 0x80,
            0x90f1 => {
                assert_eq!((params.len(), le32(params, 0)), (48, 0));
                assert_eq!(le32(params, 4), 8);
                let bounds = (le64(params, 40), le64(params, 8));
                assert_eq!(&params[16..40], &[0; 24]);
                if self.set_attempts == 0 {
                    assert_eq!(bounds, (VRAM_VAS[0], 1 << 40));
                } else {
                    assert_eq!(self.set_attempts, 1);
                    assert_eq!(bounds, (0, 0));
                    assert_eq!(handle, self.vaspace);
                    assert!(!self.objects.contains_key(&handle));
                    if self.reject == Reject::DefaultVaAlloc { return 0x25; }
                }
                self.vaspace = handle;
                0x80
            }
            0xc761 => 0x2080,
            0xa06c => {
                assert!(self.reject.retries_grouped());
                assert_eq!((self.group, self.doorbells, self.channel_attempts), (0, 0, 1));
                assert_eq!(params.len(), 20);
                assert!(!self.objects.values().any(|&(_, class)| matches!(class, 0xca6f | 0xcab5)));
                assert_eq!((le32(params, 8), le32(params, 12)), (self.vaspace, self.copy_engine()));
                self.group = handle;
                0x80
            }
            0x9067 => {
                assert_eq!(self.channel_attempts, 1);
                assert_eq!(parent, self.group);
                assert_eq!((params.len(), le32(params, 0)), (12, self.vaspace));
                assert_eq!((le32(params, 4), le32(params, 8)), (0, 0));
                0xa06c
            }
            0xca6f => {
                assert!(self.bound && self.channel_attempts < 2);
                assert_eq!(tx.dma.live_dma_allocs(), self.dma_at_query.unwrap() + 1);
                let grouped = self.channel_attempts == 1;
                let device = self.objects[&self.vaspace].0;
                if grouped {
                    assert_eq!(parent, self.group);
                    assert_eq!(self.objects[&self.group], (device, 0xa06c));
                    assert_eq!(self.objects[&le32(params, 24)], (self.group, 0x9067));
                    assert_eq!(le32(params, 28), 0);
                } else {
                    assert_eq!((parent, self.group, self.doorbells), (device, 0, 0));
                    assert!(!self.objects.values().any(|&(_, class)| matches!(class, 0xa06c | 0x9067 | 0xca6f | 0xcab5)));
                    assert_eq!((le32(params, 24), le32(params, 28)), (0, self.vaspace));
                }
                assert_eq!((le32(params, 0xf0), le32(params, 0xf4)), (0, 0x14));
                assert_eq!((params.len(), le32(params, 16), le32(params, 128)), (368, 128, self.copy_engine()));
                self.ring = le64(params, 8);
                assert_eq!(self.ring, SYS_VAS[3]);
                self.userd = self.translate(tx, SYS_VAS[5], true);
                assert_eq!((le32(params, 0), le32(params, 4), le32(params, 20)), (0, 0, 0x0020_0100));
                assert!(params[32..128].iter().chain(&params[132..144]).chain(&params[248..]).all(|&b| b == 0));
                let (instance, methods) = (le64(params, 0x90), le64(params, 0xd8));
                if self.channel_attempts != 0 { assert_eq!(methods, self.methods); }
                self.methods = methods;
                let end = methods + METHOD_DMA_BYTES as u64;
                assert!(instance + 4096 <= methods || end <= instance);
                assert!(!self.sys.values().any(|&(addr, len)| {
                    (instance < addr + len && addr < instance + 4096) || (methods < addr + len && addr < end)
                }));
                for (off, base, size, bytes) in [
                    (0x90, instance, 0x1000, PAGE), (0xa8, self.userd, 0x200, PAGE),
                    (0xc0, instance, 0x200, PAGE), (0xd8, methods, u64::from(METHOD_BYTES), METHOD_DMA_BYTES),
                ] {
                    assert_eq!((le64(params, off), le64(params, off + 8)), (base, size));
                    assert_eq!((le32(params, off + 16), le32(params, off + 20)), (1, 0));
                    assert_eq!(base & 0xfff, 0);
                    assert_eq!(tx.synced.lock().unwrap().get(&base), Some(&bytes));
                    let mut data = vec![0xff; bytes];
                    assert!(tx.dma.sys_read(base, &mut data));
                    assert!(data.iter().all(|&b| b == 0));
                }
                self.channel_attempts += 1;
                if !grouped && self.reject.retries_grouped() {
                    // The grouped retry must re-zero and re-sync all three pages.
                    for base in [instance, self.userd, methods] {
                        write(tx, base, &[0xff; 4]);
                        tx.synced.lock().unwrap().remove(&base);
                    }
                    if !matches!(self.reject, Reject::DirectBind | Reject::BothBinds | Reject::DirectSchedule | Reject::BothSchedules) {
                        p[16..20].copy_from_slice(&0x1fu32.to_le_bytes());
                        return 0;
                    }
                }
                if grouped && self.reject == Reject::BothChannels { return 0x1f; }
                self.channel = handle;
                self.engine_bound = false;
                let cid = if grouped { 7u32 } else { 3u32 };
                p[32 + 0x84..32 + 0x88].copy_from_slice(&cid.to_le_bytes());
                if grouped { 0xa06c } else { 0x80 }
            }
            0xcab5 => {
                // Direct attaches after scheduling. The TSG path attaches before bind.
                assert_eq!((self.engine_bound, self.scheduled), (self.group == 0, self.group == 0));
                assert_eq!(self.doorbells, 0);
                if self.reject == Reject::Attach { return 0x25; }
                assert_eq!((parent, params.len()), (self.channel, 8));
                assert_eq!((le32(params, 0), le32(params, 4)), (1, self.copy_engine()));
                0xca6f
            }
            _ => panic!("unexpected RM class {class:#x}"),
        };
        if class != 0 {
            assert_eq!(self.objects[&client].1, 0);
            assert_eq!(self.objects[&parent].1, parent_class);
        }
        assert!(self.objects.insert(handle, (parent, class)).is_none());
        0
    }

    fn rpc(&mut self, tx: &Channel, function: u32, p: &mut [u8]) -> u32 {
        if self.runtime && !matches!(function, 65 | 47) {
            self.runtime_rpc(function, p);
            return 0;
        }
        if self.vram_rejected {
            assert!(matches!(function, 10 | 47) || (function == 76 && le32(p, 8) == 0x00801814));
        }
        match function {
            65 => {
                assert_eq!(p.len(), 2416);
                p[344] = 2;
                for (offset, value) in [
                    (360, 0x1ffffu64), (368, 0x20000), (400, 0x20000), (408, 0x7e192ffff),
                    (1224, 0x7f5f00000), (1536, 0x7e7996000), (1544, 0x7e7ba2000),
                    (1640, 0x7e7c00000), (1648, 0x7f4200000),
                ] {
                    p[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
                }
                p[424] = 10;
                p[428..430].fill(1);
                p[1260..1265].copy_from_slice(b"GB202");
            }
            103 => return self.alloc(tx, p),
            4 => {
                assert_eq!((self.invalidate_writes, self.runlist_queries), (3, 1));
                let (device, handle, class) = (le32(p, 4), le32(p, 8), le32(p, 12));
                assert_eq!(self.objects[&device], (le32(p, 0), 0x80));
                assert_eq!((le32(p, 20), le32(p, 28)), (0, 0));
                let (length, pages) = (le64(p, 32), le32(p, 40));
                assert_eq!(p.len(), 56 + pages as usize * 8);
                assert_eq!((le32(p, 44), le32(p, 48), le32(p, 52)), (0, pages << 16, 0));
                assert_eq!(length, u64::from(pages) * 4096);
                let first = le64(p, 56);
                let va = if class == 0x82 { VRAM_VAS[self.vram.len()] } else { SYS_VAS[self.sys.len()] };
                assert_eq!(pages, if va < SYS_VAS[2] { 16 } else { 1 });
                for i in 0..pages {
                    assert_eq!(le64(p, 56 + i as usize * 8), first + u64::from(i));
                    assert_eq!(self.translate(tx, va + u64::from(i) * 4096, class == 0x81), (first + u64::from(i)) << 12);
                }
                let flags_format = (le32(p, 16), le32(p, 24));
                match class {
                    0x82 => {
                        assert_eq!(flags_format, (0x4000_0210, 6));
                        assert_eq!((pages, first), (16, [0x2000, 0x2100][self.vram.len()]));
                        if matches!((self.reject, self.vram.len()), (Reject::FirstVram, 0) | (Reject::SecondVram, 1)) {
                            self.vram_rejected = true;
                            return 0x1f;
                        }
                        self.vram.insert(first << 12, vec![0; BYTES]);
                    }
                    0x81 => {
                        assert_eq!(self.vram.len(), 2);
                        if self.sys.is_empty() {
                            let mut start = [0; 3];
                            assert!(tx.dma.sys_read((first << 12) - 1, &mut start));
                            assert_eq!(start, [0xa5, 0, 0x9e]); // guard then source pattern
                        }
                        if let Some(expected) = self.retry.take() {
                            assert_eq!(p, expected.as_slice());
                            if self.reject == Reject::BothSysmem { return 0x25; }
                        } else {
                            assert_eq!(flags_format, (0x4000_1010, 0));
                            if self.sys.is_empty() && matches!(self.reject, Reject::CachedSysmem | Reject::BothSysmem) {
                                let mut retry = p.to_vec();
                                retry[16..20].copy_from_slice(&0x4000_0010u32.to_le_bytes());
                                self.retry = Some(retry);
                                return 0x24;
                            }
                        }
                        self.sys.insert(handle, (first << 12, length));
                    }
                    _ => panic!("unexpected ALLOC_MEMORY class {class:#x}"),
                }
                assert!(self.objects.insert(handle, (device, class)).is_none());
            }
            76 => match le32(p, 8) {
                0x20800170 => {
                    assert!(self.bound && self.invalidate_writes == 3);
                    assert_eq!(p.len(), 24 + 340);
                    assert_eq!(self.objects[&le32(p, 4)].1, 0x2080);
                    for (word, value) in p[24..].chunks_exact_mut(4).zip([4u32, 1, 0x1b, 9, self.copy_engine()]) {
                        word.copy_from_slice(&value.to_le_bytes());
                    }
                }
                0x20801112 => {
                    assert_eq!((p.len(), le32(p, 16)), (24 + 3212, 3212));
                    assert_eq!(self.objects[&le32(p, 4)].1, 0x2080);
                    assert_eq!(le32(p, 24), 2 * self.fifo_pages);
                    assert!(p[28..].iter().all(|&b| b == 0));
                    let id = self.runlist_id();
                    let entries = match self.fifo_pages {
                        0 => {
                            p[32] = 1;
                            [(0x1bu32, 91), (9, id)]
                        }
                        1 => {
                            let paired = self.copy_engine() == 9;
                            let gr = if paired { id } else { id ^ 1 };
                            [(1, gr), (if self.reject == Reject::LoneGrce { 0 } else { 0x10 }, id)]
                        }
                        _ => panic!("read past final FIFO table page"),
                    };
                    self.fifo_pages += 1;
                    p[28..32].copy_from_slice(&2u32.to_le_bytes());
                    for (entry, (engine, runlist)) in p[36..].chunks_exact_mut(100).zip(entries) {
                        entry[8..12].copy_from_slice(&engine.to_le_bytes());
                        entry[12..16].copy_from_slice(&runlist.to_le_bytes());
                        entry[44..48].copy_from_slice(&RUNLIST.to_le_bytes());
                        entry[56..60].copy_from_slice(&CHRAM.to_le_bytes());
                    }
                }
                0x20802a08 => {
                    assert!(self.bound && self.dma_at_query.is_none());
                    assert_eq!((self.invalidate_writes, self.vram.len(), self.sys.len()), (3, 2, 6));
                    assert_eq!(self.objects[&le32(p, 4)], (self.objects[&self.vaspace].0, 0x2080));
                    assert_eq!((p.len(), le32(p, 16)), (28, 4));
                    assert_eq!(&p[24..], &[0; 4]);
                    self.dma_at_query = Some(tx.dma.live_dma_allocs());
                    let size = match self.reject {
                        Reject::MethodQuery => return 0x1f,
                        Reject::MethodZero => 0,
                        Reject::MethodTooLarge => 0x0100_0001,
                        _ => METHOD_BYTES,
                    };
                    p[24..].copy_from_slice(&size.to_le_bytes());
                }
                0x00801813 => {
                    let device = le32(p, 4);
                    assert_eq!(self.objects[&device], (le32(p, 0), 0x80));
                    assert_eq!(self.objects[&self.vaspace], (device, 0x90f1));
                    assert_eq!((p.len(), le32(p, 16)), (56, 32));
                    assert_eq!((le32(p, 32), le32(p, 36)), (2, 1));
                    assert_eq!(le32(p, 40), self.vaspace);
                    assert_eq!(&p[44..], &[0; 12]); // chId, subDeviceId, pasid
                    assert!(!self.bound && self.set_attempts < 2);
                    let pgd = le64(p, 24);
                    assert_ne!(pgd, 0);
                    assert_eq!(pgd & 0xfff, 0);
                    assert_eq!(read64(tx, pgd + 8), 0);
                    if self.set_attempts != 0 { assert_eq!(pgd, self.pgd); }
                    self.pgd = pgd;
                    self.set_attempts += 1;
                    if self.set_attempts == 1 && matches!(self.reject, Reject::ExplicitBounds | Reject::BothPdb | Reject::DefaultVaAlloc) {
                        p[12..16].copy_from_slice(&0x1fu32.to_le_bytes());
                    } else if self.reject == Reject::BothPdb {
                        p[12..16].copy_from_slice(&0x23u32.to_le_bytes());
                    } else {
                        self.bound = true;
                        assert_eq!(self.translate(tx, VRAM_VAS[0], false), 0x0200_0000);
                        if self.reject == Reject::MalformedSetReply {
                            p[16..20].copy_from_slice(&24u32.to_le_bytes());
                        }
                    }
                }
                0x00801814 => {
                    assert!(self.bound && !self.scheduled);
                    assert!(!self.objects.values().any(|&(_, class)| matches!(class, 0xca6f | 0xcab5 | 0xa06c | 0x9067 | 0x81 | 0x82)));
                    let device = le32(p, 4);
                    assert_eq!(self.objects[&device], (le32(p, 0), 0x80));
                    assert_eq!(self.objects[&self.vaspace], (device, 0x90f1));
                    assert_eq!((p.len(), le32(p, 16)), (32, 8));
                    assert_eq!((le32(p, 24), le32(p, 28)), (self.vaspace, 0));
                    assert_eq!(self.translate(tx, VRAM_VAS[1], false), 0x0210_0000);
                    if self.reject == Reject::Unset {
                        p[12..16].copy_from_slice(&0x23u32.to_le_bytes());
                    } else {
                        self.bound = false;
                    }
                }
                0xa06f0104 => {
                    assert!(self.bound && !self.engine_bound && !self.scheduled);
                    assert_eq!(self.objects.values().any(|&entry| entry == (self.channel, 0xcab5)), self.group != 0);
                    assert_eq!((p.len(), le32(p, 16)), (28, 4));
                    assert_eq!(le32(p, 4), self.channel);
                    let parent = if self.group == 0 { self.objects[&self.vaspace].0 } else { self.group };
                    assert_eq!(self.objects[&self.channel], (parent, 0xca6f));
                    assert_eq!(&p[24..], &self.copy_engine().to_le_bytes());
                    if self.reject == Reject::BothBinds || self.reject == Reject::DirectBind && self.group == 0 {
                        p[12..16].copy_from_slice(&0x1fu32.to_le_bytes());
                    } else {
                        self.engine_bound = true;
                    }
                }
                0xa06f0103 | 0xa06c0101 => {
                    assert!(self.bound && self.engine_bound);
                    let grouped = self.group != 0;
                    let (target, cmd) = if grouped { (self.group, 0xa06c0101) } else { (self.channel, 0xa06f0103) };
                    assert_eq!((le32(p, 4), le32(p, 8)), (target, cmd));
                    assert_eq!((p.len(), le32(p, 16), le32(p, 20)), (26, 2, 0));
                    assert_eq!(&p[24..], &[u8::from(!self.scheduled), 0]);
                    let attached = self.objects.values().any(|&entry| entry == (self.channel, 0xcab5));
                    if !self.scheduled {
                        assert_eq!(attached, grouped);
                        assert_eq!(self.doorbells, 0);
                        self.enables += 1;
                        if self.reject == Reject::BothSchedules || self.reject == Reject::DirectSchedule && !grouped {
                            p[12..16].copy_from_slice(&0x23u32.to_le_bytes());
                            return 0;
                        }
                        self.scheduled = true;
                        if matches!(self.reject, Reject::MalformedSchedule | Reject::MalformedGroupSchedule) {
                            // RM accepted the schedule. A lost acknowledgement must still arm disable.
                            p[16..20].copy_from_slice(&4u32.to_le_bytes());
                        }
                        write(tx, self.userd, &READBACK_WORD.to_le_bytes());
                        for va in [self.ring, SYS_VAS[4]] {
                            let phys = self.translate(tx, va, true);
                            assert_eq!(read64(tx, phys), 0);
                            tx.synced.lock().unwrap().remove(&phys);
                        }
                    } else {
                        self.disables += 1;
                        assert_eq!(self.disables, 1);
                        if self.reject.missing_fence() {
                            assert_eq!(tx.monotonic_ns() - self.first_ring_ns, 2_000_000_000);
                        }
                        if self.reject.rejects_disable() { return 0x25; }
                        self.scheduled = false;
                    }
                }
                0x20800179 => {
                    assert_eq!(self.fifo_pages, 2);
                    self.runlist_queries += 1;
                    assert_eq!((self.runlist_queries, self.invalidate_writes), (1, 3));
                    assert!(self.bound && self.vram.is_empty() && self.dma_at_query.is_none());
                    assert_eq!(self.objects[&le32(p, 4)], (self.objects[&self.vaspace].0, 0x2080));
                    assert_eq!((p.len(), le32(p, 16)), (24 + 1008, 1008));
                    assert_eq!(le32(p, 24), self.copy_engine());
                    assert!(p[28..].iter().all(|&b| b == 0));
                    if self.reject == Reject::Runlist { return 0x25; }
                    p[24 + 336..24 + 340].copy_from_slice(&RUNLIST.to_le_bytes());
                    let id = self.runlist_id() + u32::from(self.reject == Reject::RunlistMismatch);
                    p[24 + 672..24 + 676].copy_from_slice(&id.to_le_bytes());
                }
                cmd => panic!("unexpected RM control {cmd:#x}"),
            },
            10 => {
                let (parent, handle) = (le32(p, 4), le32(p, 8));
                assert!(!self.scheduled);
                assert!(!self.objects.values().any(|&(p, _)| p == handle));
                if self.objects[&handle].1 == 0x9067 {
                    assert!(!self.objects.values().any(|&(_, class)| class == 0xca6f));
                }
                if handle == self.vaspace { assert!(!self.bound); }
                if self.objects[&handle].1 == 0xca6f && self.reject.retries_grouped() && self.group == 0 {
                    assert_eq!(self.doorbells, 0);
                    assert!(self.bound && !self.scheduled);
                    assert_eq!(tx.dma.live_dma_allocs(), self.dma_at_query.unwrap() + 1);
                    self.engine_bound = false;
                }
                assert_eq!(self.objects.remove(&handle).unwrap().0, parent);
            }
            47 => {
                assert_eq!(&*p, &[0; 8]);
                assert_eq!(self.scheduled, self.reject.rejects_disable());
                if let Some(before) = self.dma_at_query {
                    // The guard owns the complete backing even after RM FREE or a failed submission.
                    assert_eq!(tx.dma.live_dma_allocs(), before + u32::from(self.methods != 0));
                    if self.methods != 0 {
                        read64(tx, self.methods + METHOD_DMA_BYTES as u64 - 8);
                    }
                }
                assert_eq!(self.bound, self.reject == Reject::Unset || self.reject.rejects_disable());
                if self.reject == Reject::Unset {
                    assert_eq!(self.objects[&self.vaspace].1, 0x90f1);
                    assert_eq!(self.translate(tx, VRAM_VAS[0], false), 0x0200_0000);
                } else if self.reject.rejects_disable() {
                    // Keep the entire channel and its mappings pinned for cooperative unload.
                    assert!(self.objects.values().any(|&entry| entry == (self.channel, 0xcab5)));
                    assert_eq!(self.objects.values().filter(|&&(_, c)| matches!(c, 0x81 | 0x82)).count(), 8);
                    assert_eq!(read64(tx, self.pgd) & 0xfff, 0x0c);
                    for &(base, len) in self.sys.values() {
                        read64(tx, base + len - 8);
                    }
                } else {
                    assert!(self.objects.is_empty());
                }
                self.unloaded = true;
            }
            _ => panic!("unexpected RPC {function}"),
        }
        0
    }

    // The persistent runtime needs GR0, COPY4, NVENC0 and one armed head.
    // Use the engine type as its runlist ID so a doorbell selects the channel.
    fn runtime_rpc(&mut self, function: u32, p: &mut [u8]) {
        use crate::disp_gb202 as disp;
        use crate::gsp_rpc::gb202::wire;
        match function {
            4 | 103 => {
                if function == 103 && le32(p, 12) == BLACKWELL_CHANNEL_GPFIFO_B {
                    let ch = &p[32..];
                    let ring = le64(ch, 8);
                    if ring != 0 { self.channels.insert(le32(ch, 128), (ring, le64(ch, 0xa8))); }
                }
                assert!(self.objects.insert(le32(p, 8), (le32(p, 4), le32(p, 12))).is_none());
            }
            10 => assert_eq!(self.objects.remove(&le32(p, 8)).unwrap().0, le32(p, 4)),
            76 => {
                let cmd = le32(p, 8);
                let data = &mut p[24..];
                match cmd {
                    NV2080_CTRL_CMD_GPU_GET_FERMI_GPC_INFO => data[0] = 1,
                    NV2080_CTRL_CMD_GPU_GET_FERMI_TPC_INFO => data[4] = 1,
                    NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO => data[1] = 16,
                    NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 => {
                        for (dst, engine) in data.chunks_exact_mut(4).zip([3u32, 1, 13, 0x1b]) {
                            dst.copy_from_slice(&engine.to_le_bytes());
                        }
                    }
                    0x2080_1112 => {
                        data[4] = 3;
                        for (entry, (engine, id)) in data[12..].chunks_exact_mut(100).zip([(1, 1), (13, 13), (0x25, 0x1b)]) {
                            entry[0] = id;
                            entry[8] = engine;
                            entry[12] = id;
                        }
                    }
                    0x2080_0179 => data[672] = data[0],
                    NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE => data.copy_from_slice(&METHOD_BYTES.to_le_bytes()),
                    NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO => {
                        data[0] = 1;
                        data[4] = 0x1b;
                        data[13] = 0x80;
                    }
                    NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY if !self.bound => {
                        self.pgd = le64(data, 0);
                        self.vaspace = le32(data, 16);
                        self.bound = true;
                    }
                    NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY if le32(data, 0) == self.vaspace => self.bound = false,
                    disp::GET_STATIC_INFO => data[4] = 1,
                    disp::GET_NUM_HEADS => data[8] = 1,
                    disp::GET_ACTIVE => data[12] = 1,
                    0x0073_028b => data[12] = 2,
                    NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY | NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY
                    | NV2080_CTRL_CMD_GPU_PROMOTE_CTX | NVA06F_CTRL_CMD_BIND | NVA06F_CTRL_CMD_GPFIFO_SCHEDULE
                    | disp::WRITE_INST_MEM | wire::PERF_BOOST | wire::PERF_NOTIFY_VIDEOEVENT
                    | wire::PERF_GET_POWERSTATE | wire::PERF_GET_CURRENT_PSTATE => {}
                    _ => panic!("unexpected runtime control {cmd:#x}"),
                }
            }
            _ => panic!("unexpected runtime RPC {function}"),
        }
    }

    // Follow the submitted GPFIFO entry and the published VER3 PTEs. Execute
    // linear CE transfers and signal the tail semaphore on every engine.
    fn runtime_submit(&mut self, tx: &Channel, token: u32) {
        let engine = (token >> 16) & 0x3fff;
        let (ring, userd) = self.channels[&engine];
        let put = read64(tx, userd + 0x88) >> 32;
        let entry = read64(tx, self.translate(tx, ring + ((put + 127) % 128) * 8, true));
        let (push, words) = crate::pushbuf::decode_gpfifo_entry(entry);
        let pa = self.translate(tx, push, true);
        if engine == 13 && words == 15 && read64(tx, pa) as u32 == 0x2004_8100 {
            let src = read64(tx, pa + 4).rotate_left(32);
            let dst = read64(tx, pa + 12).rotate_left(32);
            let bytes = read64(tx, pa + 24) as u32 as usize;
            self.copies.push((src, dst, bytes));
            let upload = src < 0x4000_0000;
            let (sys, vram) = if upload { (src, dst) } else { (dst, src) };
            for off in (0..bytes).step_by(PAGE) {
                let host = self.translate(tx, sys + off as u64, true);
                let gpu = self.translate(tx, vram + off as u64, false);
                let n = (bytes - off).min(PAGE);
                if upload {
                    let page = self.vram.entry(gpu).or_insert_with(|| vec![0; PAGE]);
                    assert!(tx.dma.sys_read(host, &mut page[..n]));
                } else {
                    write(tx, host, &self.vram[&gpu][..n]);
                }
            }
        }
        let tail = pa + u64::from(words - 6) * 4;
        assert_eq!(read64(tx, tail) as u32, 0x2005_0017);
        let sem = self.translate(tx, read64(tx, tail + 4), true);
        write(tx, sem, &read64(tx, tail + 12).to_le_bytes());
    }

    fn submit(&mut self, tx: &Channel, token: u32) {
        assert!(self.bound && self.engine_bound);
        assert!(self.scheduled);
        assert_eq!((self.runlist_queries, self.doorbells), (1, 0));
        assert_eq!(READBACK.take(), Some((self.userd, READBACK_WORD, 1)));
        assert_eq!(token, 0x4000_0001 | (self.runlist_id() << 16));
        self.first_ring_ns = tx.monotonic_ns();
        self.doorbells += 1;
        assert_eq!((self.sys.len(), self.vram.len()), (6, 2));
        assert_eq!(read64(tx, self.translate(tx, SYS_VAS[2], true)), 0);
        for class in [0x90f1, 0xc761, 0xca6f, 0xcab5] {
            assert!(self.objects.values().any(|&(_, c)| c == class));
        }
        for class in [0xa06c, 0x9067] {
            assert_eq!(self.objects.values().any(|&(_, c)| c == class), self.group != 0);
        }
        let mut entry = [0; 8];
        assert!(tx.dma.sys_read(self.userd + 0x88, &mut entry));
        assert_eq!((le32(&entry, 0), le32(&entry, 4)), (0, 1));
        let ring = self.translate(tx, self.ring, true);
        assert_eq!(tx.synced.lock().unwrap().remove(&ring), Some(PAGE));
        let push = self.translate(tx, SYS_VAS[4], true);
        assert_eq!(tx.synced.lock().unwrap().remove(&push), Some(PAGE));
        assert!(tx.dma.sys_read(ring, &mut entry));
        let address = le64(&entry, 0) & ((1 << 40) - 1);
        assert_eq!(address, SYS_VAS[4]);
        assert_eq!(le64(&entry, 0) >> 40, 41 << 2);
        let mut pb = [0; 41 * 4];
        assert!(tx.dma.sys_read(self.translate(tx, address, true), &mut pb));
        let word = |i: usize| le32(&pb, i * 4);
        assert_eq!((word(0), word(1)), (0x2001_8000, 0xcab5));
        if self.reject == Reject::PartialFence {
            write(tx, self.translate(tx, SYS_VAS[2], true), &0xcafe_1d01u32.to_le_bytes());
        }
        let path = [SYS_VAS[0], VRAM_VAS[0], VRAM_VAS[1], SYS_VAS[1]];
        for (i, pair) in [2, 13, 24].into_iter().zip(path.windows(2)) {
            assert_eq!(word(i), 0x2008_8100);
            let src = (u64::from(word(i + 1)) << 32) | u64::from(word(i + 2));
            let dst = (u64::from(word(i + 3)) << 32) | u64::from(word(i + 4));
            assert_eq!([word(i + 5), word(i + 6), word(i + 7), word(i + 8)], [65536, 65536, 65536, 1]);
            assert_eq!((word(i + 9), word(i + 10)), (0x2001_80c0, 0x186));
            assert_eq!(pair, &[src, dst]);
            let mut page = [0; PAGE];
            for offset in (0..BYTES).step_by(PAGE) {
                let src_phys = self.translate(tx, src + offset as u64, i == 2);
                let dst_phys = self.translate(tx, dst + offset as u64, i == 24);
                if i == 2 {
                    assert!(tx.dma.sys_read(src_phys, &mut page));
                } else {
                    let buffer = &self.vram[&(src_phys - offset as u64)];
                    page.copy_from_slice(&buffer[offset..offset + PAGE]);
                }
                if i == 24 {
                    if self.reject == Reject::Corrupt && offset + PAGE == BYTES {
                        page[PAGE - 1] ^= 0xff;
                    }
                    write(tx, dst_phys, &page);
                } else {
                    let buffer = self.vram.get_mut(&(dst_phys - offset as u64)).unwrap();
                    buffer[offset..offset + PAGE].copy_from_slice(&page);
                }
            }
        }
        assert_eq!((word(35), word(40)), (0x2005_0017, 0x0110_0001));
        assert_eq!(le64(&pb, 36 * 4), SYS_VAS[2]);
        assert_eq!(le64(&pb, 38 * 4), 0xdead_beef_cafe_1d01);
        if self.reject == Reject::Guard {
            write(tx, self.translate(tx, SYS_VAS[1], true) + BYTES as u64, &[0]);
        }
        // USERD +0x88 is ignored by this channel. Only the WFI release
        // signals completion, even after the full copy reaches host memory.
        if !self.reject.missing_fence() {
            write(tx, self.translate(tx, SYS_VAS[2], true), &pb[38 * 4..40 * 4]);
        }
    }
}

fn on_write(tx: &Channel, reg: u32, value: u32, shared: u64) {
    assert!(!(RUNLIST..CHRAM + 0x10000).contains(&reg));
    if matches!(reg, 0xb830a0 | 0xb830a4 | 0xb830b0) {
        let mut peer = tx.peer.lock().unwrap();
        assert!(peer.bound && peer.reject != Reject::TlbDenied);
        if peer.runtime { return }
        let expected = [
            (0xb830a0, ((peer.pgd >> 8) as u32) | 0x2),
            (0xb830a4, (peer.pgd >> 40) as u32),
            (0xb830b0, 0x8000_0003),
        ];
        assert_eq!((reg, value), expected[peer.invalidate_writes]);
        peer.invalidate_writes += 1;
        return;
    }
    if !matches!(reg, 0xbb0090 | NV_FSP_QUEUE_HEAD0 | NV_PGSP_QUEUE_HEAD0) { return; }
    assert_eq!(tx.pci_cfg_read32(PCI_COMMAND).unwrap() & 0xffff, 0x407);
    let mut peer = tx.peer.lock().unwrap();
    assert!(!peer.unloaded);
    // An unsolicited fault consumes a status slot without consuming a command.
    let fault = reg == 0xbb0090;
    if fault {
        if peer.runtime { return peer.runtime_submit(tx, value); }
        peer.submit(tx, value);
        if !matches!(peer.reject, Reject::Rc | Reject::RcWithFence | Reject::Mmu) { return; }
    } else {
        assert_eq!(value, 0);
    }
    let sequence = peer.sequence;
    let (cmd, status) = (shared + 4096, shared + 0x41000);
    let mut header = [0; 32];
    assert!(tx.dma.sys_read(cmd, &mut header));
    let next = le32(&header, 16);
    assert_eq!(next, (sequence + 2 - u32::from(fault)) % 63);
    let mut page = [0; PAGE];
    let (function, length, result) = if fault {
        (if peer.reject == Reject::Mmu { 0x1005 } else { 0x1004 }, 32, 0)
    } else if reg == NV_FSP_QUEUE_HEAD0 {
        assert_eq!(sequence, 0);
        (0x1001, 32, 0)
    } else {
        let slot = (next + 62) % 63;
        assert!(tx.dma.sys_read(cmd + u64::from(slot + 1) * 4096, &mut page));
        assert_eq!((le32(&page, 36), le32(&page, 72), le32(&page, 76)), (sequence + 1, sequence, 0));
        let (function, length) = (le32(&page, 60), le32(&page, 56));
        let extent = 48 + length as usize;
        assert_eq!(element_checksum(&page[..extent]), 0);
        let body = &mut page[80..extent];
        let result = peer.rpc(tx, function, body);
        if peer.reject == Reject::LostSchedule && function == 76 && le32(body, 8) == 0xa06f0103 && body[24] == 1 {
            // Consume enable without posting its status. The next command must disable.
            peer.sequence += 1;
            write(tx, status + 32, &next.to_le_bytes());
            return;
        }
        // ALLOC_MEMORY returns only the RPC header. Leave the old client
        // handle and PFN list in the slot beyond that header on both outcomes.
        let reply_length = if function == 4 {
            assert_ne!(le32(body, 0), 0);
            32
        } else if function == 76 && peer.reject == Reject::ShortMethodSize && le32(body, 8) == 0x20802a08 {
            body[16..20].copy_from_slice(&3u32.to_le_bytes());
            length - 1
        } else if function == 103 && peer.reject == Reject::ShortChannel && le32(body, 12) == 0xca6f {
            // RM accepted the handle, but the V570 parameter block is short.
            body[20..24].copy_from_slice(&367u32.to_le_bytes());
            length - 1
        } else {
            length
        };
        (function, reply_length, result)
    };
    page[..80].fill(0);
    for (off, word) in [(36, peer.status_sequence), (40, 1), (48, 0x03000000), (52, 0x43505256),
        (56, length), (60, function), (64, result), (72, sequence)]
    {
        page[off..off + 4].copy_from_slice(&word.to_le_bytes());
    }
    let checksum = element_checksum(&page[..48 + length as usize]);
    page[32..36].copy_from_slice(&checksum.to_le_bytes());
    write(tx, status + u64::from(peer.status_sequence % 63 + 1) * 4096, &page);
    if !fault { peer.sequence += 1; }
    peer.status_sequence += 1;
    header[16..20].copy_from_slice(&(peer.status_sequence % 63).to_le_bytes());
    write(tx, status, &header);
    write(tx, status + 32, &next.to_le_bytes());
}

fn copy_peer(reject: Reject) -> Channel {
    let mut tx = tests::trial_peer();
    tx.on_write = Some(on_write);
    tx.peer.lock().unwrap().reject = reject;
    tx.samples(NV_USABLE_FB_SIZE_IN_MB, [32_607]);
    tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_LEGACY, [0xbadf_5040]);
    tx.samples(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE_GB, [32_607 << 4]);
    tx.samples(NV_PFB_PRI_MMU_WPR1_ADDR_LO, [0xffff_fff0, 0x07e7_4000]);
    tx.samples(NV_PFB_PRI_MMU_WPR1_ADDR_HI, [0, 0x07e7_6c00]);
    tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_LO, [0xffff_fff0, 0x07e7_e200, 0x7fff_fe00]);
    tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_HI, [0, 0x07f4_9000, 0]);
    if reject == Reject::WprOverlap {
        tx.samples(NV_PFB_PRI_MMU_WPR2_ADDR_LO, [0xffff_fff0, 0x0004_0000, 0x7fff_fe00]);
    }
    if reject == Reject::StalledTimer {
        tx.samples(0xbb0080, [1]);
    } else {
        tx.samples(0xbb0080, [1, 2, 3, 4, 5, 6, 7, 8]);
    }
    tx.samples(0xbb0084, [0]);
    tx.samples(0xb830a0, [0]);
    tx.samples(0xb830a4, [if reject == Reject::TlbDenied { 0xbadf_5040 } else { 0 }]);
    tx.samples(0xb830b0, [0, 0x8000_0001, 1]);
    tx.samples(0x0010_40d8, [if matches!(reject, Reject::MaskedGrce | Reject::MaskedUnpaired) { 0xbadf_5040 } else { 0xf }]);
    tx
}

fn runtime_staging(cfg: NvConfig) -> Result<(), NvError> {
    use crate::disp_gb202::{nvca7d, HeadMirrorSnapshot};
    use crate::gpu_exec::{exec::GpuContext, NvGpuContext};
    use crate::{DeviceBackend, GpuPtr, NvDevice};
    use std::sync::{Arc, Mutex};
    const CHUNK: usize = 4 << 20;
    let (rm, fmc, loader) = tests::release_containers();
    let bundle = GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &loader };
    let tx = copy_peer(Reject::None);
    tx.peer.lock().unwrap().runtime = true;
    tx.samples(NV_PMC_BOOT_42, [MOCK_GB202_BOOT42]);
    tx.samples(0x0064_0000, [0]);
    tx.samples(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_CONTROL, [15]);
    HeadMirrorSnapshot::read(0, 0, |reg| { tx.samples(reg, [0]); Ok(0) })?;
    tx.samples(nvca7d::ARMED_BASE + nvca7d::HEAD_SET_VIEWPORT_SIZE_IN, [1920 | (1080 << 16)]);

    let mut dev = NvDevice::probe_and_boot_gb202(&tx, bundle, cfg)?;
    assert_eq!(dev.info().nvenc_class, Some(NV_CFB7_VIDEO_ENCODER));
    let DeviceBackend::Gb202(rt) = &dev.backend else { panic!("expected GB202 runtime") };
    let base = rt.ce_staging.va;
    assert_eq!(rt.ce_staging.buf.len, cfg.staging_bytes);
    {
        let peer = tx.peer.lock().unwrap();
        for offset in (CHUNK..cfg.staging_bytes).step_by(CHUNK) {
            let va = base + offset as u64;
            assert_ne!(peer.translate(&tx, va - 1, true) + 1, peer.translate(&tx, va, true));
        }
        peer.translate(&tx, base + cfg.staging_bytes as u64 - 1, true);
    }

    // Each upload crosses a DMA boundary. The third reuses slot zero, then a
    // readback of slot one's destination overwrites it with different bytes.
    let bytes = CHUNK + 17;
    let stride = bytes.next_multiple_of(PAGE) as u64;
    let dst = dev.alloc_vram(2 * stride, PAGE as u64)?;
    let mut data = vec![0; bytes];
    for (slot, marker) in [(0, 17u8), (1, 49), (0, 88)] {
        data[..CHUNK].fill(marker);
        data[CHUNK..].fill(!marker);
        let va = dst.0 + slot * stride;
        let fence = dev.upload_vram_pipelined(GpuPtr(va), &data)?;
        assert_eq!(dev.completed_fence(), fence);
        let src = base + slot * (cfg.staging_bytes / 2) as u64;
        assert_eq!(tx.peer.lock().unwrap().copies.last(), Some(&(src, va, bytes)));
    }
    dev.dma_d2h(&mut data, GpuPtr(dst.0 + stride))?;
    assert!(data[..CHUNK].iter().all(|&b| b == 49));
    assert_eq!(data[CHUNK..], [!49u8; 17]);
    dev.free_vram(dst)?;
    assert!(matches!(dev.alloc_pinned((8 << 20) + 1, 0), Err(NvError::DmaOutOfMemory)));

    // Opening a compute domain allocates another full private staging window.
    let dev = Arc::new(Mutex::new(dev));
    let ctx = NvGpuContext::new(dev.clone(), PAGE as u64).unwrap();
    let report = Box::new(ctx).destroy();
    assert_eq!(report.reclaimed_bytes, (cfg.staging_bytes + PAGE) as u64);
    assert_eq!(report.quarantined_bytes, 0);
    Arc::into_inner(dev).unwrap().into_inner().unwrap().shutdown()?;
    assert_eq!(tx.max_dma_request.load(Ordering::Relaxed), CHUNK);
    assert!(tx.peer.lock().unwrap().unloaded);
    assert_eq!(tx.dma.live_dma_allocs(), 0);
    Ok(())
}

#[test]
fn gb202_dma_max_order_bare_metal() -> Result<(), NvError> { runtime_staging(NvConfig::bare_metal()) }

#[test]
fn gb202_dma_max_order_bare_metal_llm() -> Result<(), NvError> { runtime_staging(NvConfig::bare_metal_llm()) }

fn trial(reject: Reject) {
    thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
    let (rm, fmc, loader) = tests::release_containers();
    let bundle = GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &loader };
    let tx = copy_peer(reject);
    READBACK.set(None);
    let cfg = NvConfig { log_sink: Some(|s| LOG.with(|log| log.borrow_mut().push(s.to_owned()))), ..NvConfig::bare_metal() };
    let result = run_gb202_m1d_trial(&tx, bundle, cfg);
    let log = LOG.with(|log| log.take().join("\n"));
    let peer = tx.peer.lock().unwrap();
    assert!(peer.unloaded, "{result:?}\n{log}");
    let doorbells = match reject {
        Reject::None | Reject::CachedSysmem | Reject::ExplicitBounds | Reject::MaskedGrce | Reject::LastRunlist
        | Reject::DirectAlloc | Reject::DirectBind | Reject::DirectSchedule | Reject::GroupNoFence
        | Reject::Corrupt | Reject::Guard | Reject::NoFence | Reject::PartialFence | Reject::Rc | Reject::RcWithFence | Reject::Mmu
        | Reject::Disable | Reject::DisableAfterTimeout | Reject::Unset => 1,
        _ => 0,
    };
    assert_eq!(peer.doorbells, doorbells, "{result:?}\n{log}");
    assert_eq!(READBACK.take(), None, "readback without a doorbell");
    let rings: Vec<_> = tx.writes.lock().unwrap().iter().copied()
        .filter(|&(reg, _)| (0x00bb_0000..0x00bc_0000).contains(&reg)).collect();
    let token = match reject {
        Reject::MaskedGrce => 0x4000_0001,
        Reject::LastRunlist => 0x7fff_0001,
        _ => 0x4042_0001,
    };
    assert_eq!(rings, vec![(0x00bb_0090, token); doorbells]);
    assert_eq!(log.matches("[nv-m1d] doorbell rung").count(), doorbells, "{log}");
    assert_eq!(peer.runlist_queries, usize::from(peer.invalidate_writes == 3 && !matches!(reject, Reject::LoneGrce | Reject::MaskedUnpaired)), "{log}");
    if doorbells == 1 {
        assert!(log.contains(&format!("runlist_id={:#06x} hw_chid=1 token={token:#010x}", peer.runlist_id())), "{log}");
        if result.is_ok() {
            assert!(log.contains(&format!("[nv-m1d] fence ok hw_chid=1 token={token:#010x}")), "{log}");
            assert!(log.contains("semaphore=0xdeadbeefcafe1d01"), "{log}");
        }
    }
    if peer.channel_attempts != 0 {
        let grouped = reject.retries_grouped();
        let attempts = 1 + usize::from(grouped);
        assert_eq!(peer.channel_attempts, attempts, "{log}");
        let paths: Vec<_> = log.lines().filter_map(|line| line.strip_prefix("[nv-m1d] alloc_ch path="))
            .filter_map(|line| line.split_whitespace().next()).collect();
        assert_eq!(paths, &CHANNEL_PATHS[..attempts], "{log}");
        assert_eq!(log.matches("flags=0x00200100 internalFlags=0x14").count(), attempts);
        assert_eq!(log.matches("[nv-m1d] mthdbuf_size=0x43f1").count(), 1, "{log}");
        assert_eq!(log.matches("[nv-m1d] alloc_tsg ok").count(), usize::from(grouped), "{log}");
        assert_eq!(log.matches("[nv-m1d] alloc_ctxshare ok").count(), usize::from(grouped), "{log}");
        let direct = !matches!(reject, Reject::ShortChannel | Reject::DirectAlloc | Reject::BothChannels
            | Reject::GroupNoFence | Reject::MalformedGroupSchedule);
        assert_eq!(log.contains("channel ok cid=7 path=grouped"), grouped && reject != Reject::BothChannels, "{log}");
        assert_eq!(log.contains("channel ok cid=3 path=direct"), direct, "{log}");
        let binds = match reject {
            Reject::ShortChannel | Reject::BothChannels | Reject::BothBinds => 0,
            Reject::DirectSchedule | Reject::BothSchedules => 2,
            _ => 1,
        };
        assert_eq!(log.matches(&format!("bind ok engine={:#x} ", peer.copy_engine())).count(), binds, "{log}");
        assert_eq!(peer.enables, binds);
        let accepted = binds > 0 && reject != Reject::BothSchedules;
        let acknowledged = accepted && !matches!(reject, Reject::LostSchedule | Reject::MalformedSchedule | Reject::MalformedGroupSchedule);
        let target = if grouped { "target=0xe cmd=0xa06c0101" } else { "target=0x10 cmd=0xa06f0103" };
        assert_eq!(log.contains(&format!("schedule ok {target} bytes=2")), acknowledged, "{log}");
        assert_eq!(peer.disables, usize::from(accepted));
        assert_eq!(log.contains(&format!("disable ok {target}")), accepted && !reject.rejects_disable(), "{log}");
    }
    if reject.missing_fence() {
        let low = if reject == Reject::PartialFence { "sem_lo=0xcafe1d01" } else { "sem_lo=0x00000000" };
        for marker in [low, "sem_hi=0x00000000", "TIME_0/1=", "delta=0x0000000000000001",
            "USERD +0x88=0x00000000 +0x8c=0x00000001", "GP_ENTRY=", "PB_DMA=", "bytes=164",
            "PB_DMA+0x000 [00, 80, 01, 20", "PB_DMA+0x0a0 [01, 00, 10, 01]"]
        {
            assert!(log.contains(marker), "missing {marker}\n{log}");
        }
    }
    assert!(peer.retry.is_none());
    assert_eq!(peer.vram_rejected, matches!(reject, Reject::FirstVram | Reject::SecondVram));
    assert_eq!(*tx.pci_writes.lock().unwrap(), [(PCI_COMMAND, 0x407), (PCI_COMMAND, 3)]);
    assert_eq!(tx.dma.live_dma_allocs(), 0);
    assert!(log.contains("HALTED") && log.contains("WPR2 LO=0x7ffffe00 HI=0x00000000"));
    let unbound = !matches!(reject, Reject::Root | Reject::WprOverlap | Reject::BothPdb | Reject::DefaultVaAlloc
        | Reject::Unset | Reject::Disable | Reject::DisableAfterTimeout);
    assert_eq!(log.matches("[nv-m1d] unset_pdb ok").count(), usize::from(unbound), "{log}");
    match reject {
        Reject::None => {
            assert_eq!(result.unwrap().anchor_f, 1224);
            assert_eq!(peer.set_attempts, 1);
            assert!(log.contains("vaspace ok flags=0x8 base=0x200000 size=0x10000000000"), "{log}");
            assert!(log.contains("flags=0x1 bytes=32"), "{log}");
            assert_eq!(log.matches("[nv-m1d] alloc_vram ok").count(), 2, "{log}");
            assert_eq!(log.matches("class=0x0082 flags=0x40000210").count(), 2, "{log}");
            assert_eq!(log.matches("class=0x0081 flags=0x40001010").count(), 6, "{log}");
            let mut remaining = log.as_str();
            for step in ["alloc_root ok class=0x0000", "alloc_dev ok", "alloc_subdev ok",
                "alloc_vaspace ok", "set_pdb ok", "tlb_flush ok", "get_engines copy=0x10 runlist_id=0x0042 grce_mask=0x0000000f",
                "VRAM A=0x02000000 B=0x02100000", "alloc_sysmem ok", "alloc_usermode ok",
                "mthdbuf_size=0x43f1", "channel ok cid=3 path=direct", "bind ok engine=0x10",
                "schedule ok target=0x10 cmd=0xa06f0103 bytes=2", "alloc_ce ok", "usermode time=",
                "doorbell rung", "fence ok", "65536/65536 matched, host guards intact",
                "disable ok target=0x10 cmd=0xa06f0103", "unset_pdb ok", "teardown ok"]
            {
                remaining = remaining.split_once(&format!("[nv-m1d] {step}"))
                    .unwrap_or_else(|| panic!("missing or out of order: {step}\n{log}")).1;
            }
        }
        Reject::Root => {
            assert!(result.is_err());
            assert!(log.contains("alloc_root rpc_status=0x00000001 inner_status=0x00000000"), "{log}");
        }
        Reject::ExplicitBounds | Reject::BothPdb => {
            assert_eq!(peer.set_attempts, 2);
            assert!(log.contains("set_pdb rpc_status=0x00000000 inner_status=0x0000001f"), "{log}");
            assert!(log.contains("vaspace ok flags=0x8 base=0x0 size=0x0"), "{log}");
            if reject == Reject::ExplicitBounds {
                assert!(result.is_ok() && log.contains("65536/65536 matched, host guards intact"), "{log}");
            } else {
                assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x23 }));
                assert!(log.contains("set_pdb rpc_status=0x00000000 inner_status=0x00000023"), "{log}");
                assert!(peer.invalidate_writes == 0 && peer.vram.is_empty(), "{log}");
            }
        }
        Reject::DefaultVaAlloc => {
            assert_eq!(result, Err(NvError::GspRpc { function: 103, status: 0x25 }));
            assert_eq!((peer.set_attempts, peer.invalidate_writes), (1, 0));
            assert!(log.contains("alloc_vaspace rpc_status=0x00000025"), "{log}");
        }
        Reject::MalformedSetReply => {
            assert_eq!(result, Err(NvError::FirmwareBad("unexpected R570 RM parameter extent")));
            assert_eq!((peer.set_attempts, peer.invalidate_writes), (1, 0));
        }
        Reject::Unset => {
            assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x23 }));
            assert!(log.contains("unset_pdb rpc_status=0x00000000 inner_status=0x00000023"), "{log}");
        }
        Reject::TlbDenied => {
            assert!(result.is_err() && log.contains("set_pdb ok") && !log.contains("tlb_flush ok"), "{log}");
            assert!(peer.invalidate_writes == 0 && peer.vram.is_empty());
        }
        Reject::MethodQuery | Reject::ShortMethodSize | Reject::MethodZero | Reject::MethodTooLarge => {
            assert!(peer.dma_at_query.is_some());
            assert_eq!((peer.methods, peer.channel_attempts), (0, 0));
            if reject == Reject::MethodQuery {
                assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x1f }));
            } else if reject == Reject::ShortMethodSize {
                assert_eq!(result, Err(NvError::FirmwareBad("invalid GB202 method size reply")));
            } else {
                let expected = if reject == Reject::MethodZero { "0x0" } else { "0x1000001" };
                assert!(log.contains(&format!("mthdbuf_size={expected}")), "{log}");
                assert_eq!(result, Err(NvError::FirmwareBad("invalid GB202 fault method buffer size")));
            }
        }
        Reject::ShortChannel => {
            assert_eq!(peer.channel_attempts, 1);
            assert_eq!(result, Err(NvError::FirmwareBad("GB202 invalid V570 channel reply")));
            assert!(!log.contains("channel ok") && !log.contains("schedule ok"));
        }
        Reject::BothChannels => {
            assert_eq!(result, Err(NvError::GspRpc { function: 103, status: 0x1f }));
            assert!(log.contains("alloc_ch rpc_status=0x0000001f"), "{log}");
        }
        Reject::DirectAlloc | Reject::DirectBind | Reject::DirectSchedule => {
            let status = if reject == Reject::DirectAlloc {
                "alloc_ch rpc_status=0x00000000 inner_status=0x0000001f"
            } else if reject == Reject::DirectBind {
                "bind rpc_status=0x00000000 inner_status=0x0000001f rpc=76 bytes=28"
            } else {
                "schedule rpc_status=0x00000000 inner_status=0x00000023 rpc=76 bytes=26"
            };
            assert!(log.contains(status), "{log}");
            assert!(result.is_ok() && log.contains("65536/65536 matched, host guards intact"), "{log}");
        }
        Reject::FirstVram | Reject::SecondVram => {
            assert_eq!(result, Err(NvError::GspRpc { function: 4, status: 0x1f }));
            assert_eq!(log.matches("[nv-m1d] alloc_vram ok").count(), usize::from(reject == Reject::SecondVram), "{log}");
            assert!(log.contains("alloc_vram rpc_status=0x0000001f inner_status=unavailable rpc=4 bytes=0"), "{log}");
            assert!(peer.sys.is_empty());
        }
        Reject::CachedSysmem | Reject::BothSysmem => {
            assert_eq!(log.matches("alloc_sysmem rpc_status=0x00000024").count(), 1, "{log}");
            assert!(log.contains("alloc_sysmem_uncached"), "{log}");
            if reject == Reject::CachedSysmem {
                assert_eq!(log.matches("class=0x0081 flags=0x40000010").count(), 1, "{log}");
                assert_eq!(log.matches("class=0x0081 flags=0x40001010").count(), 5, "{log}");
                assert!(result.is_ok() && log.contains("65536/65536 matched, host guards intact"), "{log}");
            } else {
                assert_eq!(result, Err(NvError::GspRpc { function: 4, status: 0x25 }));
                assert!(log.contains("alloc_sysmem_uncached rpc_status=0x00000025"), "{log}");
            }
        }
        Reject::BothBinds => {
            assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x1f }));
            assert!(!peer.engine_bound);
            assert!(log.contains("bind rpc_status=0x00000000 inner_status=0x0000001f rpc=76 bytes=28"), "{log}");
        }
        Reject::BothSchedules => {
            assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x23 }));
            assert_eq!(log.matches("schedule rpc_status=0x00000000 inner_status=0x00000023 rpc=76 bytes=26").count(), 2);
        }
        Reject::LostSchedule => {
            assert_eq!(result, Err(NvError::GspTimeout("an RPC reply")));
            assert_eq!((peer.channel_attempts, peer.disables), (1, 1));
        }
        Reject::MalformedSchedule | Reject::MalformedGroupSchedule => {
            assert_eq!(result, Err(NvError::FirmwareBad("unexpected R570 RM parameter extent")));
            assert_eq!(peer.disables, 1);
        }
        Reject::Attach => {
            assert_eq!(result, Err(NvError::GspRpc { function: 103, status: 0x25 }));
            assert_eq!(peer.channel_attempts, 1);
        }
        Reject::Disable => {
            assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x25 }));
            assert!(log.contains("RM teardown failed") && !log.contains("teardown ok"));
        }
        Reject::MaskedGrce => {
            assert!(result.is_ok() && log.contains("65536/65536 matched, host guards intact"), "{log}");
            assert!(log.contains("get_engines copy=0x9 runlist_id=0x0000 grce_mask=0xbadf5040"));
        }
        Reject::LastRunlist => {
            assert!(result.is_ok() && log.contains("65536/65536 matched, host guards intact"), "{log}");
            assert!(log.contains("runlist_id=0x3fff hw_chid=1 token=0x7fff0001"));
        }
        Reject::Runlist => {
            assert_eq!(result, Err(NvError::GspRpc { function: 76, status: 0x25 }));
            assert!(log.contains("rpc_status=0x00000025"), "{log}");
            assert!(peer.vram.is_empty() && peer.dma_at_query.is_none());
        }
        Reject::RunlistMismatch | Reject::LoneGrce | Reject::MaskedUnpaired => {
            let reason = if reject == Reject::RunlistMismatch { "R570 FIFO runlist mismatch" } else { "no usable R570 async copy engine" };
            assert_eq!(result, Err(NvError::FirmwareBad(reason)));
            assert!(peer.vram.is_empty() && peer.dma_at_query.is_none());
        }
        Reject::Corrupt => {
            assert!(matches!(result, Err(NvError::CopyMismatch { buffer: "readback", offset, .. }) if offset == PAGE + BYTES - 1));
            assert!(log.contains("fence ok") && !log.contains("65536/65536 matched"));
        }
        Reject::Guard => {
            assert!(matches!(result, Err(NvError::CopyMismatch { buffer: "readback", offset, .. }) if offset == PAGE + BYTES));
            assert!(log.contains("fence ok") && !log.contains("65536/65536 matched"));
        }
        Reject::NoFence | Reject::GroupNoFence | Reject::DisableAfterTimeout => {
            assert_eq!(result, Err(NvError::GspTimeout("GB202 64-bit copy fence")));
            assert!(!log.contains("fence ok"));
            assert!(log.contains("semaphore=0x0000000000000000 expected=0xdeadbeefcafe1d01"), "{log}");
        }
        Reject::PartialFence => {
            assert!(result.is_err() && !log.contains("fence ok"), "{log}");
            assert!(log.contains("semaphore=0x00000000cafe1d01"), "{log}");
        }
        Reject::Rc | Reject::RcWithFence | Reject::Mmu => {
            let reason = if reject == Reject::Mmu { "R570 MMU_FAULT_QUEUED" } else { "R570 RC_TRIGGERED" };
            assert_eq!(result, Err(NvError::FirmwareBad(reason)));
            assert!(!log.contains("65536/65536 matched"), "{log}");
            let event = if reject == Reject::Mmu { "R570 event=0x1005" } else { "R570 event=0x1004" };
            assert!(log.contains(event), "{log}");
        }
        Reject::StalledTimer => {
            assert_eq!(result, Err(NvError::GspTimeout("GB202 usermode timer advance")));
            assert!(!log.contains("doorbell rung"));
        }
        Reject::WprOverlap => {
            assert_eq!(result, Err(NvError::FirmwareBad("GB202 invalid WPR bounds or WPR intersects FB[1]")));
            assert_eq!(peer.sequence, 3); // INIT_DONE, static info, unload
        }
    }
}

#[test]
fn trial_15_direct_copy_orders_schedule_readback_single_doorbell_and_teardown() { trial(Reject::None); }

#[test]
fn root_rpc_rejection_still_unloads() { trial(Reject::Root); }

#[test]
fn rejected_set_retries_external_vaspace_with_default_bounds_and_copies() { trial(Reject::ExplicitBounds); }

#[test]
fn rejected_default_vaspace_unloads_without_second_set() { trial(Reject::DefaultVaAlloc); }

#[test]
fn rejected_pdb_retry_skips_invalidate_and_unloads() { trial(Reject::BothPdb); }

#[test]
fn malformed_set_reply_unsets_without_retrying() { trial(Reject::MalformedSetReply); }

#[test]
fn rejected_unset_retains_bound_vaspace_until_unload() { trial(Reject::Unset); }

#[test]
fn denied_tlb_window_unsets_pdb_without_writes_or_submission() { trial(Reject::TlbDenied); }

#[test]
fn refused_fault_method_buffer_query_unsets_and_unloads() { trial(Reject::MethodQuery); }

#[test]
fn short_method_size_reply_prevents_allocation() { trial(Reject::ShortMethodSize); }

#[test]
fn short_successful_channel_reply_frees_handle_without_retry() { trial(Reject::ShortChannel); }

#[test]
fn zero_method_buffer_size_fails_before_channel() { trial(Reject::MethodZero); }

#[test]
fn oversized_method_buffer_fails_before_channel() { trial(Reject::MethodTooLarge); }

#[test]
fn both_channel_allocations_rejected_unwind_without_submission() { trial(Reject::BothChannels); }

#[test]
fn grouped_timeout_after_fallback_pins_dma_through_unload() { trial(Reject::GroupNoFence); }

#[test]
fn direct_alloc_rejection_resets_backing_before_grouped_bind() { trial(Reject::DirectAlloc); }

#[test]
fn first_vram_rejection_unsets_pdb_without_submitting() { trial(Reject::FirstVram); }

#[test]
fn second_vram_registration_rejection_frees_first_before_unload() { trial(Reject::SecondVram); }

#[test]
fn cached_sysmem_rejection_retries_same_list_uncached_and_copies() { trial(Reject::CachedSysmem); }

#[test]
fn uncached_retry_rejection_unwinds_without_submitting() { trial(Reject::BothSysmem); }

#[test]
fn both_binds_rejected_skip_doorbell_then_unload() { trial(Reject::BothBinds); }

#[test]
fn rejected_direct_bind_releases_channel_before_grouped_copy() { trial(Reject::DirectBind); }

#[test]
fn rejected_direct_schedule_releases_channel_before_grouped_copy() { trial(Reject::DirectSchedule); }

#[test]
fn both_schedules_rejected_unwind_without_disable_or_replay() { trial(Reject::BothSchedules); }

#[test]
fn lost_schedule_reply_disables_channel_before_free_without_fallback() { trial(Reject::LostSchedule); }

#[test]
fn malformed_schedule_reply_disables_channel_without_fallback() { trial(Reject::MalformedSchedule); }

#[test]
fn malformed_group_schedule_reply_disables_tsg_before_free() { trial(Reject::MalformedGroupSchedule); }

#[test]
fn rejected_ce_attachment_disables_direct_channel_without_retry() { trial(Reject::Attach); }

#[test]
fn rejected_disable_prevents_pass_and_retains_mappings_for_unload() { trial(Reject::Disable); }

#[test]
fn rejected_disable_after_timeout_keeps_dma_and_pdb_until_unload() { trial(Reject::DisableAfterTimeout); }

#[test]
fn runlist_query_rejection_prevents_submission() { trial(Reject::Runlist); }

#[test]
fn mismatched_fifo_runlist_prevents_submission() { trial(Reject::RunlistMismatch); }

#[test]
fn lone_graphics_copy_engine_prevents_submission() { trial(Reject::LoneGrce); }

#[test]
fn masked_grce_uses_verified_gr0_pair_and_runlist_zero() { trial(Reject::MaskedGrce); }

#[test]
fn masked_grce_without_verified_gr0_pair_fails_before_allocation() { trial(Reject::MaskedUnpaired); }

#[test]
fn highest_runlist_id_keeps_reserved_doorbell_bit_clear() { trial(Reject::LastRunlist); }

#[test]
fn corrupted_destination_guard_fails_despite_complete_copy_and_fence() { trial(Reject::Guard); }

#[test]
fn partial_fence_prevents_replay_even_with_ignored_userd_word_zero() { trial(Reject::PartialFence); }

#[test]
fn rc_fault_on_timeout_prevents_replay() { trial(Reject::Rc); }

#[test]
fn rc_fault_prevents_pass_even_with_complete_fence() { trial(Reject::RcWithFence); }

#[test]
fn mmu_fault_prevents_pass_even_with_complete_fence() { trial(Reject::Mmu); }

#[test]
fn corrupt_final_byte_fails_after_fence_but_still_unloads() { trial(Reject::Corrupt); }

#[test]
fn fence_timeout_unsets_pdb_and_keeps_dma_live_until_unload() { trial(Reject::NoFence); }

#[test]
fn stalled_timer_unwinds_every_object_without_submission() { trial(Reject::StalledTimer); }

#[test]
fn live_wpr_overlap_refuses_rm_allocation_and_unloads() { trial(Reject::WprOverlap); }
