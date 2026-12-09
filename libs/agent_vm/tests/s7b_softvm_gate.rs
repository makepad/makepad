#![forbid(unsafe_code)]
use makepad_agent_vm::{
    backend::{HostMemoryBudget, Isolation, SoftVmBackend, SoftVmLaunchConfig, VmState},
    proto::{encode_frame, AccelEventKind, AccelOpen, AccelTarget, Message, STREAM_ACCEL_BASE, STREAM_CONTROL},
    proxy::{EgressProxy, ProxyPolicy},
};
use makepad_os_arm64_softvm::{
    boot::{ALIGN_2M, KERNEL_PA},
    bus::{PL011_BASE, VIRTIO_CONSOLE_BASE},
    dev::{
        virtio_console::{ctrl, VIRTIO_CONSOLE_F_MULTIPORT},
        virtio_mmio::{reg, status, DESC_F_WRITE, QUEUE_MAX_SIZE},
    },
    test_asm::{self as a64, AddSub, Asm, MoveWide, Relative, Transfer, Width, WFI},
    CowOverlayFs, EntropySource, GuestRam, OverlayDiffEntry, SoftVm, SoftVmConfig, RAM_BASE, RAM_MIN,
};
use std::{fs, io::Read, path::PathBuf};
use std::sync::{mpsc, Arc};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const RINGS: u64 = RAM_BASE + 0x10000;
const RX_BYTES: u64 = RAM_BASE + 0x30000;
const TX_BYTES: u64 = RAM_BASE + 0x31000;
const BANNER: &[u8] = b"hvc0 ready\n";
const MATCH: &[u8] = b"needle from overlay\n";
const TIMEOUT: Duration = Duration::from_secs(5);

fn ring(queue: u16) -> u64 {
    RINGS + u64::from(queue) * 0x4000
}

// The linked data section holds ready-to-post descriptors. The AArch64 code
// programs the device, publishes the available indices, and consumes its replies.
fn descriptor(ram: &mut GuestRam, queue: u16, index: u16, addr: u64, len: usize, flags: u16) {
    let desc = ring(queue) + u64::from(index) * 16;
    ram.try_write_u64(desc, addr).unwrap();
    ram.try_write_u32(desc + 8, len.try_into().unwrap()).unwrap();
    ram.try_write_u16(desc + 12, flags).unwrap();
    ram.try_write_u16(ring(queue) + 0x1004 + 2 * u64::from(index), index).unwrap();
}

fn immediate(code: &mut Asm, reg: u8, value: u64) {
    code.emit(a64::mov_wide(Width::X, MoveWide::Movz, reg, value as u16, 0));
    for part in 1..4 {
        let bits = (value >> (16 * part)) as u16;
        if bits != 0 {
            code.emit(a64::mov_wide(Width::X, MoveWide::Movk, reg, bits, part));
        }
    }
}

fn store(code: &mut Asm, address: u64, op: Transfer, value: u64) {
    immediate(code, 1, address);
    immediate(code, 2, value);
    code.emit(a64::scaled(op, 2, 1, 0));
}

fn console_mmio(code: &mut Asm, register: u64, value: u64) {
    store(code, VIRTIO_CONSOLE_BASE + register, Transfer::StrW, value);
}

fn start_console(code: &mut Asm) {
    let mut device_status = status::ACKNOWLEDGE | status::DRIVER;
    console_mmio(code, reg::STATUS, device_status.into());
    for (select, features) in [(0, VIRTIO_CONSOLE_F_MULTIPORT), (1, 1)] {
        console_mmio(code, reg::DRIVER_FEATURES_SEL, select);
        console_mmio(code, reg::DRIVER_FEATURES, features);
    }
    device_status |= status::FEATURES_OK;
    console_mmio(code, reg::STATUS, device_status.into());
    for queue in [1, 3, 4, 5] {
        let address = ring(queue);
        console_mmio(code, reg::QUEUE_SEL, queue.into());
        console_mmio(code, reg::QUEUE_NUM, QUEUE_MAX_SIZE.into());
        console_mmio(code, reg::QUEUE_DESC_LOW, address);
        console_mmio(code, reg::QUEUE_DRIVER_LOW, address + 0x1000);
        console_mmio(code, reg::QUEUE_DEVICE_LOW, address + 0x2000);
        console_mmio(code, reg::QUEUE_READY, 1);
    }
    console_mmio(code, reg::STATUS, (device_status | status::DRIVER_OK).into());
}

fn publish(code: &mut Asm, queue: u16, count: u16) {
    store(code, ring(queue) + 0x1002, Transfer::Strh, count.into());
    console_mmio(code, reg::QUEUE_NOTIFY, queue.into());
}

fn wait_for_rx(code: &mut Asm, bytes: usize) {
    // The guest posts one byte per buffer, so used.idx measures the byte
    // stream independently of how the host groups or splits frames.
    immediate(code, 1, ring(4) + 0x2002);
    let waiting = code.label();
    code.bind(waiting).unwrap();
    code.emit(a64::scaled(Transfer::Ldrh, 2, 1, 0));
    code.emit(a64::add_imm(Width::W, AddSub::Subs, 31, 2, bytes.try_into().unwrap(), false));
    code.relative(Relative::Cond(3), waiting); // B.LO
}

fn frame(id: u32, message: Message) -> Vec<u8> {
    encode_frame(id, &message).unwrap()
}

fn mini_kernel(config: SoftVmConfig) -> (SoftVm, Vec<u8>) {
    let mut vm = SoftVm::new(config).unwrap();
    let mut overlay = CowOverlayFs::empty();
    let ino = overlay.create(1, "note.txt", 0o644, 0, 0, 0).unwrap().ino;
    overlay.write(ino, 0, MATCH, 0).unwrap();
    vm.set_workspace(overlay).unwrap();

    let id = STREAM_ACCEL_BASE;
    let grep = AccelOpen {
        tool: 2,
        cwd_ino: 1,
        args: vec!["-r".into(), "needle".into(), "note.txt".into()],
        targets: vec![AccelTarget { ino, display: "note.txt".into() }],
        stdin_is_tty: false,
        stdout_is_tty: false,
        stdin_is_pipe_or_file: false,
        locale: "C".into(),
        has_external_ignore_cfg: false,
        initial_credit: 0,
    };
    let seed = frame(STREAM_CONTROL, Message::ResumeSeed { entropy: [7; 64], epoch_ns: 7, generation: 1 });
    let fallback = frame(id + 1, Message::AccelEvent(AccelEventKind::Fallback));
    let out = frame(id, Message::AccelEvent(AccelEventKind::Stdout(MATCH.to_vec())));
    let done = frame(id, Message::AccelEvent(AccelEventKind::Done(0)));
    let seed_end = seed.len();
    let fallback_end = seed_end + fallback.len();
    let received = [seed, fallback, out, done].concat();
    assert!(received.len() <= usize::from(QUEUE_MAX_SIZE));
    for index in 0..received.len() {
        descriptor(&mut vm.ram, 4, index as u16, RX_BYTES + index as u64, 1, DESC_F_WRITE);
    }

    // Reuse a cancelled stream id. A second unsupported request returns
    // Fallback while the grep on the overlay waits for its first credit.
    let requests = [
        frame(STREAM_CONTROL, Message::ResumeAck { generation: 1, rng_ok: true, clock_ok: true }),
        frame(id, Message::AccelOpen(grep.clone())),
        frame(id, Message::AccelCancel),
        frame(id, Message::AccelOpen(grep.clone())),
        frame(id + 1, Message::AccelOpen(AccelOpen { locale: "unsupported".into(), ..grep })),
    ].concat();
    let credit = frame(id, Message::AccelCredit { bytes: MATCH.len() as u32 });
    let open = [1u32.to_le_bytes().as_slice(), &ctrl::PORT_OPEN.to_le_bytes(), &1u16.to_le_bytes()].concat();
    let mut addr = TX_BYTES;
    for (queue, index, bytes) in [(3, 0, open.as_slice()), (1, 0, BANNER), (5, 0, &requests), (5, 1, &credit)] {
        vm.ram.write_bytes(addr, bytes).unwrap();
        descriptor(&mut vm.ram, queue, index, addr, bytes.len(), 0);
        addr += bytes.len() as u64;
    }

    let mut code = Asm::new();
    start_console(&mut code);
    publish(&mut code, 3, 1);
    publish(&mut code, 1, 1);
    publish(&mut code, 4, received.len() as u16);
    wait_for_rx(&mut code, seed_end);
    publish(&mut code, 5, 1);
    wait_for_rx(&mut code, fallback_end);
    publish(&mut code, 5, 2);
    wait_for_rx(&mut code, received.len());

    // Echo the actual host-to-guest stream through PL011 for the host to compare.
    immediate(&mut code, 1, RX_BYTES);
    immediate(&mut code, 2, PL011_BASE);
    immediate(&mut code, 3, received.len() as u64);
    let echo = code.label();
    code.bind(echo).unwrap();
    code.emit(a64::unscaled(Transfer::Ldrb, 4, 1, 1, a64::Index::Post));
    code.emit(a64::scaled(Transfer::StrW, 4, 2, 0));
    code.emit(a64::add_imm(Width::X, AddSub::Subs, 3, 3, 1, false));
    code.relative(Relative::Cond(1), echo);
    code.emit(WFI);
    vm.ram.write_bytes(RAM_BASE, &code.finish(RAM_BASE).unwrap()).unwrap();
    (vm, received)
}

fn console_bytes(console: &mpsc::Receiver<Vec<u8>>, expected: &[u8]) {
    let mut bytes = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    while bytes.len() < expected.len() {
        bytes.extend(console.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("guest console output"));
    }
    assert_eq!(bytes, expected, "bytes the guest really received on port 1 or wrote to hvc0");
}

// Boot through the public Image loader. This tiny kernel reads the first
// byte of the initramfs from guest RAM, writes it to PL011 and enters WFI.
fn exercise_image_and_snapshots(config: SoftVmConfig, budget: &Arc<HostMemoryBudget>) {
    let mut code = Asm::new();
    immediate(&mut code, 1, KERNEL_PA + ALIGN_2M);
    code.emit(a64::scaled(Transfer::Ldrb, 2, 1, 0));
    immediate(&mut code, 1, PL011_BASE);
    code.emit(a64::scaled(Transfer::StrW, 2, 1, 0));
    code.emit(WFI);
    let mut image = vec![0u8; 64];
    image[..4].copy_from_slice(&0x1400_0010u32.to_le_bytes()); // B .+64
    image[24] = 2; // 4 KiB pages
    image[56..60].copy_from_slice(b"ARM\x64");
    image.extend(code.finish(KERNEL_PA + 64).unwrap());

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("makepad-softvm-boot-{}-{serial}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let root = Scratch(dir);
    let workspace = root.0.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("base"), b"original").unwrap();
    let kernel = root.0.join("Image");
    let initrd = root.0.join("initrd");
    fs::write(&kernel, &image).unwrap();
    fs::write(&initrd, b"T").unwrap();
    let cmdline = "console=ttyAMA0";
    let mut launch = SoftVmLaunchConfig { vm: config, kernel, initrd: Some(initrd), workspace: workspace.clone() };
    launch.vm.cmdline = cmdline.into();
    let mut boot = SoftVmBackend::start(launch, budget.clone()).unwrap();
    console_bytes(&boot.take_console().unwrap(), b"T");
    let template = boot.snapshot_template().unwrap();
    assert!(template.cpu.wfi);
    assert_eq!(template.image_binding_hash, makepad_os_arm64_softvm::compute_image_binding_hash(&image, Some(b"T"), cmdline));
    drop(boot);

    let clone = SoftVmBackend::from_template(&template, &workspace, budget.clone()).unwrap();
    let checkpoint = clone.snapshot_checkpoint().unwrap();
    assert!(clone.diff().unwrap().is_empty());
    drop(clone);
    let mut resumed = SoftVmBackend::from_checkpoint(&checkpoint, &workspace, budget.clone()).unwrap();
    assert_eq!(resumed.snapshot_checkpoint().unwrap().overlay_snapshot_id, checkpoint.overlay_snapshot_id);
    resumed.stop_force();
    assert!(resumed.apply_reviewed(&workspace, &[]).unwrap().applied.is_empty());
    #[cfg(unix)]
    {
        let moved = root.0.join("original-workspace");
        fs::rename(&workspace, &moved).unwrap();
        fs::create_dir(&workspace).unwrap();
        assert!(resumed.apply_reviewed(&workspace, &[]).is_err(), "apply stays bound to the scanned directory");
        fs::remove_dir(&workspace).unwrap();
        fs::rename(moved, &workspace).unwrap();
    }
    drop(resumed);

    fs::write(workspace.join("base"), b"changed size and content").unwrap();
    let stale = SoftVmBackend::from_checkpoint(&checkpoint, &workspace, budget.clone());
    assert!(stale.err().expect("changed base must refuse checkpoint restore").to_string().contains("overlay mismatch"));
    assert_eq!(budget.used_bytes(), 0, "failed restore released its reservation");
}

#[test]
fn agent_vm_softvm_backend_lifecycle_accel_and_stop_force() {
    assert_eq!(Isolation::SoftVm.badge(), "[PURE-RUST SOFT VM]");
    let config = SoftVmConfig::for_tests(RAM_MIN);
    let needed = HostMemoryBudget::required_bytes(&config).unwrap();
    assert!(needed > config.ram_bytes, "code cache is reserved as well as RAM");
    let budget = Arc::new(HostMemoryBudget::new(needed));
    exercise_image_and_snapshots(config.clone(), &budget);
    let (vm, transcript) = mini_kernel(config.clone());
    let mut backend = SoftVmBackend::start_with_vm(vm, budget.clone()).unwrap();
    assert_eq!(backend.isolation(), Isolation::SoftVm);
    assert_eq!(budget.used_bytes(), needed);
    assert!(SoftVmBackend::start_with_vm(SoftVm::new(config.clone()).unwrap(), budget.clone()).is_err());
    let console = backend.take_console().unwrap();
    console_bytes(&console, BANNER);
    assert_eq!(backend.state(), VmState::Running);
    let proxy = Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
    let session = backend.start_session(proxy, Arc::new(|| {})).unwrap();
    assert!(session.awaiting_resume());
    session.send_resume_seed([7; 64], 7, 1).unwrap();
    console_bytes(&console, &transcript);
    assert!(!session.awaiting_resume(), "the guest's matching acknowledgement opened the gate");
    assert!(matches!(backend.diff().unwrap().as_slice(), [OverlayDiffEntry::AddedFile { path, .. }] if path == "note.txt"));
    assert!(backend.snapshot_checkpoint().is_ok(), "checkpoint from the running worker");
    let stop = backend.stop_force();
    assert!(stop < Duration::from_millis(100), "WFI stop took {stop:?}");
    assert_eq!(backend.state(), VmState::Stopped);
    assert_eq!(budget.used_bytes(), needed, "the stopped board still owns its reservation");
    assert_eq!(backend.diff().unwrap().len(), 1, "clean stop retained the overlay");
    backend.rollback().unwrap();
    assert!(backend.diff().unwrap().is_empty());
    drop(backend);
    assert_eq!(budget.used_bytes(), 0, "dropping the retained board releases its reservation");

    // Let the host observe a guest that has entered a busy branch loop.
    // This stop needs the run slice's atomic check, not the WFI wakeup.
    let mut spin = Asm::new();
    store(&mut spin, PL011_BASE, Transfer::StrW, b'R'.into());
    let forever = spin.label();
    spin.bind(forever).unwrap();
    spin.relative(Relative::B, forever);
    let mut vm = SoftVm::new(config.clone()).unwrap();
    vm.ram.write_bytes(RAM_BASE, &spin.finish(RAM_BASE).unwrap()).unwrap();
    let mut busy = SoftVmBackend::start_with_vm(vm, budget.clone()).unwrap();
    console_bytes(&busy.take_console().unwrap(), b"R");
    let stop = busy.stop_force();
    assert!(stop < Duration::from_millis(100), "busy guest stop took {stop:?}");
    drop(busy);

    struct PanickingEntropy;
    impl EntropySource for PanickingEntropy {
        fn fill_bytes(&mut self, _: &mut [u8]) -> bool {
            panic!("test entropy fault while servicing guest RNDR")
        }
    }
    let mut vm = SoftVm::new_with_entropy(config, Box::new(PanickingEntropy)).unwrap();
    vm.ram.write_bytes(RAM_BASE, &a64::mrs(0, (3, 3, 2, 4, 0)).to_le_bytes()).unwrap();
    let mut broken = SoftVmBackend::start_with_vm(vm, budget.clone()).unwrap();
    let mut pipe = broken.take_transport().unwrap();
    let (closed, observed) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        closed.send(pipe.reader.read(&mut [0])).unwrap();
    });
    let read = observed.recv_timeout(TIMEOUT).expect("panic closes the port without stop_force");
    assert_eq!(read.unwrap(), 0);
    reader.join().unwrap();
    broken.stop_force();
    assert!(matches!(broken.state(), VmState::Error(_)), "panic is visible after joining");
    assert_eq!(budget.used_bytes(), 0, "unwinding released the lease");
}
