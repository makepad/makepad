//! The guest's FUSE driver over slot 1, for the S4 `virtio-fs` tests.
use super::{
    cow_fs::CowOverlayFs,
    cow_fs_vfs::MountedWorkspace,
    fuse_wire::{op, u32_at, u64_at},
    s4_tests::{fuse_req, ram, BUF, REPLY, RINGS},
    virtio_fs::VirtioFsDevice,
    virtio_mmio::{reg, VirtioMmio, MAX_CHAINS_PER_POLL},
    virtio_test_driver::*,
};
use crate::{GuestRam, VmAuditRing};
use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use makepad_os_core::ota::Sha256;

pub(super) const O_WRONLY: u32 = 1;
pub(super) const O_RDWR: u32 = 2;

/// The guest's FUSE driver over slot 1.
pub(super) struct Fuse {
    pub dev: VirtioMmio<VirtioFsDevice>,
    pub ram: GuestRam,
    pub qs: Vec<TestQueue>,
    pub audit: VmAuditRing,
    pub unique: u64,
    pub wall: u64,
    /// What the last chain cost.
    pub cost: u64,
    /// The handle each file's writes go through.
    pub fhs: BTreeMap<u64, u64>,
}

pub(super) fn cstr(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied().chain([0])).collect()
}

pub(super) fn with(prefix: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    [prefix, &cstr(parts)].concat()
}

pub(super) fn rw_body(offset: u64, size: u32) -> Vec<u8> {
    io_body(0, offset, size)
}

/// `fuse_read_in` (also `READDIR`'s): handle, offset (or cookie), size.
pub(super) fn io_body(fh: u64, offset: u64, size: u32) -> Vec<u8> {
    let mut b = vec![0u8; 40];
    b[0..8].copy_from_slice(&fh.to_le_bytes());
    b[8..16].copy_from_slice(&offset.to_le_bytes());
    b[16..20].copy_from_slice(&size.to_le_bytes());
    b
}

/// `fuse_release_in` (and the `fh` of `FLUSH`/`FSYNC`).
pub(super) fn fh_body(fh: u64) -> Vec<u8> {
    [fh.to_le_bytes(), [0; 8], [0; 8]].concat()
}

/// `fuse_create_in` (`O_RDWR` added to `flags`, mode 0644, umask 022) and the name.
pub(super) fn create_body(flags: u32, name: &str) -> Vec<u8> {
    let mut body = vec![0u8; 16];
    body[0..4].copy_from_slice(&(flags | O_RDWR).to_le_bytes());
    body[4..8].copy_from_slice(&0o100644u32.to_le_bytes());
    body[8..12].copy_from_slice(&0o022u32.to_le_bytes());
    with(&body, &[name.as_bytes()])
}

pub(super) fn setattr_body(valid: u32, size: u64, times: [(u64, u32); 3], mode: u32) -> Vec<u8> {
    let mut b = vec![0u8; 88];
    b[0..4].copy_from_slice(&valid.to_le_bytes());
    b[16..24].copy_from_slice(&size.to_le_bytes());
    for (i, (s, ns)) in times.into_iter().enumerate() {
        b[32 + 8 * i..40 + 8 * i].copy_from_slice(&s.to_le_bytes());
        b[56 + 4 * i..60 + 4 * i].copy_from_slice(&ns.to_le_bytes());
    }
    b[68..72].copy_from_slice(&mode.to_le_bytes());
    b
}

/// `fuse_init_in` 7.31: 1 MiB readahead and `flags`.
pub(super) fn init_body(flags: u32) -> Vec<u8> {
    [&[7, 0, 0, 0, 31, 0, 0, 0][..], &(1u32 << 20).to_le_bytes(), &flags.to_le_bytes()].concat()
}

pub(super) const MKDIR_0755: [u8; 8] = [0xed, 1, 0, 0, 0x12, 0, 0, 0];

/// `(ino, cookie, name)` of each `fuse_dirent` (or `fuse_direntplus`).
pub(super) fn dirents(out: &[u8], plus: bool) -> Vec<(u64, u64, String)> {
    let (mut v, mut at) = (Vec::new(), 0);
    while at < out.len() {
        let e = if plus { at + 128 } else { at };
        let (ino, cookie, len) = (u64_at(out, e), u64_at(out, e + 8), u32_at(out, e + 16) as usize);
        let name = String::from_utf8(out[e + 24..e + 24 + len].to_vec()).unwrap();
        if plus {
            let dot = name == "." || name == "..";
            assert_eq!(u64_at(out, at), if dot { 0 } else { ino }, "direntplus entry of {name}: node 0 for '.' and '..'");
        }
        v.push((ino, cookie, name));
        at = e + (24 + len).div_ceil(8) * 8;
    }
    v
}

pub(super) fn names_of(v: &[(u64, u64, String)]) -> Vec<String> {
    v.iter().map(|e| e.2.clone()).collect()
}

impl Fuse {
    /// A driver over `fs` with both queues up, at virtual time `wall`.
    pub(super) fn new(fs: CowOverlayFs, wall: u64) -> Self {
        let mut dev = VirtioMmio::new(VirtioFsDevice::new(fs), 1);
        let qs = bring_up(&mut dev, 2, RINGS, 16);
        Self { dev, ram: ram(), qs, audit: VmAuditRing::default(), unique: 0, wall, cost: 0, fhs: BTreeMap::new() }
    }
    /// `INIT` 7.31 with every flag offered.
    pub(super) fn mount(&mut self) {
        self.mount_with(u32::MAX);
    }
    /// Puts `req` on queue `q` with a `reply`-byte buffer (none for 0) and
    /// notifies it, without serving it.
    pub(super) fn post(&mut self, q: usize, req: &[u8], reply: u32) {
        self.ram.write_bytes(BUF, req).unwrap();
        let mut bufs = vec![(BUF, req.len() as u32, false)];
        if reply > 0 {
            bufs.push((REPLY, reply, true));
        }
        self.qs[q].push(&mut self.ram, &bufs);
        self.dev.mmio_write(reg::QUEUE_NOTIFY, 4, q as u64);
    }
    /// `INIT` 7.31 offering `flags`.
    pub(super) fn mount_with(&mut self, flags: u32) {
        self.ok(op::INIT, 0, &init_body(flags));
    }
    /// The driver stops queue `q` (`QUEUE_READY = 0`).
    pub(super) fn stop_queue(&mut self, q: usize) {
        self.dev.mmio_write(reg::QUEUE_SEL, 4, q as u64);
        self.dev.mmio_write(reg::QUEUE_READY, 4, 0);
    }
    /// The driver sets queue `q` up afresh (zeroed rings, indices from 0).
    pub(super) fn restart_queue(&mut self, q: usize) {
        let base = RINGS + q as u64 * 0x4000;
        self.ram.zero_range(base, 0x3000).unwrap();
        self.qs[q] = TestQueue::new(base, 16);
        setup_queue(&mut self.dev, q as u64, &self.qs[q]);
    }
    /// One service of the device with `budget` units: the units spent.
    pub(super) fn poll(&mut self, budget: u64) -> u64 {
        let (mut chains, mut left) = (MAX_CHAINS_PER_POLL, budget);
        let cost = self.dev.service_bounded(&mut self.ram, &mut self.audit, self.wall, &mut chains, &mut left);
        assert!(cost <= budget, "a service spent {cost} of a budget of {budget}");
        assert_eq!(left, budget - cost, "the budget is charged what was spent");
        cost
    }
    /// Puts `req` on queue `q` with a `reply`-byte buffer (none for 0) and
    /// serves it: the bytes the device wrote.
    pub(super) fn chain(&mut self, q: usize, req: &[u8], reply: u32) -> u32 {
        self.post(q, req, reply);
        self.cost = kick(&mut self.dev, &mut self.ram, &mut self.audit, self.wall);
        self.qs[q].pop_used(&self.ram).expect("chain returned").1
    }
    pub(super) fn send(&mut self, q: usize, opcode: u32, node: u64, body: &[u8]) -> u32 {
        self.unique += 1;
        let req = fuse_req(opcode, self.unique, node, body);
        self.chain(q, &req, 0x40000)
    }
    /// Raw request bytes with a `reply`-byte buffer: the bytes written and the error they carry.
    pub(super) fn sized(&mut self, req: &[u8], reply: u32) -> (u32, i32) {
        let written = self.chain(1, req, reply);
        let mut head = [0u8; 16];
        if written >= 16 {
            self.ram.read_bytes(REPLY, &mut head).unwrap();
        }
        (written, u32_at(&head, 4) as i32)
    }
    pub(super) fn call(&mut self, opcode: u32, node: u64, body: &[u8]) -> (i32, Vec<u8>) {
        let written = self.send(1, opcode, node, body);
        let mut out = vec![0; written as usize];
        self.ram.read_bytes(REPLY, &mut out).unwrap();
        assert_eq!((u32_at(&out, 0), u64_at(&out, 8)), (written, self.unique), "reply length and unique");
        (u32_at(&out, 4) as i32, out[16..].to_vec())
    }
    pub(super) fn ok(&mut self, opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
        let (err, out) = self.call(opcode, node, body);
        assert_eq!(err, 0, "opcode {opcode} on node {node}");
        out
    }
    pub(super) fn err(&mut self, opcode: u32, node: u64, body: &[u8]) -> i32 {
        self.call(opcode, node, body).0
    }
    pub(super) fn forget(&mut self, opcode: u32, node: u64, body: &[u8]) {
        assert_eq!(self.send(0, opcode, node, body), 0, "FORGET gets no reply");
    }
    pub(super) fn lookup(&mut self, parent: u64, name: &str) -> u64 {
        u64_at(&self.ok(op::LOOKUP, parent, &cstr(&[name.as_bytes()])), 0)
    }
    /// `CREATE` (`O_RDWR`) with mode 0644 and umask 022: `(error, ino, fh)`;
    /// later writes to the file go through the handle.
    pub(super) fn create(&mut self, parent: u64, name: &str, flags: u32) -> (i32, u64, u64) {
        let (err, out) = self.call(op::CREATE, parent, &create_body(flags, name));
        let (ino, fh) = (u64_at(&out, 0), u64_at(&out, 128));
        if err == 0 {
            self.fhs.insert(ino, fh);
        }
        (err, ino, fh)
    }
    /// `OPEN` with `flags`: the handle, which later writes to the file use.
    pub(super) fn open(&mut self, ino: u64, flags: u32) -> u64 {
        let fh = u64_at(&self.ok(op::OPEN, ino, &[flags.to_le_bytes(), [0; 4]].concat()), 0);
        self.fhs.insert(ino, fh);
        fh
    }
    /// `WRITE` through the file's handle from `create` or `open` (none: 0).
    pub(super) fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> i32 {
        let fh = self.fhs.get(&ino).copied().unwrap_or(0);
        let body = [io_body(fh, offset, data.len() as u32), data.to_vec()].concat();
        let (err, out) = self.call(op::WRITE, ino, &body);
        assert!(err != 0 || u32_at(&out, 0) as usize == data.len(), "write size");
        err
    }
    pub(super) fn read(&mut self, ino: u64, offset: u64, size: u32) -> Vec<u8> {
        self.ok(op::READ, ino, &rw_body(offset, size))
    }
    /// `fuse_attr` of `GETATTR`.
    pub(super) fn attr(&mut self, ino: u64) -> Vec<u8> {
        self.ok(op::GETATTR, ino, &[0; 16])[16..].to_vec()
    }
    pub(super) fn release(&mut self, opcode: u32, ino: u64, fh: u64) {
        self.ok(opcode, ino, &fh_body(fh));
        if self.fhs.get(&ino) == Some(&fh) {
            self.fhs.remove(&ino);
        }
    }
    /// The workspace, read-only.
    pub(super) fn fs(&mut self) -> MountedWorkspace<'_> {
        self.dev.workspace_vfs()
    }
    /// A fresh, unmounted device bound to this one's workspace (references
    /// and all), as a restore into a new VM has it; this device keeps an
    /// empty workspace.
    pub(super) fn fresh_device(&mut self) -> VirtioMmio<VirtioFsDevice> {
        let fs = core::mem::replace(&mut self.dev.device_mut().fs, CowOverlayFs::empty());
        VirtioMmio::new(VirtioFsDevice::new(fs), 1)
    }
    pub(super) fn opendir(&mut self, dir: u64) -> u64 {
        u64_at(&self.ok(op::OPENDIR, dir, &[0; 8]), 0)
    }
    /// Every entry of `dir` through `READDIR`/`READDIRPLUS` in `size`-byte
    /// replies, after `.` and `..` (checked first): the entries, the calls
    /// made, and the inode `..` named.
    pub(super) fn list(&mut self, dir: u64, plus: bool, size: u32) -> (Vec<(u64, String)>, usize, u64) {
        let opcode = if plus { op::READDIRPLUS } else { op::READDIR };
        let fh = self.opendir(dir);
        let (mut all, mut cookie, mut calls) = (Vec::new(), 0, 0);
        loop {
            let batch = dirents(&self.ok(opcode, dir, &io_body(fh, cookie, size)), plus);
            calls += 1;
            let Some(last) = batch.last() else { break };
            cookie = last.1;
            all.extend(batch.into_iter().map(|(ino, _, name)| (ino, name)));
        }
        self.release(op::RELEASEDIR, dir, fh);
        let dots: Vec<(u64, String)> = all.drain(..2).collect();
        assert_eq!((dots[0].0, dots[0].1.as_str(), dots[1].1.as_str()), (dir, ".", ".."), "'.' and '..' come first");
        (all, calls, dots[1].0)
    }
}

pub(super) fn sha(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data)
}
