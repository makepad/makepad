#![forbid(unsafe_code)]

use super::*;
use image_loader::BootImage;
use makepad_os_core::{arm64, dtb::DtbView, pool_wire::{FrontStatus, LaunchVerdict, MissReason, WireError}};

const PROFILE: &str = "[jit-boot] makepad-wm: PoolV2 launch ready (17 slots, 4 frames) in 165 ms\r\n\
    [boot-prof] jit-phases: probe=100ms pool_link=65ms total=6000ms\r\n\
    [boot-prof] jit-warm: installed=17 compiled=0 demand_compiles=0 o2_done=1\r\n\
    [jit-boot] makepad-wm first frame 6000 ms after the probe began (17 fns installed)\n";

#[test]
fn warm_gate_requires_a_verdict_even_with_pool_timings() {
    let sink = SerialSink::default();
    for chunk in PROFILE.as_bytes().chunks(7) { sink.push(chunk); }
    let metrics = sink.metrics();
    assert_eq!(metrics.pool_link_ms, Some(65));
    assert_eq!(metrics.frame1_ms, Some(6000));
    assert_eq!(metrics.hydration_ms, None);
    assert!(!metrics.ready(ExpectLaunch::Strict) && !metrics.warm_hit);
    assert!(metrics.check(Some(6), ExpectLaunch::Strict).is_err());
    assert_eq!(metrics.check(Some(6), ExpectLaunch::Any), Ok(()));
    assert!(metrics.check(Some(5), ExpectLaunch::Any).is_err());
    sink.push(HIT.as_bytes());
    sink.push(b"\r\n");
    assert_eq!(sink.metrics().check(Some(6), ExpectLaunch::Strict), Ok(()));
    sink.push(b"[jit-boot] makepad-wm: front requested (Some(Slot(77)))\n");
    assert_eq!(sink.metrics().missing_slots, 1);
    assert!(sink.metrics().check(Some(6), ExpectLaunch::Strict).is_err());
}

const HIT: &str = "relax-pool-launch v1 hit gen=9 required=17 linked=17 missing=0 compiled=0 \
    demand=0 urgent=0 front=ready first_present_us=0 elapsed_us=0";

fn boot_log(log: &str) -> BootMetrics {
    let serial = SerialSink::default();
    for chunk in log.as_bytes().chunks(7) { serial.push(chunk); }
    serial.finish()
}

#[test]
fn zero_duration_is_measured_without_background_hydration() {
    let profile = boot_log(&PROFILE.replace("65ms", "0ms").replace("6000", "0"));
    assert_eq!(profile.launch, None);
    assert_eq!(profile.pool_link_ms, Some(0));
    assert_eq!(profile.check(Some(0), ExpectLaunch::Any), Ok(()));
    assert!(profile.check(Some(0), ExpectLaunch::Strict).is_err());

    for front in [FrontStatus::NotNeeded, FrontStatus::Pending, FrontStatus::Ready] {
        let line = HIT.replace("ready", front.as_str());
        let m = boot_log(&format!("[jit-boot] {line}\r\n"));
        assert_eq!(m.launch, Some(Ok(LaunchVerdict {
            version: 1, miss: None, generation: 9, required: 17, linked: 17, missing: 0,
            compiled: 0, demand: 0, urgent: 0, front, first_present_us: Some(0), elapsed_us: 0,
        })));
        assert!(m.ready(ExpectLaunch::Strict) && m.warm_hit);
        assert_eq!(m.check(Some(0), ExpectLaunch::Strict), Ok(()));
    }
}

#[test]
fn first_present_deadline_uses_exact_pool_time_even_with_profile_frames() {
    for (time, pass) in [("0", true), ("6000000", true), ("6000001", false), ("-", false)] {
        let line = HIT.replace("present_us=0", &format!("present_us={time}"));
        for log in [format!("{PROFILE}{line}"), format!("{line}\n{PROFILE}")] {
            let m = boot_log(&log);
            assert_eq!(m.check(Some(6), ExpectLaunch::Strict).is_ok(), pass, "{line}");
            assert_eq!(m.check(Some(6), ExpectLaunch::Any).is_ok(), pass, "{line}");
            assert_eq!(m.check(None, ExpectLaunch::Strict), Ok(()));
        }
    }
}

#[test]
fn fast_fallback_and_partial_launches_never_pass_strict_warm() {
    for reason in [MissReason::ColdStore, MissReason::SealMismatch, MissReason::TargetMismatch, MissReason::MissingRequired] {
        let line = HIT.replace("hit", &format!("miss={}", reason.as_str())).replace("present_us=0", "present_us=1");
        let m = boot_log(&format!("{PROFILE}{line}"));
        assert_eq!(m.launch.unwrap().unwrap().miss, Some(reason));
        assert!(m.check(Some(6), ExpectLaunch::Strict).unwrap_err().contains(reason.as_str()));
        assert_eq!(m.check(Some(6), ExpectLaunch::Any), Ok(()));
    }
    for (from, to) in [
        ("hit", "miss=cold-store"), ("gen=9", "gen=0"), ("linked=17", "linked=16"),
        ("linked=17", "linked=18"), ("missing=0", "missing=1"), ("compiled=0", "compiled=1"),
        ("demand=0", "demand=1"), ("urgent=0", "urgent=1"), ("front=ready", "front=failed"),
    ] {
        let line = HIT.replace(from, to);
        for log in [line.clone(), format!("{HIT}\n{line}\n{PROFILE}{HIT}")] {
            let m = boot_log(&log);
            assert_eq!(m.launch, Some(Ok(LaunchVerdict::parse(&line).unwrap())));
            assert!(m.ready(ExpectLaunch::Strict) && !m.warm_hit, "{line}");
            assert!(m.check(Some(6), ExpectLaunch::Strict).is_err(), "{line}");
            assert!(m.check(None, ExpectLaunch::Strict).is_err(), "{line}");
        }
    }
}

#[test]
fn stored_launches_may_link_on_demand_and_nothing_else() {
    let linked = HIT.replace("demand=0", "demand=5");
    let waits = "[boot-prof] jit-warm: compiled=0 demand_compiles=5";
    for log in [HIT.to_string(), linked.clone(), format!("{PROFILE}{waits}\n{linked}"), format!("{linked}\n{HIT}")] {
        let m = boot_log(&log);
        assert!(m.ready(ExpectLaunch::Stored));
        assert_eq!(m.check(Some(0), ExpectLaunch::Stored), Ok(()), "{log}");
        assert_eq!(m.check(None, ExpectLaunch::Strict).is_ok(), log == HIT, "{log}");
    }
    let late = boot_log(&linked.replace("present_us=0", "present_us=6000001"));
    assert!(late.check(Some(6), ExpectLaunch::Stored).unwrap_err().contains("limit 6 s"));
    // Without a verdict the run goes on, to its deadline.
    let silent = boot_log(&format!("{PROFILE}{waits}"));
    assert!(!silent.ready(ExpectLaunch::Stored) && silent.check(None, ExpectLaunch::Stored).is_err());
    for (from, to) in [
        ("hit", "miss=cold-store"), ("gen=9", "gen=0"), ("linked=17", "linked=16"), ("missing=0", "missing=1"),
        ("compiled=0", "compiled=1"), ("urgent=0", "urgent=1"), ("front=ready", "front=failed"), ("v1", "v2"),
    ] {
        // (a front that fails after a launch that linked on demand, too)
        let bad = linked.replace(from, to);
        for log in [bad.clone(), format!("{linked}\n{bad}\n{linked}"), format!("{HIT}\n{bad}\n{HIT}")] {
            assert!(boot_log(&log).check(None, ExpectLaunch::Stored).is_err(), "{log}");
        }
    }
    for failure in ["[boot-prof] jit-warm: compiled=1 demand_compiles=1", "[jit-boot] makepad-wm: front requested (Some(Slot(77)))",
        "[jit-boot] makepad-wm: cold boot 3 ms after the probe began"] {
        assert!(boot_log(&format!("{linked}\n{failure}")).check(None, ExpectLaunch::Stored).is_err(), "{failure}");
    }
}

#[test]
fn invalid_pool_logs_cannot_fall_back_to_a_profile_or_a_later_hit() {
    for bad in [
        "relax-pool-launch".to_string(), HIT.replace(" v1", "v1"), HIT.replace("v1", "v2"),
        HIT.replace(" elapsed_us=0", ""), HIT.replace("elapsed_us=0", "elapsed_us=18446744073709551616"),
        HIT.replace("required=17 linked=17", "linked=17 required=17"), HIT.replace("gen=9", "gen=-1"),
        HIT.replace("hit", "miss=unknown"), HIT.replace("ready", "unknown"), format!("{HIT} extra"),
    ] {
        for log in [format!("{PROFILE}{bad}"), format!("{bad}\n{PROFILE}{HIT}")] {
            let m = boot_log(&log);
            assert!(matches!(m.launch, Some(Err(_))), "{bad}");
            assert!(m.ready(ExpectLaunch::Strict) && !m.warm_hit);
            assert!(m.check(Some(6), ExpectLaunch::Strict).is_err());
            assert!(m.check(None, ExpectLaunch::Strict).is_err());
        }
    }
    assert_eq!(boot_log(&HIT.replace("v1", "v2")).launch, Some(Err(WireError::BadVersion { found: 2 })));
}

#[test]
fn explicit_failures_survive_mixed_logs() {
    for failure in [
        "[FAIL] jit-boot: wm background hydration failed",
        "[FAIL] jit-boot: makepad-wm front restore failed (source changed)",
        "[jit-boot] makepad-wm: PoolV2 launch refused: no generation; cold boot",
        "[jit-boot] makepad-wm: cold boot 3 ms after the probe began",
        "[jit-boot] makepad-wm: front requested (Some(Slot(77)))",
        "[boot-prof] jit-warm: compiled=1 demand_compiles=0",
        "[boot-prof] jit-warm: compiled=0 demand_compiles=10",
        "[boot-prof] missing_slots=2",
    ] {
        for log in [format!("{HIT}\n{failure}"), format!("{failure}\n{HIT}")] {
            let m = boot_log(&log);
            assert!(!m.warm_hit, "{log}");
            assert!(m.check(Some(6), ExpectLaunch::Strict).is_err(), "{log}");
        }
    }
}

#[test]
fn input_ring_backpressure_and_fifo() {
    let ring = InputSink::default();
    let event = |i| VirtioInputEvent::new(2, 8, i);
    for pass in 0..2 {
        let n = ring.0.slots.len() as i32;
        for i in 0..n { ring.try_push(event(pass - i)).unwrap(); }
        assert_eq!(ring.try_push(event(999)), Err(event(999)));
        for i in 0..n { assert_eq!(ring.pop(), Some(event(pass - i))); }
        assert_eq!(ring.pop(), None);
    }
}

fn arm_image() -> Vec<u8> {
    let mut image = arm64::ImageHeader {
        code0: arm64::branch_to(64), text_offset: 0, image_size: 0x300000, flags: arm64::IMAGE_FLAGS_4K_ANYWHERE,
    }.encode().to_vec();
    image.extend_from_slice(&0xd503207fu32.to_le_bytes());
    image
}

#[test]
fn arm_handoff_preserves_bss_and_describes_devices() {
    let config = VmRunConfig { arch: VmArch::Aarch64, cpus: 4, mem_mb: 8, app_override: Some("wm".into()), ..Default::default() };
    let mut image = BootImage {
        jit: b"jit".to_vec(), bootargs: "quiet app=dso".into(), ..BootImage::new(arm_image())
    };
    let mut mem = GuestMemory::new();
    mem.add_slot(ARM_RAM, Box::new(vec![0; 8 << 20])).unwrap();
    let boot = image.arm_boot(&mut mem, &config, 8 << 20).unwrap();
    assert_eq!(boot.entry, ARM_RAM);
    assert_eq!(boot.arg, ARM_RAM + (4 << 20));
    let tree = DtbView::parse(mem.slice(boot.arg, 65536).unwrap()).unwrap();
    assert_eq!(tree.memory_regions().total_bytes(), 8 << 20);
    assert_eq!(tree.chosen_bootargs(), Some("quiet app=wm"));
    let (start, end) = tree.chosen_initrd().unwrap();
    assert_eq!(mem.slice(start, end - start).unwrap(), b"jit");
    let mut ids = [u64::MAX; 4];
    assert_eq!(tree.collect_cpu_mpidrs(&mut ids), 4);
    assert_eq!(ids, [0, 1, 2, 3]);
    let gic = tree.find_by_compatible("arm,gic-v3").unwrap();
    assert_eq!(gic.reg(0), Some((GICD, 65536)));
    assert_eq!(gic.reg(1), Some((GICR, 4 * 0x20000)));
    assert_eq!(tree.find_simple_framebuffer().unwrap().phys_base, FB_PHYS);
    let net = tree.find_by_compatible("virtio,mmio").unwrap();
    assert_eq!(tree.interrupts(&net).next().unwrap().gic_intid(), Some(38));
    image.kernel[16..24].fill(0xff);
    assert!(image.arm_boot(&mut mem, &config, 8 << 20).is_err());

    // Exercise the real linked image even on hosts that cannot execute it.
    if let Some(kernel) = std::env::var_os("MAKEPAD_VM_VIRT_KERNEL") {
        let len = 32 << 20;
        let mut mem = GuestMemory::new();
        mem.add_slot(ARM_RAM, Box::new(vec![0; len])).unwrap();
        let mut image = BootImage::direct(Path::new(&kernel), None, None, len).unwrap();
        image.jit = b"resident".to_vec();
        let boot = image.arm_boot(&mut mem, &VmRunConfig { mem_mb: 32, ..config }, len).unwrap();
        let tree = DtbView::parse(mem.slice(boot.arg, 65536).unwrap()).unwrap();
        let (start, end) = tree.chosen_initrd().unwrap();
        assert!(start > boot.arg);
        assert_eq!(mem.slice(start, end - start).unwrap(), b"resident");
        assert_eq!(tree.chosen_bootargs(), Some("app=wm"));
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn tiny_elf(code: &[u8]) -> Vec<u8> {
    use makepad_os_core::{abi::VA_KERNEL_BASE, elf::*};
    let mut elf = vec![0u8; 4096];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [(16, ET_EXEC), (18, EM_X86_64), (52, 64), (54, 56), (56, 1)] {
        elf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [(20, 1), (64, PT_LOAD), (68, PF_R | PF_X)] {
        elf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [(24, VA_KERNEL_BASE), (32, 64), (72, 4096), (80, VA_KERNEL_BASE),
        (96, code.len() as u64), (104, 4096), (112, 4096)]
    {
        elf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    elf.extend_from_slice(code);
    elf
}

#[cfg(target_os = "linux")]
#[test]
fn hv_boot_smoke() {
    if std::env::var_os("MAKEPAD_REQUIRE_KVM").is_none()
        && std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_err()
    {
        eprintln!("KVM unavailable, no hardware smoke");
        return;
    }
    #[cfg(target_arch = "x86_64")]
    let kernel = tiny_elf(&[
        0x66, 0xba, 0xf8, 0x03, // mov dx, COM1
        0xb0, b'O', 0xee, 0xb0, b'K', 0xee, // out dx, al
        0xb0, 0x10, 0xe6, 0xf4, 0xf4, // successful debug exit, hlt
    ]);
    #[cfg(target_arch = "aarch64")]
    let kernel = {
        let mut kernel = arm_image();
        let code: [u32; 8] = [
            0xd2a1_2001,                        // mov x1, #0x09000000
            0x5280_09e0, 0x3900_0020,           // mov w0, #'O' / strb w0, [x1]
            0x5280_0960, 0x3900_0020,           // mov w0, #'K' / strb w0, [x1]
            0x5280_0100, 0x72b0_8000, 0xd400_0002, // PSCI SYSTEM_OFF via hvc #0
        ];
        kernel.truncate(64);
        kernel.extend(code.into_iter().flat_map(u32::to_le_bytes));
        kernel
    };
    let image = BootImage::new(kernel);
    let config = VmRunConfig { cpus: 2, mem_mb: 8, headless: true, timeout_secs: 1, ..Default::default() };
    let session = VmSession::with_backend(config, image, kvm_linux::Kvm::new(2).unwrap()).unwrap();
    let serial = session.serial.clone();
    session.wait().unwrap();
    assert_eq!(serial.bytes(), b"OK");
    #[cfg(target_arch = "x86_64")]
    if let Some(kernel) = std::env::var_os("MAKEPAD_VM_SELFTEST_KERNEL") {
        let config = VmRunConfig { cpus: 4, mem_mb: 256, headless: true, timeout_secs: 15, ..Default::default() };
        let disk = Temp::new("kvm-blk", &[]);
        std::fs::OpenOptions::new().write(true).open(&disk.0).unwrap().set_len(64 << 20).unwrap();
        for check in ["virtio_blk_store_write_ok", "virtio_blk_store_cold_boot_persistence_ok"] {
            let session = VmSession::direct(config.clone(), Path::new(&kernel), Some(&disk.0), None).unwrap();
            let serial = session.serial.clone();
            let result = session.wait();
            let log = String::from_utf8_lossy(&serial.bytes()).into_owned();
            eprintln!("{log}");
            result.unwrap();
            assert!(log.contains(&format!("[PASS] {check}")));
            assert!(log.contains("[boot] epoch 0 self-tests passed"));
        }
    }
}

pub(crate) struct Temp(pub(crate) PathBuf);

impl Temp {
    pub(crate) fn new(name: &str, data: &[u8]) -> Self {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("vm-runner-{}-{name}", std::process::id()));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let temp = Self(path);
        file.write_all(data).unwrap();
        temp
    }
}

impl Drop for Temp {
    fn drop(&mut self) { std::fs::remove_file(&self.0).unwrap(); }
}

fn jit_container() -> Vec<u8> {
    use makepad_os_core::{lz4_boot::*, ota::Sha256};
    let raw = b"ELFELFELFELFELFELFELFELFELFELFELFELFEND!!";
    // Three literal bytes, 33 bytes copied at distance 3, five final literals.
    let compressed = b"\x3fELF\x03\x00\x0e\x50END!!";
    let header = Lz4BootHeader {
        version: MKPLZ4_VERSION, flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
        block_size: MKPLZ4_DEFAULT_BLOCK_SIZE, block_count: 1,
        uncompressed_len: raw.len() as u64, payload_sha256: Sha256::digest(raw),
    };
    let mut bytes = [0; MKPLZ4_HEADER_LEN];
    header.write_to(&mut bytes);
    let entry = encode_block_entry(compressed.len() as u32, raw.len() as u32, crc32_ieee(compressed));
    [bytes.as_slice(), &entry, compressed].concat()
}

#[test]
fn direct_kernel_disk_and_checked_jit() {
    let image = arm_image();
    let kernel = Temp::new("Image", &image);
    let disk = Temp::new("disk", &[0; 512]);
    let jit = Temp::new("jit", &jit_container());
    let load = || BootImage::direct(&kernel.0, Some(&disk.0), Some(&jit.0), 8192);
    let boot = load().unwrap();
    assert_eq!(boot.kernel, image);
    assert_eq!(boot.disk.unwrap().metadata().unwrap().len(), 512);
    assert_eq!(boot.jit, format!("{}END!!", "ELF".repeat(12)).as_bytes());
    let mut damaged = jit_container();
    *damaged.last_mut().unwrap() ^= 1;
    std::fs::write(&jit.0, damaged).unwrap();
    assert!(load().is_err());
    std::fs::write(&jit.0, b"raw").unwrap();
    assert_eq!(load().unwrap().jit, b"raw");
    assert!(BootImage::direct(&kernel.0, None, None, image.len() - 1).is_err());
}

fn unified_image(slot: makepad_os_core::mkpos_img::Slot) -> Vec<u8> {
    use makepad_os_core::{abi::BootArch, gpt::*, hal::HalError, mkpos_img::BootConfig};
    struct Disk(Vec<u8>);
    impl LbaWrite for Disk {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0[lba as usize * 512..][..buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    let config = BootConfig {
        arch: BootArch::Aarch64, active_slot: slot, default_app: "wm", target_tag: "aarch64",
        bootargs: "quiet", next_picker: false,
    }.toml().unwrap();
    let kernel = arm_image();
    let jit = jit_container();
    let files: [(&str, &[u8]); 4] = [
        ("/boot/makepados.toml", config.as_bytes()),
        ("/boot/kernel-aarch64", &kernel),
        ("/boot/kernel-aarch64.prev", b"previous"),
        ("/boot/makepad-jit-aarch64.elf.lz4", &jit),
    ];
    let end = 64 + fs_exfat::format::volume_size(&files).unwrap() / 512;
    let ns = NsGeometry { lba_count: end + 64, lba_shift: 9 };
    let mut disk = Disk(vec![0; ns.lba_count as usize * 512]);
    let entries = [
        GptEntry { type_guid: [1; 16], unique_guid: [2; 16], first_lba: 34, last_lba: 63, attrs: 0 },
        GptEntry { type_guid: [3; 16], unique_guid: [4; 16], first_lba: 64, last_lba: end - 1, attrs: 0 },
    ];
    write_named_table(&mut disk, &ns, [5; 16], &entries, &["EFI", "MAKEPADOS"]).unwrap();
    let vol = &mut disk.0[64 * 512..end as usize * 512];
    fs_exfat::format::format(&files, 64, |offset, bytes| {
        vol[offset as usize..][..bytes.len()].copy_from_slice(bytes);
        Ok(())
    }).unwrap();
    disk.0
}

#[test]
fn gpt_exfat_loads_partition_two_but_attaches_whole_disk() {
    use makepad_os_core::mkpos_img::Slot;
    let mut bytes = unified_image(Slot::A);
    let disk = Temp::new("test.mkpos.img", &bytes);
    let load = |arch| BootImage::open(&disk.0, arch, 8 << 20);
    let boot = load(VmArch::Aarch64).unwrap();
    assert_eq!(boot.app.as_deref(), Some("wm"));
    assert_eq!(boot.bootargs, "quiet");
    assert_eq!(boot.slot, Slot::A);
    assert_eq!(boot.kernel, arm_image());
    assert_eq!(boot.jit, format!("{}END!!", "ELF".repeat(12)).as_bytes());
    assert_eq!(boot.disk.unwrap().metadata().unwrap().len(), bytes.len() as u64);
    assert!(load(VmArch::X86_64).is_err());
    std::fs::write(&disk.0, unified_image(Slot::B)).unwrap();
    let previous = load(VmArch::Aarch64).unwrap();
    assert_eq!(previous.slot, Slot::B);
    assert_eq!(previous.kernel, b"previous");
    for lba in [1, bytes.len() / 512 - 1] { bytes[lba * 512 + 16] ^= 1; }
    std::fs::write(&disk.0, bytes).unwrap();
    assert!(load(VmArch::Aarch64).is_err());
}

struct Parked {
    workers: [OnceLock<thread::Thread>; 2],
    stop: AtomicBool,
    exits: Arc<AtomicUsize>,
    running: std::sync::mpsc::SyncSender<u32>,
    fail_secondary: bool,
}

impl VmBackend for Parked {
    fn map_ram(&mut self, _: u64, len: usize) -> Result<Box<dyn RamBacking>, String> {
        Ok(Box::new(std::sync::RwLock::new(vec![0u8; len])))
    }

    fn create_vcpu(&self, id: u32, _: BootState) -> Result<(), String> {
        if id == 1 && self.fail_secondary { return Err("secondary failed".into()); }
        self.workers[id as usize].set(thread::current()).unwrap();
        Ok(())
    }

    fn run_vcpu(&self, id: u32, _: &Mutex<DeviceBus>) -> Result<(), String> {
        assert!(self.workers.iter().all(|worker| worker.get().is_some()));
        self.running.try_send(id).unwrap();
        while !self.stop.load(Ordering::Acquire) { thread::park(); }
        self.exits.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn pulse_irq(&self, _: u32) -> Result<(), String> { Ok(()) }

    fn kick_vcpu(&self, id: u32) {
        if let Some(thread) = self.workers[id as usize].get() { thread.unpark(); }
    }

    fn stop(&self) { self.stop.store(true, Ordering::Release); }
}

#[test]
fn drop_kicks_and_joins_every_cpu_and_startup_failure_releases_peers() {
    for fail_secondary in [false, true] {
        let exits = Arc::new(AtomicUsize::new(0));
        let (running, rx) = std::sync::mpsc::sync_channel(2);
        let backend = Parked {
            workers: Default::default(), running, fail_secondary, exits: exits.clone(), stop: AtomicBool::new(false),
        };
        let config = VmRunConfig { arch: VmArch::Aarch64, cpus: 2, mem_mb: 8, headless: true, ..Default::default() };
        let image = BootImage::new(arm_image());
        let session = VmSession::with_backend(config, image, backend).unwrap();
        if fail_secondary {
            assert_eq!(session.wait(), Err("secondary failed".into()));
            assert_eq!(exits.load(Ordering::Acquire), 0);
        } else {
            for _ in 0..2 { rx.recv_timeout(Duration::from_secs(1)).unwrap(); }
            drop(session);
            assert_eq!(exits.load(Ordering::Acquire), 2);
        }
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn shared_ram_preserves_adjacent_ring_fields() {
    let ram = HostRam::new(16384).unwrap();
    assert_eq!(ram.ptr() as usize % 16384, 0);
    ram.fill(0, 16384, 0xaa);
    ram.write(6, &256u16.to_le_bytes());
    ram.write(9, &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
    let mut dst = [0; 14];
    ram.read(5, &mut dst);
    assert_eq!(dst, [0xaa, 0, 1, 0xaa, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0xaa]);
}
