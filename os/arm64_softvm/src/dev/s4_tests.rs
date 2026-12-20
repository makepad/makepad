//! S4 tests: the VirtIO-MMIO v2 transport and the multiport console (slot 0).
//! The `virtio-fs` server (slot 1) is in `s4_fs_tests`.
use super::{
    fuse_wire::{op, u32_at},
    virtio_chain::{prepare_range, store_prepared},
    virtio_console::{ctrl, ConsoleControl, CONSOLE_PORT_BUFFER, VIRTIO_CONSOLE_F_MULTIPORT},
    virtio_mmio::*,
    virtio_test_driver::*,
    *,
};
use crate::{
    audit::{reason, AuditEvent},
    bus::{Bus, VIRTIO_CONSOLE_BASE, VIRTIO_CONSOLE_IRQ, VIRTIO_FS_BASE, VIRTIO_FS_IRQ},
    test_asm::{scaled, Transfer, WFI},
    GuestRam, SoftVm, SoftVmConfig, StepOutcome, VmAuditRing, RAM_BASE, RAM_MIN,
};
use alloc::{vec, vec::Vec};
use core::sync::atomic::AtomicBool;
use makepad_os_arm64_softvm_accel::{ReadOnlyVfs, VfsKind};

pub(super) const RINGS: u64 = RAM_BASE + 0x10_0000;
pub(super) const BUF: u64 = RAM_BASE + 0x80_0000;
pub(super) const REPLY: u64 = RAM_BASE + 0xA0_0000;

pub(super) fn ram() -> GuestRam {
    GuestRam::new(RAM_BASE, RAM_MIN).unwrap()
}

/// The bytes the device wrote into the next used single-buffer chain of `q`.
pub(super) fn pop_bytes(ram: &GuestRam, q: &mut TestQueue) -> Option<Vec<u8>> {
    let (head, written) = q.pop_used(ram)?;
    let gpa = ram.try_read_u64(q.desc + 16 * u64::from(head)).unwrap();
    let mut out = vec![0; written as usize];
    ram.read_bytes(gpa, &mut out).unwrap();
    Some(out)
}

pub(super) fn fuse_req(opcode: u32, unique: u64, node: u64, body: &[u8]) -> Vec<u8> {
    let mut req = vec![0u8; 40];
    req[0..4].copy_from_slice(&((40 + body.len()) as u32).to_le_bytes());
    req[4..8].copy_from_slice(&opcode.to_le_bytes());
    req[8..16].copy_from_slice(&unique.to_le_bytes());
    req[16..24].copy_from_slice(&node.to_le_bytes());
    req.extend_from_slice(body);
    req
}

#[test]
fn virtio_mmio_shm_all_ones_no_interrupt_budget_and_hostile_chains() {
    let mut v = SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap();
    // Both slots answer on the bus with their identity; SHM reads all ones.
    for (base, id) in [(VIRTIO_CONSOLE_BASE, VIRTIO_ID_CONSOLE), (VIRTIO_FS_BASE, VIRTIO_ID_FS)] {
        let rd = |v: &mut SoftVm, off: u64| v.bus.read(base + off, 4).unwrap() as u32;
        let ids = [rd(&mut v, reg::MAGIC), rd(&mut v, reg::VERSION), rd(&mut v, reg::DEVICE_ID), rd(&mut v, reg::VENDOR_ID)];
        assert_eq!(ids, [MMIO_MAGIC, MMIO_VERSION, id, MMIO_VENDOR], "slot at {base:#x}");
        for sel in [None, Some(0), Some(7)] {
            if let Some(sel) = sel {
                assert!(!v.bus.write(base + reg::SHM_SEL, 4, sel).unwrap(), "SHM_SEL needs no resample");
            }
            for off in [reg::SHM_LEN_LOW, reg::SHM_LEN_HIGH, reg::SHM_BASE_LOW, reg::SHM_BASE_HIGH] {
                assert_eq!(rd(&mut v, off), u32::MAX, "SHM register {off:#x} (sel {sel:?}) reads 0xFFFF_FFFF: no DAX window");
            }
        }
        assert_eq!(v.bus.read(base + reg::MAGIC, 2).unwrap(), 0, "registers act at 4 bytes only");
    }
    assert_eq!(v.bus.read(VIRTIO_CONSOLE_BASE + reg::CONFIG, 2).unwrap(), 80, "console config: cols at 2 bytes");
    assert_eq!(v.bus.read(VIRTIO_FS_BASE + reg::CONFIG, 8).unwrap().to_le_bytes(), *b"workspac", "fs config: tag at 8 bytes");

    // NO_INTERRUPT suppresses INT_USED and SPI 48; a cleared flag raises both; ACK drops them.
    let cb = VIRTIO_CONSOLE_BASE;
    let mut qs = bring_up(&mut v.bus.virtio_console, 6, RINGS, 16);
    v.sync_irqs();
    v.bus.take_virtio_cost();
    assert_eq!(v.bus.virtio_console.push_rx(0, b"quiet"), 5);
    assert!(v.has_pending_virtio(), "host data asks for a service by itself");
    qs[0].set_avail_flags(&mut v.ram, VRING_AVAIL_F_NO_INTERRUPT);
    qs[0].push(&mut v.ram, &[(BUF, 64, true)]);
    assert!(v.bus.write(cb + reg::QUEUE_NOTIFY, 4, 0).unwrap(), "QUEUE_NOTIFY of a ready queue resamples");
    v.sync_irqs();
    assert!(!v.bus.virtio_console.has_pending_notify());
    assert_eq!(pop_bytes(&v.ram, &mut qs[0]).as_deref(), Some(&b"quiet"[..]));
    assert_eq!(v.bus.virtio_console.interrupt_status(), 0, "NO_INTERRUPT keeps INT_USED clear");
    assert!(!v.bus.gic.is_pending(VIRTIO_CONSOLE_IRQ as usize), "SPI 48 stays low");
    assert_eq!(v.bus.take_virtio_cost(), chain_cost(5), "sync_irqs records 128 + 5/64 units");
    // An interpreted QUEUE_NOTIFY resamples. A slice too small for DMA
    // leaves it queued, including when the guest immediately enters WFI.
    qs[0].set_avail_flags(&mut v.ram, 0);
    v.bus.virtio_console.device_mut().push_rx(0, &[7; 640]);
    qs[0].push(&mut v.ram, &[(BUF, 4096, true)]);
    v.ram.try_write_u32(RAM_BASE, scaled(Transfer::StrW, 2, 1, 0)).unwrap();
    v.ram.try_write_u32(RAM_BASE + 4, WFI).unwrap();
    (v.cpu.pc, v.cpu.exclusive.active) = (RAM_BASE, true);
    v.cpu.set_x(1, cb + reg::QUEUE_NOTIFY);
    v.cpu.set_x(2, 0);
    let stop = AtomicBool::new(false);
    assert_eq!(v.run(100, &stop), StepOutcome::BudgetExhausted { retired: 2 });
    assert!(v.has_pending_virtio());
    assert_eq!(qs[0].pop_used(&v.ram), None);
    assert_eq!(v.bus.take_virtio_cost(), 0);
    assert_eq!(v.run(300, &stop), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    assert!(!v.has_pending_virtio());
    assert_eq!(qs[0].pop_used(&v.ram), Some((1, 640)), "the guest's notify was served");
    assert_eq!(v.bus.virtio_console.interrupt_status(), INT_USED);
    assert!(v.bus.gic.is_pending(VIRTIO_CONSOLE_IRQ as usize), "SPI 48 asserted");
    assert!(!v.cpu.exclusive.active, "device DMA cleared the exclusive monitor");
    assert_eq!(v.bus.take_virtio_cost(), 0, "run already charged the transfer");
    assert_eq!(chain_cost(640), 138);
    assert!(v.bus.write(cb + reg::INTERRUPT_ACK, 4, u64::from(INT_USED)).unwrap(), "ACK resamples");
    assert_eq!(v.bus.read(cb + reg::INTERRUPT_STATUS, 4).unwrap(), 0);
    assert!(!v.bus.gic.is_pending(VIRTIO_CONSOLE_IRQ as usize), "ACK drops SPI 48 at once");
    assert!(!v.bus.write(cb + reg::QUEUE_NOTIFY, 4, 6).unwrap() && !v.has_pending_virtio(), "no queue 6: ignored");

    // One bus service takes 64 chains across BOTH slots: 70 console TX chains and 10 FUSE requests.
    assert!(v.bus.write(cb + reg::STATUS, 4, 0).unwrap());
    v.ram.zero_range(RINGS, 0x60000).unwrap();
    let mut qs = bring_up(&mut v.bus.virtio_console, 6, RINGS, 128);
    let mut fq = bring_up(&mut v.bus.virtio_fs, 2, RINGS + 0x40000, 32);
    for i in 0..70u64 {
        v.ram.write_bytes(BUF + 64 * i, &[i as u8; 64]).unwrap();
        qs[1].push(&mut v.ram, &[(BUF + 64 * i, 64, false)]);
    }
    let getattr = fuse_req(op::GETATTR, 1, 1, &[0; 16]);
    v.ram.write_bytes(BUF + 0x10000, &getattr).unwrap();
    for i in 0..10 {
        fq[1].push(&mut v.ram, &[(BUF + 0x10000, 56, false), (REPLY + 64 * i, 64, true)]);
    }
    v.cpu.exclusive.active = true;
    let mut budget = 1_000_000;
    let cost = v.poll_virtio(&mut budget);
    let fs_done = core::iter::from_fn(|| fq[1].pop_used(&v.ram)).count();
    let tx_done = v.bus.virtio_console.device().tx_len(0) / 64;
    assert_eq!((tx_done + fs_done, cost, budget), (64, 64 * 129, 1_000_000 - 64 * 129), "one 64-chain allowance for the bus");
    assert!(v.has_pending_virtio() && !v.cpu.exclusive.active, "the rest stays pending; DMA cleared the monitor");
    assert_eq!(v.poll_virtio(&mut budget), 16 * 129);
    let fs_done = fs_done + core::iter::from_fn(|| fq[1].pop_used(&v.ram)).count();
    let tx = v.bus.virtio_console.drain_tx(0);
    assert_eq!((tx.len(), tx[64 * 69], fs_done), (70 * 64, 69, 10));
    v.poll_virtio(&mut budget);
    assert!(!v.has_pending_virtio());
    // The budget stops a service too: 3 of 5 chains fit 3 * 129 units, the rest wait.
    for i in 0..5u64 {
        qs[1].push(&mut v.ram, &[(BUF + 64 * i, 64, false)]);
    }
    let mut budget = 3 * 129;
    assert_eq!((v.poll_virtio(&mut budget), budget), (3 * 129, 0));
    assert_eq!((v.bus.virtio_console.drain_tx(0).len(), v.has_pending_virtio()), (3 * 64, true));
    // Less than one chain's cost: nothing popped, probed or charged; the notify stays.
    for small in [1, chain_cost(0) - 1] {
        let mut budget = small;
        assert_eq!((v.poll_virtio(&mut budget), budget, v.has_pending_virtio()), (0, small, true), "budget {small}");
    }
    let mut budget = u64::MAX;
    assert_eq!(v.poll_virtio(&mut budget), 2 * 129);

    // Slot 1 through the bus: a FUSE INIT notify, served by sync_irqs, raises SPI 49.
    let req = fuse_req(op::INIT, 9, 0, &[7, 0, 0, 0, 31, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
    v.ram.write_bytes(BUF, &req).unwrap();
    fq[1].push(&mut v.ram, &[(BUF, req.len() as u32, false), (REPLY, 4096, true)]);
    assert!(v.bus.write(VIRTIO_FS_BASE + reg::QUEUE_NOTIFY, 4, 1).unwrap());
    v.sync_irqs();
    assert_eq!(fq[1].pop_used(&v.ram), Some((20, 16 + 64)), "INIT reply: header + fuse_init_out");
    assert!(v.bus.gic.is_pending(VIRTIO_FS_IRQ as usize), "SPI 49 asserted");
    assert!(v.bus.virtio_fs.device().is_mounted());
    assert!(v.set_workspace(CowOverlayFs::empty()).is_err(), "no new workspace under a mounted guest");
    assert!(v.rollback_workspace().is_err() && v.workspace_mut_unmounted().is_err(), "no rollback, no mutable workspace");
    let mut ws = v.workspace_vfs();
    assert_eq!((ws.getattr(1).map(|m| m.kind), ws.diff()), (Ok(VfsKind::Dir), Ok(vec![])), "read and diff while mounted");
    assert!(v.bus.write(VIRTIO_FS_BASE + reg::STATUS, 4, 0).unwrap(), "reset resamples");
    assert!(!v.bus.gic.is_pending(VIRTIO_FS_IRQ as usize) && !v.bus.virtio_fs.device().is_mounted(), "reset drops SPI 49 and the session");
    assert!(v.workspace_mut_unmounted().is_ok() && v.rollback_workspace().is_ok());
    v.set_workspace(CowOverlayFs::empty()).unwrap();

    // The status machine: no VERSION_1, no FEATURES_OK and so no DRIVER_OK; features freeze once accepted.
    let mut ram = ram();
    let mut audit = VmAuditRing::default();
    let mut d = VirtioMmio::new(VirtioConsoleDevice::new(), 0);
    let (ack, drv, fok, dok) = (status::ACKNOWLEDGE, status::DRIVER, status::FEATURES_OK, status::DRIVER_OK);
    let st = |d: &mut VirtioMmio<VirtioConsoleDevice>, bits: u32| {
        d.mmio_write(reg::STATUS, 4, u64::from(bits));
        d.status()
    };
    let feat = |d: &mut VirtioMmio<VirtioConsoleDevice>, sel: u64, bits: u64| {
        d.mmio_write(reg::DRIVER_FEATURES_SEL, 4, sel);
        d.mmio_write(reg::DRIVER_FEATURES, 4, bits);
    };
    st(&mut d, ack | drv);
    feat(&mut d, 0, VIRTIO_CONSOLE_F_MULTIPORT);
    assert_eq!(st(&mut d, ack | drv | fok | dok), ack | drv, "no VERSION_1: FEATURES_OK and DRIVER_OK refused");
    let q0 = TestQueue::new(RINGS, 16);
    setup_queue(&mut d, 0, &q0);
    assert!(!d.is_live() && !d.mmio_write(reg::QUEUE_NOTIFY, 4, 0), "no notify before the device is live");
    feat(&mut d, 1, 1);
    assert_eq!(st(&mut d, ack | drv | fok | 0x30), ack | drv | fok, "reserved status bits dropped");
    feat(&mut d, 0, 0);
    assert_eq!(d.driver_features(), VIRTIO_F_VERSION_1 | VIRTIO_CONSOLE_F_MULTIPORT, "features frozen at FEATURES_OK");
    assert_eq!(st(&mut d, ack), ack | drv | fok, "the driver never clears a bit");
    assert!(st(&mut d, dok) & dok != 0 && d.is_live());
    for (queue, ready) in [(9, false), (1, false), (0, true)] {
        assert_eq!(d.mmio_write(reg::QUEUE_NOTIFY, 4, queue), ready, "notify of queue {queue}");
    }
    assert_eq!(st(&mut d, status::FAILED) & dok, 0, "FAILED drops DRIVER_OK");
    d.device_mut().push_rx(0, b"x");
    assert!(!d.is_live() && kick(&mut d, &mut ram, &mut audit, 0) == 0, "a failed device moves nothing");

    // A late fault keeps what came before: a NO_INTERRUPT control chain and a
    // port 0 chain complete, then port 1's chain loops. Both costs and INT_USED
    // stand, plus chain_cost(0), INT_CONFIG and NEEDS_RESET.
    let mut dev = VirtioMmio::new(VirtioConsoleDevice::new(), 0);
    ram.zero_range(RINGS, 0x20000).unwrap();
    let mut qs = bring_up(&mut dev, 6, RINGS, 16);
    qs[3].set_avail_flags(&mut ram, VRING_AVAIL_F_NO_INTERRUPT);
    ram.write_bytes(BUF, &[0, 0, 0, 0, 9, 0, 0, 0]).unwrap();
    qs[3].push(&mut ram, &[(BUF, 8, false)]);
    ram.write_bytes(BUF + 64, b"hi!").unwrap();
    qs[1].push(&mut ram, &[(BUF + 64, 3, false)]);
    qs[5].write_desc(&mut ram, 0, BUF, 8, DESC_F_NEXT, 0);
    qs[5].publish(&mut ram, 0);
    assert_eq!(kick(&mut dev, &mut ram, &mut audit, 0), chain_cost(8) + chain_cost(3) + chain_cost(0));
    assert_eq!(dev.interrupt_status(), INT_USED | INT_CONFIG, "the earlier chain's INT_USED survives the fault");
    assert_ne!(dev.status() & status::NEEDS_RESET, 0);
    assert_eq!(audit.pop(), Some(AuditEvent::VirtioNeedsReset { slot: 0, reason: reason::BAD_CHAIN }));
    assert_eq!((qs[3].pop_used(&ram), qs[1].pop_used(&ram), dev.device_mut().drain_tx(0)), (Some((0, 0)), Some((0, 0)), b"hi!".to_vec()));

    // Hostile chains: each sets NEEDS_RESET, raises INT_CONFIG, audits, stays dead until STATUS = 0.
    type Inject = fn(&mut TestQueue, &mut GuestRam);
    let cases: [(&str, u8, Inject); 10] = [
        ("self-loop", reason::BAD_CHAIN, |q, r| {
            q.write_desc(r, 0, BUF, 8, DESC_F_NEXT, 0);
            q.publish(r, 0);
        }),
        ("two-node cycle", reason::BAD_CHAIN, |q, r| {
            q.write_desc(r, 0, BUF, 8, DESC_F_NEXT, 1);
            q.write_desc(r, 1, BUF, 8, DESC_F_NEXT, 0);
            q.publish(r, 0);
        }),
        ("indirect", reason::INDIRECT, |q, r| {
            q.write_desc(r, 0, BUF, 16, DESC_F_INDIRECT, 0);
            q.publish(r, 0);
        }),
        ("readable after writable", reason::BAD_CHAIN, |q, r| {
            q.write_desc(r, 0, BUF, 8, DESC_F_WRITE | DESC_F_NEXT, 1);
            q.write_desc(r, 1, BUF + 8, 8, 0, 0);
            q.publish(r, 0);
        }),
        ("avail index ahead by more than the queue", reason::BAD_CHAIN, |q, r| {
            r.try_write_u16(q.avail + 2, q.size + 1).unwrap();
        }),
        ("head index beyond the queue", reason::BAD_CHAIN, |q, r| q.publish(r, q.size + 3)),
        ("next index beyond the queue", reason::BAD_CHAIN, |q, r| {
            q.write_desc(r, 0, BUF, 8, DESC_F_NEXT, 200);
            q.publish(r, 0);
        }),
        ("buffer below RAM", reason::QUEUE_MEM, |q, r| {
            q.write_desc(r, 0, 0x1000, 8, 0, 0);
            q.publish(r, 0);
        }),
        ("buffer past the end of RAM", reason::QUEUE_MEM, |q, r| {
            q.write_desc(r, 0, RAM_BASE + RAM_MIN - 4, 8, 0, 0);
            q.publish(r, 0);
        }),
        ("buffer wrapping u64", reason::QUEUE_MEM, |q, r| {
            q.write_desc(r, 0, u64::MAX - 7, 64, 0, 0);
            q.publish(r, 0);
        }),
    ];
    let all_on = u64::from(ack | drv | fok | dok);
    for (name, want, inject) in cases {
        ram.zero_range(RINGS, 0x20000).unwrap();
        dev.mmio_write(reg::STATUS, 4, 0);
        let mut qs = bring_up(&mut dev, 6, RINGS, 16);
        inject(&mut qs[1], &mut ram);
        assert_eq!(kick(&mut dev, &mut ram, &mut audit, 0), chain_cost(0), "{name}: a broken queue costs one chain");
        assert_ne!(dev.status() & status::NEEDS_RESET, 0, "{name}: NEEDS_RESET");
        assert_eq!(dev.interrupt_status(), INT_CONFIG, "{name}: INT_CONFIG");
        assert_eq!(audit.pop(), Some(AuditEvent::VirtioNeedsReset { slot: 0, reason: want }), "{name}");
        assert!(dev.mmio_write(reg::STATUS, 4, all_on));
        assert_ne!(dev.status() & status::NEEDS_RESET, 0, "{name}: a non-zero STATUS never clears NEEDS_RESET");
        assert!(!dev.mmio_write(reg::QUEUE_NOTIFY, 4, 1), "{name}: no notify while NEEDS_RESET");
        assert_eq!(kick(&mut dev, &mut ram, &mut audit, 0), 0, "{name}: nothing is served until a reset");
        assert!(audit.is_empty() && qs[1].pop_used(&ram).is_none(), "{name}: no further audit or used buffer");
        dev.mmio_write(reg::STATUS, 4, 0);
        assert_eq!((dev.status(), dev.interrupt_status()), (0, 0), "{name}: reset clears everything");
        ram.zero_range(RINGS, 0x20000).unwrap();
        let mut qs = bring_up(&mut dev, 6, RINGS, 16);
        ram.write_bytes(BUF, b"ok\n").unwrap();
        qs[1].push(&mut ram, &[(BUF, 3, false)]);
        assert_eq!(kick(&mut dev, &mut ram, &mut audit, 0), chain_cost(3), "{name}: recovered");
        assert_eq!(dev.device_mut().drain_tx(0), b"ok\n", "{name}: recovered");
    }
}

/// `virtio_console_control`: port, event, value.
fn ctrl_msg(id: u32, event: u16, value: u16) -> Vec<u8> {
    [&id.to_le_bytes()[..], &event.to_le_bytes(), &value.to_le_bytes()].concat()
}

/// The driver's side of a console with all six queues.
struct Con {
    dev: VirtioMmio<VirtioConsoleDevice>,
    ram: GuestRam,
    qs: Vec<TestQueue>,
    audit: VmAuditRing,
    next_buf: u64,
}

impl Con {
    fn new(queues: usize, accept: u64) -> Self {
        Self::with_rings(queues, accept, 64)
    }
    fn with_rings(queues: usize, accept: u64, size: u16) -> Self {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new(), 0);
        let qs = bring_up_features(&mut dev, queues, RINGS, size, accept);
        Self { dev, ram: ram(), qs, audit: VmAuditRing::default(), next_buf: BUF }
    }
    fn kick(&mut self) {
        kick(&mut self.dev, &mut self.ram, &mut self.audit, 0);
    }
    fn notify(&mut self, q: usize) {
        self.dev.mmio_write(reg::QUEUE_NOTIFY, 4, q as u64);
    }
    /// One service with `budget` units, with no notify of its own: the units spent.
    fn poll(&mut self, budget: u64) -> u64 {
        let (mut chains, mut left) = (MAX_CHAINS_PER_POLL, budget);
        let cost = self.dev.service_bounded(&mut self.ram, &mut self.audit, 0, &mut chains, &mut left);
        assert!(cost <= budget, "a service spent {cost} of a budget of {budget}");
        assert_eq!(left, budget - cost, "the budget is charged what was spent");
        cost
    }
    /// The guest puts `data` on queue `q` as one chain, without notifying.
    fn put_tx(&mut self, q: usize, data: &[u8]) {
        let gpa = self.buf(data.len());
        self.ram.write_bytes(gpa, data).unwrap();
        self.qs[q].push(&mut self.ram, &[(gpa, data.len() as u32, false)]);
    }
    fn buf(&mut self, len: usize) -> u64 {
        let gpa = self.next_buf;
        self.next_buf += (len as u64).next_multiple_of(64);
        gpa
    }
    /// The guest writes `data` as one chain on queue `q`.
    fn guest_tx(&mut self, q: usize, data: &[u8]) {
        self.put_tx(q, data);
        self.kick();
    }
    fn post_rx(&mut self, q: usize, len: usize) {
        let gpa = self.buf(len);
        self.qs[q].push(&mut self.ram, &[(gpa, len as u32, true)]);
    }
    fn guest_ctrl(&mut self, id: u32, event: u16, value: u16) {
        self.guest_tx(3, &ctrl_msg(id, event, value));
    }
    /// Control messages the device sent: `(id, event, value, trailing bytes)`;
    /// a buffer that came back empty is `(u32::MAX, 0, 0, [])`.
    fn ctrl_in(&mut self) -> Vec<(u32, u16, u16, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(m) = pop_bytes(&self.ram, &mut self.qs[2]) {
            if m.is_empty() {
                out.push((u32::MAX, 0, 0, vec![]));
                continue;
            }
            out.push((u32_at(&m, 0), u32_at(&m, 4) as u16, (u32_at(&m, 4) >> 16) as u16, m[8..].to_vec()));
        }
        out
    }
}

#[test]
fn virtio_console_multiport_port0_hvc_port1_binary_and_eof() {
    let mut c = Con::new(6, u64::MAX);
    let mut feature = |sel: u64| {
        c.dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, sel);
        c.dev.mmio_read(reg::DEVICE_FEATURES, 4)
    };
    assert_eq!((feature(0), feature(1)), (VIRTIO_CONSOLE_F_MULTIPORT, 1), "MULTIPORT and VERSION_1");
    let config: Vec<u64> = [(0, 2), (2, 2), (4, 4), (8, 4)].iter().map(|&(o, s)| c.dev.mmio_read(reg::CONFIG + o, s)).collect();
    assert_eq!(config, [80, 24, 2, 0], "cols, rows, max_nr_ports, emerg_wr");
    for q in 0..7 {
        c.dev.mmio_write(reg::QUEUE_SEL, 4, q);
        assert_eq!(c.dev.mmio_read(reg::QUEUE_NUM_MAX, 4), if q < 6 { 256 } else { 0 }, "queue {q}");
    }

    // The control handshake. A Q2 buffer too small for a message comes back
    // empty and the message waits whole for the next one.
    for _ in 0..4 {
        c.post_rx(2, 64);
    }
    c.guest_ctrl(0, ctrl::DEVICE_READY, 1);
    assert_eq!(c.ctrl_in(), [(0, ctrl::DEVICE_ADD, 0, vec![0; 0]), (1, ctrl::PORT_ADD, 0, vec![])]);
    c.guest_ctrl(0, ctrl::PORT_READY, 1);
    assert_eq!(c.ctrl_in(), [(0, ctrl::CONSOLE_PORT, 1, vec![]), (0, ctrl::PORT_OPEN, 1, vec![])], "port 0 binds hvc0");
    c.post_rx(2, 16);
    c.post_rx(2, 64);
    c.post_rx(2, 64);
    c.guest_ctrl(1, ctrl::PORT_READY, 1);
    let named = (1, ctrl::PORT_NAME, 1, b"makepad.agent.v1\0".to_vec());
    let empty = (u32::MAX, 0, 0, vec![]);
    assert_eq!(c.ctrl_in(), [empty, named, (1, ctrl::PORT_OPEN, 1, vec![])], "PORT_NAME never cut; port 1 has no CONSOLE_PORT");
    assert!(!c.dev.device().guest_open(1));
    c.guest_ctrl(1, ctrl::PORT_OPEN, 1);
    assert!(c.dev.device().guest_open(1) && c.dev.device().host_open(1));

    // Port 0 (hvc0) both ways.
    let line = b"echo hi\r\n\x1b[0m";
    c.guest_tx(1, line);
    assert_eq!(c.dev.drain_tx(0), line);
    assert_eq!(c.dev.push_rx(0, b"ok\r\n$ "), 6);
    c.post_rx(0, 64);
    c.kick();
    assert_eq!(pop_bytes(&c.ram, &mut c.qs[0]).as_deref(), Some(&b"ok\r\n$ "[..]));

    // Port 1: every byte value, verbatim, both ways.
    let all: Vec<u8> = (0..=255u8).chain([b'\r', b'\n', 0, 3, 4, 0x1a, 0xff, b'\r', b'\n']).collect();
    c.guest_tx(5, &all);
    assert_eq!(c.qs[5].pop_used(&c.ram), Some((0, 0)), "a TX chain comes back with nothing written");
    assert_eq!(c.dev.drain_tx(1), all, "guest to host: no TTY mangling");
    assert_eq!(c.dev.drain_tx(0), b"", "port 0 untouched");
    assert_eq!(c.dev.push_rx(1, &all), all.len());
    c.post_rx(4, 512);
    c.kick();
    assert_eq!(pop_bytes(&c.ram, &mut c.qs[4]), Some(all.clone()), "host to guest: no TTY mangling");

    // 256 KiB per-port TX backpressure from a partly full buffer: after 100
    // bytes, seven 32 KiB chains fit and the eighth waits in the guest's queue.
    const CHUNK: usize = 32 * 1024;
    c.guest_tx(5, &[0x11; 100]);
    let chunks: Vec<Vec<u8>> = (0..8).map(|i| (0..CHUNK).map(|j| (i * 31 + j / 7) as u8).collect()).collect();
    for ch in &chunks {
        let gpa = c.buf(CHUNK);
        c.ram.write_bytes(gpa, ch).unwrap();
        c.qs[5].push(&mut c.ram, &[(gpa, CHUNK as u32, false)]);
    }
    c.kick();
    assert_eq!(c.dev.device().tx_len(1), 100 + 7 * CHUNK, "seven chains fit beside the 100 bytes");
    let used = core::iter::from_fn(|| c.qs[5].pop_used(&c.ram)).count();
    assert_eq!(used, 8, "the 100-byte chain and seven chunks; the eighth waits");
    c.kick();
    assert_eq!(c.qs[5].pop_used(&c.ram), None, "still waiting while it does not fit");
    assert_eq!(c.dev.drain_tx(1), [&[0x11u8; 100][..], &chunks[..7].concat()[..]].concat());
    assert!(c.dev.has_pending_notify(), "draining asks for a service");
    c.kick();
    assert!(c.qs[5].pop_used(&c.ram).is_some());
    assert_eq!((c.dev.drain_tx(1), c.dev.device().truncated(1)), (chunks[7].clone(), 0), "nothing dropped");
    // Only one chain larger than the whole buffer is cut, and counted.
    c.guest_tx(5, &vec![0xa5; CONSOLE_PORT_BUFFER + 4096]);
    assert_eq!((c.dev.drain_tx(1).len(), c.dev.device().truncated(1)), (CONSOLE_PORT_BUFFER, 4096));

    // Host EOF: PORT_OPEN(1, 0) on the control queue; the guest's close updates guest_open.
    c.dev.close_port(1);
    assert!(!c.dev.device().host_open(1));
    c.post_rx(2, 64);
    c.kick();
    assert_eq!(c.ctrl_in(), [(1, ctrl::PORT_OPEN, 0, vec![])], "clean EOF for the guest reader");
    c.guest_ctrl(1, ctrl::PORT_OPEN, 0);
    assert!(!c.dev.device().guest_open(1));
    // Port 1 data waits until BOTH ends have it open (Linux would discard it; the host hung up).
    c.dev.push_rx(1, b"held");
    c.post_rx(4, 64);
    c.kick();
    c.guest_ctrl(1, ctrl::PORT_OPEN, 1);
    assert_eq!((c.qs[4].pop_used(&c.ram), c.dev.device().rx_len(1)), (None, 4), "guest open, host still closed");
    c.dev.open_port(1);
    c.post_rx(2, 64);
    c.kick();
    assert_eq!(c.ctrl_in(), [(1, ctrl::PORT_OPEN, 1, vec![])]);
    assert_eq!(pop_bytes(&c.ram, &mut c.qs[4]).as_deref(), Some(&b"held"[..]));
    // A repeated DEVICE_READY, or PORT_READY for a ready port, is ignored.
    c.guest_ctrl(0, ctrl::DEVICE_READY, 1);
    c.guest_ctrl(1, ctrl::PORT_READY, 1);
    c.guest_ctrl(0, ctrl::PORT_READY, 1);
    assert_eq!((c.dev.device().pending_control(), c.dev.device().ctrl_dropped), (0, 0), "no second handshake");
    // An established port's PORT_OPEN goes ahead of a full control queue, even into an 8-byte buffer.
    let mut full = c.dev.snapshot().unwrap();
    full.ctrl_out = vec![ConsoleControl { id: 0, event: ctrl::DEVICE_ADD, value: 0 }; 64];
    c.dev.restore(&full, &c.ram).unwrap();
    c.dev.close_port(1);
    c.post_rx(2, 8);
    c.kick();
    assert_eq!((c.ctrl_in(), c.dev.device().pending_control()), (vec![(1, ctrl::PORT_OPEN, 0, vec![])], 64), "the EOF at once");
    c.dev.open_port(1);
    c.dev.close_port(1);
    c.dev.open_port(1);
    assert_eq!(c.dev.device().pending_control(), 65, "64 queued + 1 coalesced PORT_OPEN");
    let mut got = Vec::new();
    for n in [64, 1] {
        for _ in 0..n {
            c.post_rx(2, 64);
        }
        c.kick();
        got.extend(c.ctrl_in());
    }
    assert_eq!((got.len(), &got[0]), (65, &(1, ctrl::PORT_OPEN, 1, vec![])), "the latest open first, then the backlog");
    // Template checks: posted empty RX buffers are fine, a waiting TX chain is not.
    c.post_rx(0, 64);
    c.kick();
    assert!(c.dev.is_quiescent(&c.ram), "posted RX buffers and nothing else");
    let gpa = c.buf(8);
    c.qs[1].push(&mut c.ram, &[(gpa, 8, false)]);
    assert!(!c.dev.is_quiescent(&c.ram), "a guest TX chain is waiting");
    c.kick();
    assert!(!c.dev.is_quiescent(&c.ram), "its bytes are buffered");
    c.dev.drain_tx(0);
    c.kick();
    assert!(c.dev.is_quiescent(&c.ram));

    // Snapshot round trip; restore refuses impossible states before touching anything.
    c.dev.device_mut().push_rx(0, b"pending");
    let snap = c.dev.snapshot().unwrap();
    let mut copy = VirtioMmio::new(VirtioConsoleDevice::new(), 0);
    copy.restore(&snap, &c.ram).unwrap();
    assert_eq!(copy.snapshot().unwrap(), snap);
    assert!(!copy.device().is_quiescent());
    let refuse = |what: &str, edit: &dyn Fn(&mut VirtioConsoleSnapshot), ram: &GuestRam| {
        let mut bad = snap.clone();
        edit(&mut bad);
        let mut fresh = VirtioMmio::new(VirtioConsoleDevice::new(), 0);
        assert!(fresh.restore(&bad, ram).is_err(), "{what}");
        assert_eq!(fresh.snapshot().unwrap(), VirtioMmio::new(VirtioConsoleDevice::new(), 0).snapshot().unwrap(), "{what}: nothing installed");
    };
    let msg = |id, event, value| ConsoleControl { id, event, value };
    refuse("queue size 3", &|s| s.transport.queues[2].size = 3, &c.ram);
    refuse("rings outside RAM", &|s| s.transport.queues[2].used = RAM_BASE + RAM_MIN, &c.ram);
    refuse("DRIVER_OK without FEATURES_OK", &|s| s.transport.status &= !status::FEATURES_OK, &c.ram);
    refuse("a reserved status bit", &|s| s.transport.status |= 0x10, &c.ram);
    refuse("a driver-to-device event pending", &|s| s.ctrl_out = vec![msg(0, ctrl::DEVICE_READY, 1)], &c.ram);
    refuse("PORT_READY pending", &|s| s.ctrl_out = vec![msg(1, ctrl::PORT_READY, 1)], &c.ram);
    refuse("CONSOLE_PORT for port 1", &|s| s.ctrl_out = vec![msg(1, ctrl::CONSOLE_PORT, 1)], &c.ram);
    refuse("messages before DEVICE_READY", &|s| {
        (s.device_ready, s.pending_port_open, s.ctrl_out) = (false, [None; 2], vec![msg(0, ctrl::DEVICE_ADD, 0)]);
        s.ports.iter_mut().for_each(|p| p.guest_ready = false);
    }, &c.ram);
    refuse("a ready port without DEVICE_READY", &|s| s.device_ready = false, &c.ram);
    refuse("an owed PORT_OPEN not the host's side", &|s| s.pending_port_open[1] = Some(!s.ports[1].host_open), &c.ram);
    refuse("a handshake sent to a port not ready", &|s| s.ports[1].guest_ready = false, &c.ram);
    refuse("control state without MULTIPORT", &|s| s.transport.driver_features &= !VIRTIO_CONSOLE_F_MULTIPORT, &c.ram);
    refuse("a used index that is not the ring's", &|s| s.transport.queues[0].next_used += 1, &c.ram);
    c.ram.try_write_u16(c.qs[0].avail + 2, c.qs[0].avail_idx + 64).unwrap();
    refuse("avail index more than a ring ahead in the restored RAM", &|_| {}, &c.ram);
    c.ram.try_write_u16(c.qs[0].avail + 2, c.qs[0].avail_idx).unwrap();
    copy.restore(&snap, &c.ram).unwrap();

    // A reset ends the session: host bytes the guest had not taken go, both ports reopen.
    c.dev.close_port(1);
    c.dev.mmio_write(reg::STATUS, 4, 0);
    let d = c.dev.device();
    assert_eq!((d.rx_len(0), d.host_open(1), d.guest_open(1), d.pending_control()), (0, true, false, 0));

    // A single-port guest (Q0/Q1 only) still gets port 0; without MULTIPORT, port 1 and control stay idle.
    let mut one = Con::new(2, u64::MAX);
    one.guest_tx(1, b"early printk\n");
    assert_eq!(one.dev.drain_tx(0), b"early printk\n");
    let mut plain = Con::new(6, !VIRTIO_CONSOLE_F_MULTIPORT);
    plain.guest_tx(5, b"port 1");
    plain.guest_ctrl(0, ctrl::DEVICE_READY, 1);
    plain.guest_tx(1, b"port 0");
    assert_eq!((plain.dev.drain_tx(1), plain.qs[3].pop_used(&plain.ram), plain.dev.drain_tx(0)), (vec![], None, b"port 0".to_vec()));
}

#[test]
fn virtio_console_cost_within_budget_and_eof_ahead_of_a_control_flood() {
    let mut c = Con::with_rings(6, u64::MAX, 128);
    for _ in 0..6 {
        c.post_rx(2, 64);
    }
    c.guest_ctrl(0, ctrl::DEVICE_READY, 1);
    c.guest_ctrl(0, ctrl::PORT_READY, 1);
    c.guest_ctrl(1, ctrl::PORT_READY, 1);
    c.guest_ctrl(1, ctrl::PORT_OPEN, 1);
    let read = |c: &mut Con| core::iter::from_fn(|| c.qs[3].pop_used(&c.ram)).count();
    assert_eq!((c.ctrl_in().len(), read(&mut c)), (6, 4), "the handshake");
    assert!(c.dev.device().guest_open(1) && c.dev.device().host_open(1));

    // A 64-byte TX chain costs 129: 128 units take nothing, charge nothing
    // and keep the notify; 129 serve it exactly.
    c.put_tx(1, &[0x41; 64]);
    c.notify(1);
    assert_eq!((c.poll(128), c.dev.has_pending_notify(), c.qs[1].pop_used(&c.ram)), (0, true, None));
    assert_eq!(c.dev.device().tx_len(0), 0, "nothing taken");
    assert_eq!((c.poll(129), c.dev.drain_tx(0)), (129, vec![0x41; 64]));
    // RX writes what the budget covers: 130 units cover 191 bytes (128 + 191/64).
    assert_eq!(c.dev.push_rx(0, &[0x42; 300]), 300);
    c.post_rx(0, 512);
    c.notify(0);
    assert_eq!(c.poll(130), 130);
    assert_eq!((pop_bytes(&c.ram, &mut c.qs[0]).map(|b| b.len()), c.dev.device().rx_len(0)), (Some(191), 109));

    // An established port's EOF goes ahead of 70 control messages waiting
    // on Q3 (ignored repeats): a service with the budget for 32 chains
    // returns the EOF and reads 31; later services read at most 32 each.
    c.dev.close_port(1);
    c.post_rx(2, 8);
    for _ in 0..70 {
        c.put_tx(3, &ctrl_msg(0, ctrl::DEVICE_READY, 1));
    }
    c.notify(3);
    assert_eq!(c.poll(32 * chain_cost(0) + 127), 32 * chain_cost(0));
    assert_eq!((c.ctrl_in(), read(&mut c)), (vec![(1, ctrl::PORT_OPEN, 0, vec![])], 31), "the EOF first");
    assert!(c.dev.has_pending_notify(), "the rest of Q3 waits for the next service");
    let rest: Vec<usize> = (0..3).map(|_| (c.poll(u64::MAX), read(&mut c)).1).collect();
    assert_eq!((rest, c.dev.has_pending_notify(), c.dev.device().pending_control()), (vec![32, 7, 0], false, 0), "Q3 capped at 32");
}

#[test]
fn virtio_prepared_dma_counts_pages_from_an_unaligned_ram_base() {
    // Pages count from `GuestRam::base()`, so a reply stored through the
    // prepared path lands where a plain store puts it, across the page
    // boundary 4 KiB past that base.
    let base = RAM_BASE + 0x123;
    let mut prepared = GuestRam::new(base, RAM_MIN).unwrap();
    let mut plain = GuestRam::new(base, RAM_MIN).unwrap();
    let data: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8 + 1).collect();
    let gpa = base + 4096 - 100;
    prepare_range(&mut prepared, gpa, data.len() as u64).unwrap();
    store_prepared(&mut prepared, gpa, &data).unwrap();
    plain.write_bytes(gpa, &data).unwrap();
    let (mut got, mut want) = (vec![0u8; 8192], vec![0u8; 8192]);
    prepared.read_bytes(base, &mut got).unwrap();
    plain.read_bytes(base, &mut want).unwrap();
    assert!(got == want && got[3996..4296] == data[..], "the bytes land at gpa, nothing else changes");
    assert_eq!(store_prepared(&mut prepared, base + RAM_MIN - 8, &[0; 16]), Err(QueueError::Mem), "past the end of RAM");
}
