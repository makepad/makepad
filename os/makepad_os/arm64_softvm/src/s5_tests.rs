use crate::{
    dev::{chain_cost, fuse_wire::{op, u32_at, u64_at}, virtio_mmio::reg, virtio_test_driver::{bring_up, TestQueue}},
    s2_tests::{run_at, vm, words, HLT},
    test_asm::*,
    *,
};
use alloc::{boxed::Box, vec, vec::Vec};
use core::sync::atomic::AtomicBool;
use makepad_os_core::arm64::hmac_sha256;

#[test]
fn wfi_defers_unaffordable_console_tx_until_next_slice() {
    let mut vm = SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap();
    let mut queues = bring_up(&mut vm.bus.virtio_console, 2, RAM_BASE, 16);
    let payload = RAM_BASE + 0x8000;
    vm.ram.write_bytes(payload, &[0xa5; 64]).unwrap();
    let head = queues[1].push(&mut vm.ram, &[(payload, 64, false)]);
    vm.bus.virtio_console.mmio_write(reg::QUEUE_NOTIFY, 4, 1);
    vm.cpu.wfi = true;
    let stop = AtomicBool::new(false);

    assert_eq!(chain_cost(64), 129);
    assert_eq!(vm.run(128, &stop), StepOutcome::BudgetExhausted { retired: 0 });
    assert!(vm.cpu.wfi && vm.has_pending_virtio());
    assert_eq!(queues[1].pop_used(&vm.ram), None);
    assert_eq!(vm.bus.take_virtio_cost(), 0);

    // Include room to inspect the empty queues after completing the chain.
    assert_eq!(vm.run(258, &stop), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    assert!(!vm.has_pending_virtio());
    assert_eq!(queues[1].pop_used(&vm.ram), Some((head, 0)));
    assert_eq!(vm.bus.virtio_console.drain_tx(0), [0xa5; 64]);
    assert_eq!(vm.bus.take_virtio_cost(), 0);

    // Work serviced through the public IRQ hook is charged once on re-entry.
    queues[1].push(&mut vm.ram, &[(payload, 64, false)]);
    vm.bus.virtio_console.mmio_write(reg::QUEUE_NOTIFY, 4, 1);
    vm.sync_irqs();
    assert_eq!(vm.bus.virtio_console.drain_tx(0), [0xa5; 64]);
    vm.sync_irqs();
    vm.cpu.wfi = false;
    vm.cpu.pc = payload + 64;
    vm.ram.try_write_u32(vm.cpu.pc, HLT).unwrap();
    let template = vm.snapshot_template().unwrap().to_bytes_authenticated(&KEY);
    let template = TemplateSnapshot::from_bytes_authenticated(&template, &KEY, &vm.image_binding_hash).unwrap();
    let mut clone = SoftVm::from_template(&template, CowOverlayFs::empty(), entropy(1)).unwrap();
    let checkpoint = vm.snapshot_checkpoint().unwrap().to_bytes_authenticated(&KEY).unwrap();
    let checkpoint = SessionCheckpoint::from_bytes_authenticated(&checkpoint, &KEY, &vm.image_binding_hash).unwrap();
    let mut resumed = SoftVm::from_checkpoint(&checkpoint, CowOverlayFs::empty(), entropy(2)).unwrap();
    for v in [&mut vm, &mut clone, &mut resumed] {
        assert_eq!(v.bus.virtio_cost_pending, chain_cost(64));
        assert_eq!(v.run(129, &stop), StepOutcome::BudgetExhausted { retired: 0 });
        assert_eq!(v.bus.take_virtio_cost(), 0);
        assert_eq!(v.run(128, &stop), StepOutcome::Halted);
    }
}

const KEY: [u8; 32] = [0x73; 32];
const FS_RINGS: u64 = RAM_BASE + 0x10000;
const REQUEST: u64 = RAM_BASE + 0x30000;
const REPLY: u64 = RAM_BASE + 0x31000;

fn entropy(n: u8) -> Box<dyn EntropySource> { Box::new(SeededEntropy::new([n; 32])) }

struct Driver {
    q: TestQueue,
    unique: u64,
}

impl Driver {
    fn new(v: &mut SoftVm) -> Self {
        let q = bring_up(&mut v.bus.virtio_fs, 2, FS_RINGS, 16).pop().unwrap();
        v.sync_irqs();
        Self { q, unique: 0 }
    }
    fn post(&mut self, v: &mut SoftVm, opcode: u32, ino: u64, body: &[u8], reply: u64, cap: u32) {
        self.unique += 1;
        let mut req = vec![0; 40];
        req[..4].copy_from_slice(&((40 + body.len()) as u32).to_le_bytes());
        req[4..8].copy_from_slice(&opcode.to_le_bytes());
        req[8..16].copy_from_slice(&self.unique.to_le_bytes());
        req[16..24].copy_from_slice(&ino.to_le_bytes());
        req.extend_from_slice(body);
        v.ram.write_bytes(REQUEST, &req).unwrap();
        self.q.push(&mut v.ram, &[(REQUEST, req.len() as u32, false), (reply, cap, true)]);
    }
    fn call(&mut self, v: &mut SoftVm, opcode: u32, ino: u64, body: &[u8]) -> Vec<u8> {
        self.post(v, opcode, ino, body, REPLY, 4096);
        v.bus.virtio_fs.mmio_write(reg::QUEUE_NOTIFY, 4, 1);
        v.sync_irqs();
        let (_, n) = self.q.pop_used(&v.ram).expect("FUSE response");
        let mut bytes = vec![0; n as usize];
        v.ram.read_bytes(REPLY, &mut bytes).unwrap();
        assert_eq!((u32_at(&bytes, 0), u32_at(&bytes, 4), u64_at(&bytes, 8)), (n, 0, self.unique), "opcode {opcode}");
        bytes.split_off(16)
    }
    fn mount(&mut self, v: &mut SoftVm) {
        let body = [[7, 0, 0, 0], [31, 0, 0, 0], [0; 4], u32::MAX.to_le_bytes()].concat();
        assert_eq!(u32_at(&self.call(v, op::INIT, 0, &body), 0), 7);
    }
    fn create(&mut self, v: &mut SoftVm) -> (u64, u64) {
        let mut body = vec![0; 16];
        body[..4].copy_from_slice(&2u32.to_le_bytes());
        body[4..8].copy_from_slice(&0o644u32.to_le_bytes());
        body.extend_from_slice(b"file\0");
        let out = self.call(v, op::CREATE, 1, &body);
        (u64_at(&out, 0), u64_at(&out, 128))
    }
    fn write(&mut self, v: &mut SoftVm, ino: u64, fh: u64, data: &[u8]) {
        let mut body = io_body(fh, data.len());
        body.extend_from_slice(data);
        assert_eq!(u32_at(&self.call(v, op::WRITE, ino, &body), 0) as usize, data.len());
    }
}

fn io_body(fh: u64, n: usize) -> Vec<u8> {
    let mut body = vec![0; 40];
    body[..8].copy_from_slice(&fh.to_le_bytes());
    body[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    body
}

#[test]
fn template_snapshot_quiescence_gate_hmac_and_full_state_validation() {
    let mut v = vm();
    v.config.rng_seed = [99; 32];
    let mut d = Driver::new(&mut v);
    v.bus.virtio_fs.request_service();
    assert!(matches!(v.snapshot_template(), Err(SoftVmError::NotQuiescent("virtio-fs pending"))));
    v.sync_irqs();
    let mut noise = [0; 4096];
    entropy(3).fill_bytes(&mut noise);
    v.ram.write_bytes(RAM_BASE, &noise).unwrap();
    v.ram.write_bytes(RAM_BASE + PAGE_SIZE, &[4; 4096]).unwrap();
    let snap = v.snapshot_template().unwrap();
    let bytes = snap.to_bytes_authenticated(&KEY);
    assert_eq!(&bytes[96 + 16..96 + 48], &[0; 32]);
    let parse = |b: &[u8]| TemplateSnapshot::from_bytes_authenticated(b, &KEY, &[0; 32]);
    let decoded = parse(&bytes).unwrap();
    let restored = SoftVm::from_template(&decoded, CowOverlayFs::empty(), entropy(0)).unwrap();
    assert_eq!(restored.ram.read_page(0), &noise);
    assert_eq!(restored.ram.read_page(1), &[4; 4096]);
    assert!(TemplateSnapshot::from_bytes_authenticated(&bytes, &KEY, &[1; 32]).is_err());
    let state_end = 96 + u64_at(&bytes, 40) as usize;
    for offset in [0, 8, 24, 64, 96, state_end + 8, bytes.len() - 33, bytes.len() - 1] {
        let mut b = bytes.clone();
        b[offset] ^= 1;
        assert!(matches!(parse(&b), Err(SoftVmError::InvalidSnapshot("snapshot HMAC"))));
    }
    let reject = |off: usize, patch: &[u8], reason| {
        let mut b = bytes.clone();
        b[off..off + patch.len()].copy_from_slice(patch);
        let tag = b.len() - 32;
        let mac = hmac_sha256(&KEY, &b[..tag]);
        b[tag..].copy_from_slice(&mac);
        assert!(matches!(parse(&b), Err(SoftVmError::InvalidSnapshot(msg)) if msg == reason), "{reason}");
    };
    // Empty cmdline. CPU starts after the four config fields and their lengths.
    let el = 96 + 56 + 64 * 8 + 32 * 16 + 8 + 4 + 4;
    reject(el, &[3], "CPU state");
    let last_queue = state_end - 31;
    reject(last_queue, &3u16.to_le_bytes(), "virtio queue size");
    reject(last_queue + 3, &(RAM_BASE + RAM_MIN).to_le_bytes(), "virtio queue rings");
    reject(96 + 16, &[1], "serialized RNG seed");
    reject(state_end, &u32::MAX.to_le_bytes(), "page order");
    assert_eq!(u32_at(&bytes, state_end + 4), 4096, "incompressible page stored raw");
    let second = state_end + 8 + 4096;
    assert!(u32_at(&bytes, second + 4) < 4096);
    reject(second, &0u32.to_le_bytes(), "page order");
    reject(second + 4, &1u32.to_le_bytes(), "LZ4 page");
    assert!(SessionCheckpoint::from_bytes_authenticated(&bytes, &KEY, &[0; 32]).is_err());

    let bad_states: &[fn(&mut TemplateSnapshot)] = &[
        |s| s.cpu.sp_sel = 2,
        |s| { s.cpu.el = 0; s.cpu.sp_sel = 1; },
        |s| s.cpu.regs[31] = 9,
        |s| s.cpu.sp_el1 = 1,
        |s| s.cpu.daif = 1,
        |s| s.cpu.nzcv = 1,
        |s| s.cpu.fpcr = 1,
        |s| s.cpu.fpsr = 1 << 6,
        |s| s.cpu.tlb_gen = 0,
        |s| s.cpu.exclusive.active = true,
        |s| { s.cpu.insn_tick_rem = 8; s.timer.insn_tick_rem = 8; },
        |s| s.gic.bpr = 8,
        |s| s.uart.fbrd = 64,
        |s| s.virtio_console.ports[0].rx.push(1),
        |s| s.virtio_fs.notify_pending = true,
    ];
    for (i, corrupt) in bad_states.iter().enumerate() {
        let mut bad = snap.clone();
        corrupt(&mut bad);
        assert!(matches!(parse(&bad.to_bytes_authenticated(&KEY)), Err(SoftVmError::InvalidSnapshot(_))), "state mutation {i}");
    }

    let mut restricted = snap.clone();
    restricted.checkpoint_only = true;
    assert!(restricted.try_to_bytes_authenticated(&KEY).is_err());
    assert!(SoftVm::from_template(&restricted, CowOverlayFs::empty(), entropy(0)).is_err());

    let mut qs = bring_up(&mut v.bus.virtio_console, 2, FS_RINGS + 0x40000, 16);
    v.sync_irqs();
    qs[1].push(&mut v.ram, &[(REQUEST, 1, false)]);
    assert!(matches!(v.snapshot_template(), Err(SoftVmError::NotQuiescent("virtio-console not quiescent"))));
    v.bus.virtio_console.mmio_write(reg::QUEUE_NOTIFY, 4, 1);
    v.sync_irqs();
    assert!(matches!(v.snapshot_template(), Err(SoftVmError::NotQuiescent("virtio-console not quiescent"))));
    d.mount(&mut v);
    assert!(matches!(v.snapshot_template(), Err(SoftVmError::NotQuiescent("virtio-fs mounted"))));
}

fn mounted_session() -> (SoftVm, Driver, u64, u64, u64) {
    let mut v = vm();
    let mut d = Driver::new(&mut v);
    d.mount(&mut v);
    let (ino, fh) = d.create(&mut v);
    let dh = u64_at(&d.call(&mut v, op::OPENDIR, 1, &[0; 8]), 0);
    d.write(&mut v, ino, fh, b"before");
    let directory = d.call(&mut v, op::READDIRPLUS, 1, &io_body(dh, 1024));
    assert!(directory.windows(4).any(|s| s == b"file"));
    (v, d, ino, fh, dh)
}

#[test]
fn corrupt_guest_ring_indices_block_both_snapshot_kinds() {
    let mut v = vm();
    let console = bring_up(&mut v.bus.virtio_console, 2, RAM_BASE, 16);
    let fs = Driver::new(&mut v);
    for (index, corrupt) in [(console[1].avail + 2, console[1].size + 1), (fs.q.used + 2, 1)] {
        v.ram.try_write_u16(index, corrupt).unwrap();
        assert!(matches!(v.snapshot_template(), Err(SoftVmError::NotQuiescent("corrupt virtio queue"))));
        assert!(matches!(v.snapshot_checkpoint(), Err(SoftVmError::NotQuiescent("corrupt virtio queue"))));
        v.ram.try_write_u16(index, 0).unwrap();
    }
    v.snapshot_template().unwrap();
    v.snapshot_checkpoint().unwrap();
}

#[test]
fn template_rebinds_workspace_from_mounted_session() {
    let template = vm().snapshot_template().unwrap();
    let (source, _, ino, _, _) = mounted_session();
    let workspace = source.into_workspace();
    assert_eq!(workspace.total_open_count(), 2);
    assert!(workspace.lookup_count(ino) > 0);

    let mut v = SoftVm::from_template(&template, workspace, entropy(0)).unwrap();
    assert_eq!(v.workspace().total_open_count(), 0);
    assert_eq!(v.workspace().lookup_count(ino), 0);
    assert!(!v.workspace().refs_sweep_pending());
    let mut driver = Driver::new(&mut v);
    driver.mount(&mut v);
    assert_eq!(u64_at(&driver.call(&mut v, op::LOOKUP, 1, b"file\0"), 0), ino);
    let fh = u64_at(&driver.call(&mut v, op::OPEN, ino, &[0; 8]), 0);
    let cp = v.snapshot_checkpoint().unwrap();
    let mut restored = SoftVm::from_checkpoint(&cp, v.into_workspace(), entropy(1)).unwrap();
    assert_eq!(restored.workspace().total_open_count(), 1);
    assert_eq!(driver.call(&mut restored, op::READ, ino, &io_body(fh, 6)), b"before");
}

#[test]
fn session_checkpoint_fuse_inodes_and_overlay_binding() {
    let (mut v, mut d, ino, fh, dh) = mounted_session();
    let cp = v.snapshot_checkpoint().unwrap();
    let bytes = cp.to_bytes_authenticated(&KEY).unwrap();
    assert!(TemplateSnapshot::from_bytes_authenticated(&bytes, &KEY, cp.image_binding_hash()).is_err());
    let cp = SessionCheckpoint::from_bytes_authenticated(&bytes, &KEY, cp.image_binding_hash()).unwrap();
    assert_eq!(cp.fuse_state.open_files.len(), 2);
    let mut invalid_handle = cp.clone();
    invalid_handle.fuse_state.open_files[0].1.access_mode = 3;
    let bad = invalid_handle.to_bytes_authenticated(&KEY).unwrap();
    assert!(matches!(SessionCheckpoint::from_bytes_authenticated(&bad, &KEY, cp.image_binding_hash()),
        Err(SoftVmError::InvalidSnapshot("FUSE handle"))));
    let mut missing_inode = cp.clone();
    missing_inode.fuse_state.open_files[0].1.ino = u64::MAX;
    assert!(matches!(SoftVm::from_checkpoint(&missing_inode, v.into_workspace(), entropy(1)),
        Err(SoftVmError::InvalidSnapshot("virtio-fs session"))));
    assert!(matches!(SoftVm::from_checkpoint(&cp, CowOverlayFs::empty(), entropy(0)),
        Err(SoftVmError::InvalidSnapshot("overlay mismatch"))));
    // A separately constructed workspace with identical inode references and
    // contents satisfies the durable binding, including the directory cursor.
    let mut v = SoftVm::from_checkpoint(&cp, mounted_session().0.into_workspace(), entropy(1)).unwrap();
    assert_eq!(d.call(&mut v, op::READ, ino, &io_body(fh, 6)), b"before");
    d.write(&mut v, ino, fh, b"after!");
    assert_eq!(d.call(&mut v, op::READ, ino, &io_body(fh, 6)), b"after!");
    let mut next = io_body(dh, 1024);
    let handle = cp.fuse_state.open_files.iter().find(|(k, _)| *k == dh).unwrap();
    next[8..16].copy_from_slice(&(handle.1.next_cookie - 1).to_le_bytes());
    assert!(d.call(&mut v, op::READDIRPLUS, 1, &next).is_empty());
}

#[test]
fn checkpoint_identity_domains_and_disk_eligibility() {
    let provider = InMemoryBaseProvider::new(vec![]);
    let same_identity = provider.identity_hash();
    let fs = |p| CowOverlayFs::new(BaseMetaTree::default(), Box::new(p), OverlayLimits::default());
    let mut v = vm();
    v.set_workspace(fs(provider)).unwrap();
    let local = v.snapshot_checkpoint().unwrap();
    assert_eq!(local.to_bytes_authenticated(&KEY), Err(SoftVmError::InvalidSnapshot("base provider lacks durable identity")));
    let mut durable_vm = vm();
    durable_vm.set_workspace(fs(InMemoryBaseProvider::with_identity(vec![], same_identity))).unwrap();
    let cp = durable_vm.snapshot_checkpoint().unwrap();
    let disk = SessionCheckpoint::from_bytes_authenticated(&cp.to_bytes_authenticated(&KEY).unwrap(), &KEY, &[0; 32]).unwrap();
    assert_eq!(local.overlay_snapshot_id, disk.overlay_snapshot_id, "same digest bytes in both domains");
    let mut local_fs = v.into_workspace();
    let mut durable_fs = durable_vm.into_workspace();
    assert_eq!(local.check_workspace(&mut durable_fs), Err(SoftVmError::InvalidSnapshot("overlay mismatch")));
    assert_eq!(disk.check_workspace(&mut local_fs), Err(SoftVmError::InvalidSnapshot("base provider lacks durable identity")));
    assert_eq!(disk.check_workspace(&mut CowOverlayFs::empty()), Err(SoftVmError::InvalidSnapshot("overlay mismatch")));
    local.check_workspace(&mut local_fs).unwrap();
    disk.check_workspace(&mut durable_fs).unwrap();
    assert!(SoftVm::from_checkpoint(&local, fs(InMemoryBaseProvider::with_identity(vec![], same_identity)), entropy(0)).is_err());
    let v = SoftVm::from_checkpoint(&local, local_fs, entropy(0)).unwrap();
    assert!(SoftVm::from_checkpoint(&disk, v.into_workspace(), entropy(0)).is_err());
    SoftVm::from_checkpoint(&disk, durable_fs, entropy(0)).unwrap();
}

#[test]
fn snapshot_clones_diverge() {
    // The final valid PFN is distinct from the padding used for masked access.
    let mut v = SoftVm::new(SoftVmConfig::for_tests(RAM_MIN + PAGE_SIZE)).unwrap();
    v.ram.try_write_u32(RAM_BASE + RAM_MIN, 76).unwrap();
    words(&mut v, RAM_BASE, &[mrs(0, (3, 3, 2, 4, 0)), mrs(1, (3, 3, 2, 4, 1)), HLT]);
    let snap = v.snapshot_template().unwrap();
    let clone = |seed| SoftVm::from_template(&snap, CowOverlayFs::empty(), entropy(seed)).unwrap();
    let (mut a, mut b) = (clone(1), clone(2));
    for v in [&mut a, &mut b] {
        assert_eq!(v.ram.try_read_u32(RAM_BASE + RAM_MIN).unwrap(), 76);
        assert!(v.ram.try_read_u32(RAM_BASE + RAM_MIN + PAGE_SIZE).is_err());
        assert_eq!(v.run(256, &AtomicBool::new(false)), StepOutcome::Halted);
        assert_eq!(v.cpu.nzcv, 0);
    }
    assert_ne!(a.cpu.x(0), b.cpu.x(0));
    assert_ne!(a.cpu.x(1), b.cpu.x(1));
    a.ram.try_write_u32(RAM_BASE, 17).unwrap();
    assert_ne!(b.ram.try_read_u32(RAM_BASE).unwrap(), 17);
    b.ram.try_write_u32(RAM_BASE + 4, 23).unwrap();
    assert_ne!(a.ram.try_read_u32(RAM_BASE + 4).unwrap(), 23);
}

#[test]
fn image_binding_covers_framed_boot_inputs_and_only_commits_on_success() {
    let image = makepad_os_core::arm64::ImageHeader { code0: 0x1400_0010, text_offset: 0, image_size: 4096, flags: 2 }.encode();
    let initrd = b"abc";
    let args = "ro";
    let mut framed = b"MKPSVM-IMG-V2".to_vec();
    for bytes in [&image[..], initrd, args.as_bytes()] {
        framed.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        framed.extend_from_slice(bytes);
    }
    framed.extend_from_slice(b"DEVICE_SCHEMA_V2");
    let expected = makepad_os_core::ota::Sha256::digest(&framed);
    let mut v = vm();
    v.config.cmdline = args.into();
    v.load_linux_image(&image, Some(initrd)).unwrap();
    assert_eq!(v.image_binding_hash, expected);
    assert_ne!(expected, compute_image_binding_hash(&image, Some(b"ab"), "cro"));
    let result = v.load_linux_image_with(&image, None, |_| Err(SoftVmError::OutOfMemory));
    assert_eq!(result, Err(SoftVmError::OutOfMemory));
    assert_eq!(v.image_binding_hash, expected);
}

#[test]
fn smc_all_writers_dczva_casal_st1_and_virtio_fs_dma() {
    let mut v = vm();
    v.cpu.cpacr_el1 = 3 << 20;
    let target = RAM_BASE + 64;
    let old = mov_wide(Width::X, MoveWide::Movz, 10, 1, 0);
    let new = mov_wide(Width::X, MoveWide::Movz, 10, 7, 0);
    let warm = |v: &mut SoftVm| {
        words(v, target, &[old, HLT]);
        assert_eq!(run_at(v, target, 1024), StepOutcome::Halted);
        assert_eq!(v.cpu.x(10), 1);
    };
    // The writer falls through to the decoded line it just modified.
    words(&mut v, target - 4, &[sys(3, 7, 4, 1, 5)]);
    v.cpu.set_x(5, target);
    warm(&mut v);
    assert!(matches!(run_at(&mut v, target - 4, 512), StepOutcome::Trapped { ec: 0, pc, .. } if pc == target));
    words(&mut v, target - 4, &[cas(2, true, true, 1, 2, 5)]);
    v.cpu.set_w(1, old);
    v.cpu.set_w(2, new);
    warm(&mut v);
    assert_eq!(run_at(&mut v, target - 4, 512), StepOutcome::Halted);
    assert_eq!(v.cpu.x(10), 7, "CASAL");

    words(&mut v, target - 4, &[0x4c9f_70a0]); // ST1 {V0.16B},[X5],#16
    v.cpu.v[0] = u128::from(new) | (u128::from(HLT) << 32);
    warm(&mut v);
    assert_eq!(run_at(&mut v, target - 4, 512), StepOutcome::Halted);
    assert_eq!(v.cpu.x(10), 7, "ST1");

    let mut d = Driver::new(&mut v);
    d.mount(&mut v);
    let (ino, fh) = d.create(&mut v);
    d.write(&mut v, ino, fh, &new.to_le_bytes());
    // Separate reply header and data descriptors so only the file bytes
    // land at the very next guest instruction.
    let body = io_body(fh, 4);
    let mut req = vec![0; 40];
    req[..4].copy_from_slice(&80u32.to_le_bytes());
    req[4..8].copy_from_slice(&op::READ.to_le_bytes());
    req[8..16].copy_from_slice(&(d.unique + 1).to_le_bytes());
    req[16..24].copy_from_slice(&ino.to_le_bytes());
    req.extend_from_slice(&body);
    v.ram.write_bytes(REQUEST, &req).unwrap();
    d.q.push(&mut v.ram, &[(REQUEST, 80, false), (REPLY, 16, true), (target, 4, true)]);
    words(&mut v, target - 4, &[scaled(Transfer::StrW, 2, 1, 0)]);
    v.cpu.set_x(1, bus::VIRTIO_FS_BASE + reg::QUEUE_NOTIFY);
    v.cpu.set_x(2, 1);
    warm(&mut v);
    assert_eq!(run_at(&mut v, target - 4, 1024), StepOutcome::Halted);
    assert_eq!(d.q.pop_used(&v.ram).unwrap().1, 20);
    assert_eq!(v.cpu.x(10), 7, "FUSE READ DMA");
}
