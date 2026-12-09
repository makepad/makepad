//! Single-owner polled responder. A retransmitted last upload chunk repeats the verdict.
//! The final verdict is enqueued before DMA, timers or other cores are stopped.
use super::{gmac_safe::Gmac, jit_image_load, kexec, pstore_console, rk3399_boot::PhysMmio, timer};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, BootNetwork, KEXEC_MAX_BYTES},
    dtb::DtbMemRegion,
    net_proto::{self as net, ChunkAssembler, ChunkHeader, ChunkStep, Endpoint, Packet, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{self, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_HEADER_LEN},
};
use makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog;
use makepad_os_rk3399_soc::{boot_control::{self, BootReason}, dwmmc::{DwMmc, ParmTable}, SocError, SocResult};
use super::rk3399_boot::{chirp, store_is_persistent, store_stage2_src, try_with_sd_boot_control, with_sd_boot_control_kicking, Stage2Policy};

fn with_installed_stage1<T>(f: impl FnOnce(&mut DwMmc<PhysMmio>, &ParmTable) -> SocResult<T>) -> SocResult<T> {
    // Refuse a stock card before flushing. Check again under the lock held for the mutation.
    if !with_sd_boot_control_kicking(false, boot_control::stage1_installed)? {
        return Err(SocError::NoDevice);
    }
    with_sd_boot_control_kicking(true, |mmc, table| {
        if !boot_control::stage1_installed(mmc, table)? {
            return Err(SocError::NoDevice);
        }
        f(mmc, table)
    })
}

struct Link {
    nic: Gmac,
    me: Endpoint,
    ident: u16,
    epoch: u32,
}

impl Link {
    fn exec_image(&mut self, plan: kexec::Prepared<'_>) -> ! {
        jit_image_load::abort_preload();
        kexec::exec_arm64_image(&mut self.nic, plan)
    }

    fn send(&mut self, peer: Endpoint, datagram: &[u8]) -> bool {
        let mut frame = [0; ETH_MAX_FRAME];
        self.ident = self.ident.wrapping_add(1);
        let Some(n) = net::build_udp(&mut frame, &self.me, &peer, self.ident, datagram) else { return false };
        let start = timer::counter();
        while !self.nic.tx_frame(&frame[..n]) {
            if timer::counter().wrapping_sub(start) > timer::freq_hz() / 100 {
                return false;
            }
            core::hint::spin_loop();
        }
        true
    }

    fn ack(&mut self, peer: Endpoint, status: OtaStatus, seq: u32, detail: u32) -> bool {
        self.send(peer, &OtaAck::new(status, seq, self.epoch, detail).to_bytes())
    }
}

struct Board<'a> {
    trampoline: Option<kexec::Trampoline>,
    slots: &'a [DtbMemRegion],
    dtb: DtbMemRegion,
    ota_key: Option<[u8; 32]>,
    booted: Option<UpdateHandoff>,
    epoch: u64,
    pending: Option<Pending>,
    // A verified selector write survives a failed TX enqueue. Reuse its counter on a retry.
    stock_receipt: Option<(Endpoint, u32, u32)>,
}

#[derive(Clone, Copy)]
struct Verdict {
    status: OtaStatus,
    detail: u32,
}

impl Board<'_> {
    fn dispatch(&mut self, link: &mut Link, peer: Endpoint, frame: &[u8]) -> (u32, Verdict) {
        let seq = frame.get(12..16).map_or(0, |v| u32::from_le_bytes(v.try_into().unwrap()));
        let mut verdict = Verdict { status: OtaStatus::Ok, detail: 0 };
        let mut snapshot = Vec::new();
        let mut next = None;
        let mut reboot = false;
        let mut reboot_stock = false;
        let result = ota::verify_frame(frame).and_then(|(header, payload)| {
            authorize_ota_header(self.ota_key.as_ref(), &header)?;
            if (AUTO_LOADING.load(Ordering::Acquire) || self.pending.as_ref().is_some_and(|p| p.receipt.result().is_none()))
                && matches!(header.push_kind(), Some(PushKind::CommitSlot | PushKind::Reboot | PushKind::RebootStock | PushKind::KernelKexec))
                && !(pstore_console::faulted() && header.push_kind() == Some(PushKind::KernelKexec)) {
                return Err(OtaStatus::InternalError);
            }
            match header.push_kind() {
                Some(PushKind::Ping) if payload.is_empty() => verdict.detail = link.epoch,
                Some(PushKind::KernelKexec) => {
                    let dry = header.flags & OTA_FLAG_DRY_RUN != 0;
                    if dry { self.plan(payload)?; } else {
                        next = Some(NextImage { image: Cow::Borrowed(payload), slot: DIRECT, record: None });
                    }
                }
                Some(PushKind::ReadPstore) => {
                    let (cap, read): (usize, fn(&mut [u8]) -> usize) = match payload {
                        b"console" => {
                            super::uart8250::try_drain(0);
                            (pstore_console::CONSOLE_SIZE, pstore_console::console_read_snapshot)
                        }
                        b"" => (pstore_console::CRASH_RECORD_SIZE, pstore_console::crash_read_snapshot),
                        _ => return Err(OtaStatus::BadPayload),
                    };
                    snapshot.try_reserve_exact(cap).map_err(|_| OtaStatus::OutOfMemory)?;
                    snapshot.resize(cap, 0);
                    let n = read(&mut snapshot);
                    snapshot.truncate(n);
                    verdict.detail = n as u32;
                }
                Some(PushKind::CommitSlot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    verdict.detail = self.commit()?;
                }
                Some(PushKind::RebootStock) if payload == ota::REBOOT_STOCK_PAYLOAD && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    verdict.detail = match self.stock_receipt {
                        Some((from, seq, total)) if from == peer && seq == header.seq => total,
                        _ => {
                            let report = with_installed_stage1(|mmc, table| boot_control::revert_to_stock_android(
                                mmc, table, BootReason::OtaRequestedRevert, pal_arm64::wall_clock_secs_kernel(),
                            )).map_err(|e| match e {
                                SocError::NoDevice => OtaStatus::UnsupportedKind,
                                _ => OtaStatus::InternalError,
                            })?;
                            self.stock_receipt = Some((peer, header.seq, report.reverts_total));
                            report.reverts_total
                        }
                    };
                    reboot_stock = true;
                }
                Some(PushKind::Reboot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    let key = self.ota_key.as_ref().ok_or(OtaStatus::BadSignature)?;
                    let pending_receipt = |s: &mut Store<'_, StoreDev>| {
                        self.slots.iter().find_map(|slot| boot_ticket(s, self.epoch.wrapping_add(1), slot.base, Some(key)))
                    };
                    match select_boot(key, pending_receipt)? {
                        BootTarget::Factory(r) => {
                            if let Some(r) = r { persist(UpdateCaller::Responder, &r, key)?; }
                            let _ = with_store_kicking(|s| s.flush());
                            reboot = true;
                        }
                        BootTarget::Image(n) => next = Some(n),
                    }
                }
                Some(PushKind::Ping | PushKind::Reboot | PushKind::RebootStock | PushKind::CommitSlot) => return Err(OtaStatus::BadPayload),
                _ => return Err(OtaStatus::UnsupportedKind),
            }
            Ok(())
        });
        let mut handoff = None;
        let result = result.and_then(|()| {
            if let Some(image) = &next { handoff = Some(self.prepare_handoff(image)?); }
            Ok(())
        });
        if let Err(status) = result {
            verdict.status = status;
        }
        if !link.ack(peer, verdict.status, seq, verdict.detail) {
            // The journal and receipt retain any prepared trial for a retry.
            return (seq, Verdict { status: OtaStatus::InternalError, detail: 0 });
        }
        if result.is_ok() {
            if let Some(plan) = handoff {
                link.exec_image(plan);
            }
            if reboot_stock {
                timer::delay_us(50_000);
                stock_chirps();
            }
            if reboot || reboot_stock { kexec::quiesce_and_reset(&mut link.nic); }
            let mut datagram = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
            for (i, piece) in snapshot.chunks(CHUNK_MAX_DATA).enumerate() {
                let h = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: snapshot.len() as u32 };
                if let Some(n) = net::build_chunk(&mut datagram, h, piece) {
                    if !link.send(peer, &datagram[..n]) {
                        break;
                    }
                }
            }
        }
        (seq, verdict)
    }
}

#[derive(Default)]
struct Upload {
    peer: Option<Endpoint>,
    frame: Vec<u8>,
    assembler: ChunkAssembler,
    completed: Option<(ChunkHeader, u32, Receipt)>,
    first: Option<OtaHeader>,
    last_progress: u64,
}

impl Upload {
    fn accept(&mut self, board: &mut Board, link: &mut Link, peer: Endpoint, h: ChunkHeader, data: &[u8]) {
        if h.offset == 0 && h.seq == 0 {
            let Some(head) = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes) else { return };
            let total = h.total_len as usize;
            if head.magic != ota::OTA_MAGIC
                || head.version != ota::OTA_VERSION
                || head.header_crc32 != head.compute_crc32()
                || head.payload_len as usize + OTA_HEADER_LEN != total
                || !matches!(head.push_kind(), Some(PushKind::KernelKexec | PushKind::StorePut | PushKind::KernelSlotStage))
            {
                link.ack(peer, OtaStatus::BadPayload, head.seq, 0);
                return;
            }
            let max_payload = if head.push_kind() == Some(PushKind::StorePut) { ota::STORE_PUT_MAX_BYTES } else { KEXEC_MAX_BYTES };
            if total > max_payload + OTA_HEADER_LEN {
                link.ack(peer, OtaStatus::PayloadTooLarge, head.seq, 0);
                return;
            }
            if let Err(status) = authorize_ota_header(board.ota_key.as_ref(), &head) {
                link.ack(peer, status, head.seq, 0);
                return;
            }
            // One active transfer owns the staging buffer. Permit takeover after the
            // host's stop-and-wait deadline or immediately after a verdict.
            if self.peer.is_some_and(|p| p != peer)
                && self.completed.is_none()
                && timer::monotonic_ns().saturating_sub(self.last_progress) < 3_000_000_000
            {
                return;
            }
            if self.peer != Some(peer) || self.first != Some(head) {
                *self = Self::default();
                if self.frame.try_reserve_exact(total).is_err() {
                    link.ack(peer, OtaStatus::OutOfMemory, head.seq, 0);
                    return;
                }
                self.frame.resize(total, 0);
                self.peer = Some(peer);
                self.first = Some(head);
            }
        }
        if self.peer != Some(peer) {
            return;
        }
        if let Some((last, seq, receipt)) = &self.completed {
            if h == *last {
                if let Some(v) = receipt.result() { link.ack(peer, v.status, *seq, v.detail); }
            }
            return;
        }
        let received_before = self.assembler.received();
        if h.offset == 0 && received_before >= data.len() as u32 {
            link.ack(peer, OtaStatus::ChunkAck, h.seq, received_before);
            return;
        }
        match self.assembler.push(h, data, &mut self.frame) {
            ChunkStep::Progress { received } => {
                if received > received_before {
                    self.last_progress = timer::monotonic_ns();
                }
                link.ack(peer, OtaStatus::ChunkAck, h.seq, received);
            }
            ChunkStep::Rejected(status) => {
                link.ack(peer, status, h.seq, 0);
            }
            ChunkStep::Complete { .. } => {
                let (seq, v) = board.receive(link, peer, core::mem::take(&mut self.frame));
                self.completed = Some((h, seq, v));
            }
        }
    }
}

const fn boot_health(no_app: bool, no_elf: bool, frame: bool, verified: bool, failed: bool) -> bool {
    // Safe-mode boots can still launch the staged ELF. Only explicit no-app and
    // a confirmed absent ELF boot the diagnostic UI without application notifications.
    makepad_os_core::abi::boot_can_commit_stable(!no_app && !no_elf, frame, verified, failed)
}

fn boot_healthy(policy: Stage2Policy) -> bool {
    boot_health(policy.no_app, NO_BOOT_ELF.load(Ordering::Acquire),
        pal_arm64::app_first_frame_seen(), pal_arm64::app_verified(),
        pal_arm64::app_unhealthy() || pstore_console::faulted())
}

// The kernel lib target builds the USB host on the development machine. Exercise
// the board's policy adapter when each bare-metal kernel is compiled as well.
const _: () = {
    assert!(!boot_health(false, false, true, false, false));
    assert!(!boot_health(false, false, false, true, false));
    assert!(boot_health(false, false, true, true, false));
    assert!(!boot_health(false, false, true, true, true));
    assert!(boot_health(true, false, false, false, false));
    assert!(boot_health(false, true, false, false, false));
    assert!(!boot_health(false, true, false, false, true));
};

fn stock_chirps() {
    chirp(40);
    timer::delay_us(60_000);
    chirp(40);
    timer::delay_us(60_000);
    chirp(40);
}

fn chain_store_kernel(board: &Board<'_>, link: &mut Link) -> Result<(), &'static str> {
    use makepad_os_core::{arm64::parse_ota_key, dtb::patch_chosen_bootargs};
    let img = with_store_kicking(|s| pal_arm64::read_store_value(s, b"/boot/kernel.Image")).map_err(|_| "kernel image unavailable")?;
    let digest = with_store_kicking(|s| pal_arm64::read_store_value(s, b"/boot/kernel.sha256")).map_err(|_| "kernel digest unavailable")?;
    let expected = core::str::from_utf8(&digest).ok().and_then(|s| parse_ota_key(s.trim_ascii())).ok_or("invalid kernel digest")?;
    if Sha256::digest(&img) != expected || kexec_image_size(&img).is_none() { return Err("invalid store kernel"); }
    let trampoline = board.trampoline.as_ref().ok_or("no kexec trampoline")?;
    // SAFETY: the boot memory map reserves the input DTB; its direct mapping survives alias release.
    let blob = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(board.dtb.base) as *const u8, board.dtb.size as usize) };
    let patched = patch_chosen_bootargs(blob, true, |args| {
        let mut text = alloc::string::String::new();
        text.try_reserve_exact(args.len().checked_add(16)?).ok()?;
        let mut quoted = false;
        for token in args.split(|c: char| {
            if c == '"' { quoted = !quoted; }
            !quoted && c.is_ascii_whitespace()
        }).filter(|s| !s.is_empty() && !s.starts_with("mkp_chained=")) {
            text.push_str(token);
            text.push(' ');
        }
        text.push_str("mkp_chained=1");
        Some(text)
    }).ok_or("cannot rewrite boot DTB")?;
    if patched.len() > 2 << 20 { return Err("patched DTB exceeds boot window"); }
    let order = mm_heap::order_for(patched.len(), 4096);
    let pa = mm_heap::alloc_frames_below(order, 1 << 32).ok_or("no low memory for patched DTB")?;
    // SAFETY: fresh contiguous frames hold the entire blob and the HHDM maps them writable.
    unsafe { core::ptr::copy_nonoverlapping(patched.as_ptr(), mmu::phys_to_virt(pa) as *mut u8, patched.len()) };
    let dtb = DtbMemRegion { base: pa, size: patched.len() as u64 };
    let Some(plan) = kexec::Prepared::new(trampoline, &img, board.slots, dtb) else {
        mm_heap::free_frames(pa, order);
        return Err("no disjoint kexec destination");
    };
    let _ = with_store_kicking(|s| s.flush());
    kprintln!("[boot] chaining into store /boot/kernel.Image");
    link.exec_image(plan)
}

pub fn serve(network: BootNetwork, policy: Stage2Policy, epoch: u64, slots: &[DtbMemRegion], dtb: DtbMemRegion, wdt: Watchdog<PhysMmio>, boot_ms: u64, cpu_mc: Option<i32>) -> ! {
    let booted = with_store_kicking(|s| {
        let t = boot_ticket(s, epoch, mmu::kernel_pa(), network.ota_key.as_ref());
        if let Some(proof) = t {
            use makepad_os_core::abi::{BOOT_FLAG_AB_CONFIG, BOOT_FLAG_KEXEC, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT};
            let mut flags = BOOT_FLAG_KEXEC;
            if policy.safe_mode { flags |= makepad_os_core::abi::BOOT_FLAG_SAFE_MODE; }
            if let Some(key) = network.ota_key.as_ref().filter(|_| proof.slot < 2) {
                let r = SelfUpdateRecord::read_authenticated(s, key)?;
                if proof.generation != r.generation() { return Err(HalError::Corrupt); }
                flags |= BOOT_FLAG_AB_CONFIG;
                if r.phase() == UpdatePhase::TrialBoot {
                    flags |= BOOT_FLAG_TRIAL_BOOT;
                    start_trial_deadline(s, r.generation());
                }
                if r.phase() == UpdatePhase::RolledBack { flags |= BOOT_FLAG_ROLLED_BACK; }
            }
            s.delete_kv(TICKET_KEY)?;
            pal_arm64::set_boot_identity(u32::from(if proof.slot == DIRECT { 0 } else { proof.slot }), flags);
        }
        Ok(t)
    }).ok().flatten();
    *SELF_UPDATE_KEY_MATERIAL.lock() = network.ota_key;
    *BOOTED.lock() = booted;
    let mut board = Board { trampoline: kexec::Trampoline::new(), slots, dtb, ota_key: network.ota_key, booted, epoch, pending: None, stock_receipt: None };
    super::rk3399_boot::release_boot_aliases();
    let early_app = (!policy.safe_mode && !policy.no_app && store_is_persistent()).then(|| prepare_boot_app(policy));
    let nic = match Gmac::start(network.mac) {
        Ok(nic) => nic,
        Err(e) => super::uart8250::fatal(|w| {
            let _ = writeln!(w, "[gmac] {e}");
        }),
    };
    let me = Endpoint::new(network.mac, network.ipv4.ip, NET_SAFE_UDP_PORT);
    kprintln!("[net] polling {}.{}.{}.{}:{}", me.ip[0], me.ip[1], me.ip[2], me.ip[3], me.port);
    let mut link = Link { nic, me, ident: 0, epoch: epoch as u32 };
    if let Some(key) = board.ota_key.as_ref().filter(|_| !policy.safe_mode && board.booted.is_none()) {
        match select_boot(key, |_| None) {
            Ok(BootTarget::Image(n)) => match board.prepare_handoff(&n) {
                Ok(plan) => link.exec_image(plan),
                Err(e) => kprintln!("[ota] cannot boot journal image: {:?}", e),
            },
            Ok(BootTarget::Factory(Some(r))) => {
                if let Err(e) = persist(UpdateCaller::Responder, &r, key) { kprintln!("[ota] rollback journal: {:?}", e); }
            }
            Err(e) => kprintln!("[ota] boot journal: {:?}", e),
            _ => {}
        }
    }
    if !policy.safe_mode && !policy.chained && board.booted.is_none() && store_is_persistent() {
        if let Err(e) = chain_store_kernel(&board, &mut link) { kprintln!("[boot] continuing factory boot: {}", e); }
    }
    let mut rx = [0; ETH_MAX_FRAME];
    let mut reply = [0; ETH_MAX_FRAME];
    let mut upload = Upload::default();
    let serve_start_ns = timer::monotonic_ns();
    let mut heard_peer = false;
    init_raw(network.mac);
    let mut tx = [0; ETH_MAX_FRAME];
    let mut tx_len = None;
    let mut rx_overruns = 0u64;
    let (launch_app, preload) = early_app.unwrap_or_else(|| prepare_boot_app(policy));
    let periph_args = Box::into_raw(Box::new(PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, launch_app, preload })).cast::<u8>();
    if sched_arm64::spawn_kernel_thread(boot_peripherals_and_jit, periph_args, worker_core()).is_none() {
        jit_image_load::abort_preload();
        unsafe { drop(Box::from_raw(periph_args.cast::<PeriphBoot>())) };
        AUTO_LOADING.store(false, Ordering::Release);
        super::dho900_display::init(epoch, boot_ms, cpu_mc);
        super::dho900_hw::init();
        super::dho900_display::refresh_chrome();
    }
    let mut stability_committed = policy.strikes == 0 && !policy.strike_test;
    let mut commit_retries = 0;
    let mut next_commit_ns = boot_control::STABILITY_COMMIT_NS;
    if policy.strike_test && policy.strikes == 0 {
        let outcome = with_sd_boot_control_kicking(false, |mmc, table| boot_control::begin_boot_attempt(
            mmc, table, pal_arm64::wall_clock_secs_kernel(),
        ));
        kprintln!("[boot-ctrl] strike test: {:?}", outcome);
    }
    loop {
        sched_arm64::yield_if_requested();
        super::uart8250::try_drain(256);
        board.poll_work(&mut link);
        board.poll_self_update(&mut link);
        if tx_len.is_none() { tx_len = RAW_TX.pop(&mut tx); }
        if tx_len.is_some_and(|n| link.nic.tx_frame(&tx[..n])) { tx_len = None; }
        if pstore_console::faulted() {
            // Keep Ethernet OTA + console + hot-kexec alive after a secondary-core fault so we
            // can inspect the register dump via `ota console` / `ota pstore` and hotload a fix.
            static LOGGED_FAULT: AtomicBool = AtomicBool::new(false);
            if !LOGGED_FAULT.swap(true, Ordering::AcqRel) {
                kprintln!("[ota] fault recorded in pstore; keeping Ethernet OTA + hotload live");
            }
        }
        let deadline = TRIAL_DEADLINE_NS.load(Ordering::Acquire);
        if deadline != 0 && timer::monotonic_ns() > deadline {
            // The trial never committed: reset, and the next boot rolls it back.
            kprintln!("[self-update] the trial boot did not commit in time; resetting");
            kexec::quiesce_and_reset(&mut link.nic);
        }
        poll_reboot_request(&mut link);
        let now = timer::monotonic_ns();
        if !stability_committed && commit_retries < 3 && now >= next_commit_ns && boot_healthy(policy) {
            // A background cache write may hold STORE across many SD transfers.
            let src = store_stage2_src();
            let result = try_with_sd_boot_control(true, |mmc, table| {
                // A slow store flush may have overlapped an application exit or fault.
                if !boot_healthy(policy) { return Ok(None); }
                boot_control::commit_boot_stable(mmc, table, (timer::monotonic_ns() / 1_000_000) as u32,
                    src, 0, pal_arm64::wall_clock_secs_kernel()).map(Some)
            });
            match result {
                None | Some(Ok(None)) => {}
                Some(Ok(Some(seq))) => {
                    stability_committed = true;
                    kprintln!("[boot-ctrl] committed stable (strikes=0, seq={seq})");
                }
                Some(Err(e)) => {
                    commit_retries += 1;
                    next_commit_ns = timer::monotonic_ns().saturating_add(2_000_000_000);
                    kprintln!("[boot-ctrl] commit_boot_stable err: {e:?}");
                }
            }
        }
        if network.net_timeout_ns == 0 || heard_peer || now.saturating_sub(serve_start_ns) < network.net_timeout_ns {
            wdt.kick();
        } else {
            let dbg = link.nic.debug_summary();
            super::uart8250::fatal(|w| {
                let _ = writeln!(w, "[net-timeout] {dbg}");
            });
        }
        let Some(n) = link.nic.poll_rx(&mut rx) else {
            // Pause slow XDMA/display polling while a bulk OTA upload is actively streaming chunks.
            let uploading = upload.peer.is_some()
                && upload.completed.is_none()
                && timer::monotonic_ns().saturating_sub(upload.last_progress) < 250_000_000;
            if !uploading {
                super::dho900_hw::poll();
                super::dho900_display::tick_frame();
            }
            continue;
        };
        let packet = net::parse_frame(&rx[..n]);
        if let Ok(ref p) = packet {
            if let Some(n) = net::auto_reply(&me, p, link.ident, &mut reply) {
                heard_peer = true;
                link.nic.tx_frame(&reply[..n]);
                continue;
            }
        }
        if let Ok(Packet::Udp { src, dst, payload }) = packet {
            if dst == me {
                heard_peer = true;
                if let Some((h, data)) = net::parse_chunk(payload) {
                    upload.accept(&mut board, &mut link, src, h, data);
                } else if payload.starts_with(&ota::OTA_MAGIC) {
                    let frame = payload.to_vec();
                    board.receive(&mut link, src, frame);
                }
                continue;
            }
        }
        if RX_ATTACHED.load(Ordering::Acquire) {
            if RAW_RX.push(&[&rx[..n]]) {
                RX_SEQ.fetch_add(1, Ordering::Release);
                sched_arm64::futex_wake(RX_SEQ.as_ptr(), 1);
            } else {
                rx_overruns = rx_overruns.saturating_add(1);
                if rx_overruns.is_power_of_two() { kprintln!("[net] raw RX overruns {}", rx_overruns); }
            }
        }
    }
}

// The responder is the sole owner of both GMAC descriptor rings. Application
// readers/writers share software rings and never race it for a maintenance frame.
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::sync::{SpscByteRing, RankedIrqSpinLock};
use makepad_os_core::lockdep::rank;
use super::sched_arm64::KMutex;
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest, EFAULT};
use super::sched_arm64;

static RAW_RX: SpscByteRing = SpscByteRing::new();
static RAW_TX: SpscByteRing = SpscByteRing::new();
static READER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static WRITER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static RX_SEQ: AtomicU32 = AtomicU32::new(0);
static MAC: AtomicU64 = AtomicU64::new(0);
static RX_ATTACHED: AtomicBool = AtomicBool::new(false);

fn init_raw(mac: [u8; 6]) {
    // Same 1 MiB RX policy as the x86 network PAL. Failed allocation leaves the
    // raw PAL offline; the independent maintenance link keeps serving.
    for ring in [&RAW_RX, &RAW_TX] {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(1 << 20).is_err() { return; }
        buf.resize(1 << 20, 0);
        let len = buf.len();
        unsafe { ring.attach(buf.leak().as_mut_ptr(), len); }
    }
    let mut bytes = [0; 8];
    bytes[..6].copy_from_slice(&mac);
    bytes[7] = 1;
    MAC.store(u64::from_le_bytes(bytes), Ordering::Release);
}

pub extern "C" fn net_mac(out: *mut u8) -> i32 {
    let mac = MAC.load(Ordering::Acquire);
    if mac == 0 { return -19; }
    if out.is_null() { return -22; }
    unsafe { try_copy_to_guest(out as usize, &mac.to_le_bytes()[..6]) }.err().unwrap_or(0)
}

pub extern "C" fn net_tx_frame(frame: *const u8, len: usize) -> i32 {
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    if frame.is_null() || !(net::ETH_HDR_LEN..=ETH_MAX_FRAME).contains(&len) { return -22; }
    let mut buf = [0; ETH_MAX_FRAME];
    let data = &mut buf[..len];
    if let Err(e) = unsafe { try_copy_from_guest(data, frame as usize) } { return e; }
    let _writer = WRITER.lock();
    if RAW_TX.push(&[data]) { 0 } else { -11 }
}

pub extern "C" fn net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    if out.is_null() { return -22; }
    let copy_cap = cap.min(ETH_MAX_FRAME);
    if copy_cap != 0 && !guest_range_ok(out as usize, copy_cap) { return i64::from(EFAULT); }
    RX_ATTACHED.store(true, Ordering::Release);
    let mut staging = [0; ETH_MAX_FRAME];
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    loop {
        let seq = RX_SEQ.load(Ordering::Acquire);
        let frame = {
            let _reader = READER.lock();
            RAW_RX.pop(&mut staging[..copy_cap]).map(|n| (n, true)).or_else(|| RAW_RX.peek_len().map(|n| (n, false)))
        };
        if let Some((n, popped)) = frame {
            if popped {
                if let Err(e) = unsafe { try_copy_to_guest(out as usize, &staging[..n]) } { return i64::from(e); }
            }
            return n as i64;
        }
        let left = end.map_or(-1, |end| end.saturating_sub(timer::monotonic_ns()) as i64);
        if left == 0 { return 0; }
        match sched_arm64::futex_wait(RX_SEQ.as_ptr(), seq, left) {
            0 | -11 => {}
            -110 => return 0,
            e => return i64::from(e),
        }
    }
}

static NO_BOOT_ELF: AtomicBool = AtomicBool::new(false);
static AUTO_LOADING: AtomicBool = AtomicBool::new(false);

struct PeriphBoot {
    launch_app: bool,
    preload: Option<jit_image_load::Preload>,
    policy: Stage2Policy,
    epoch: u64,
    boot_ms: u64,
    cpu_mc: Option<i32>,
    dtb: DtbMemRegion,
}

/// Start enabled controllers the boot store did not need. Their threads never run
/// on core 0 (`dwc3_usb::init`).
pub(super) fn start_usb_after_net(dtb: DtbMemRegion) {
    // SAFETY: the loader's device tree, kept out of the allocator, in the direct map; read-only.
    let blob = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(dtb.base) as *const u8, dtb.size as usize) };
    match makepad_os_core::dtb::DtbView::parse(blob) {
        Ok(view) => super::dwc3_usb::init(&view),
        Err(_) => kprintln!("[usb] device tree unreadable: not started"),
    }
}

extern "C" fn boot_panel_async(_: *mut u8) {
    super::dho900_display::finish_panel_on();
}

extern "C" fn boot_hw_async(done_ptr: *mut u8) {
    super::dho900_hw::init();
    // SAFETY: `done_ptr` points to a `'static AtomicBool` owned by `boot_peripherals_and_jit`.
    unsafe { &*(done_ptr as *const AtomicBool) }.store(true, Ordering::Release);
}

extern "C" fn boot_app_hw_async(_: *mut u8) {
    super::dho900_hw::init_for_app();
}

fn show_safe_mode_notice(strikes: u8) {
    use makepad_os_core::{abi::PixelFormat, boot_splash::{pack_pixel, SplashLayout}, font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH}};
    let (info, va) = super::dho900_display::fb_info();
    let Some(layout) = SplashLayout::compute(info.width, info.height) else { return };
    let msg = alloc::format!("Strike {strikes}/3 — turn off again to revert to Stock Rigol");
    let width = msg.chars().count() * GLYPH_WIDTH;
    // Below the JIT progress line so a bar update does not erase the warning.
    let y = (layout.text_y + layout.text_h + 8) as usize;
    if va == 0 || width > info.width as usize || y + GLYPH_HEIGHT > info.height as usize { return; }
    let x = (info.width as usize - width) / 2;
    let amber = pack_pixel(PixelFormat::from_u32(info.format), [0xff, 0xbf, 0x40]);
    // SAFETY: the boot thread owns the initialized framebuffer until it launches the JIT.
    let fb = unsafe { core::slice::from_raw_parts_mut(va as *mut u32, (info.size / 4) as usize) };
    for (i, ch) in msg.chars().enumerate() {
        let bitmap = glyph(if ch == '—' { b'-' } else { ch as u8 });
        for (row, bits) in bitmap.iter().enumerate() {
            let at = (y + row) * info.stride_pixels as usize + x + i * GLYPH_WIDTH;
            for col in 0..GLYPH_WIDTH {
                if bits & (0x80 >> col) != 0 { fb[at + col] = amber; }
            }
        }
    }
    // SAFETY: publish Normal-NC pixel writes to scanout.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
}

fn prepare_boot_app(policy: Stage2Policy) -> (bool, Option<jit_image_load::Preload>) {
    let boot_elf = with_store_kicking(|s| s.stat_kv(ota::DEFAULT_JIT_KEY.as_bytes()));
    NO_BOOT_ELF.store(matches!(boot_elf, Ok(None)), Ordering::Release);
    let launch_app = !policy.no_app && matches!(boot_elf, Ok(Some(_)));
    let preload = if launch_app {
        sched_arm64::enable_big_cores_for_os(true);
        AUTO_LOADING.store(true, Ordering::Release);
        jit_image_load::spawn_preload(ota::DEFAULT_JIT_KEY.as_bytes())
    } else { None };
    (launch_app, preload)
}

extern "C" fn boot_peripherals_and_jit(arg: *mut u8) {
    let PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, launch_app, preload } = *unsafe { Box::from_raw(arg.cast::<PeriphBoot>()) };
    start_usb_after_net(dtb);
    super::boot_prof::mark("usb_started");
    if launch_app {
        super::dho900_display::release_to_userspace();
        super::dho900_hw::release_to_userspace();
        // Allocate and bind the boot splash framebuffer and power on Mali PD_GPU (<1 ms).
        let fb_ok = super::dho900_display::init_fb_early(epoch, boot_ms, cpu_mc);
        if !super::dho900_hw::init_gpu_power_only() {
            kprintln!("[gpu] PD_GPU power-up failed");
        }
        // Run 360 ms MIPI-DSI panel_on() AND touch/PCIe init IN PARALLEL while loading makepad-dso!
        if fb_ok {
            if sched_arm64::spawn_kernel_thread(boot_panel_async, core::ptr::null_mut(), worker_core()).is_none() {
                super::dho900_display::finish_panel_on();
            }
        }
        if sched_arm64::spawn_kernel_thread(boot_app_hw_async, core::ptr::null_mut(), worker_core()).is_none() {
            super::dho900_hw::init_for_app();
        }
        if fb_ok {
            super::dho900_display::update_boot_splash(140, "Loading JIT runtime...", false);
            if policy.safe_mode { show_safe_mode_notice(policy.strikes); }
        }
        let launch = match preload {
            Some(preload) => preload.finish().and_then(|elf| pal_arm64::start_jit_host_from_bytes(&elf, ota::DEFAULT_JIT_KEY)),
            None => pal_arm64::start_jit_host_from_store(ota::DEFAULT_JIT_KEY.as_bytes()),
        };
        match launch {
            Ok(_) | Err("JIT image absent") => {}
            Err(e) => {
                kprintln!("[jit] boot image: {}", e);
                if fb_ok {
                    super::dho900_display::update_boot_splash(140, e, true);
                }
            }
        }
        AUTO_LOADING.store(false, Ordering::Release);
        return;
    }

    // Fallback when no app ELF is staged in store: boot kernel diagnostic scope UI.
    static HW_INIT_DONE: AtomicBool = AtomicBool::new(false);
    HW_INIT_DONE.store(false, Ordering::Release);
    let spawned_hw = sched_arm64::spawn_kernel_thread(
        boot_hw_async,
        core::ptr::addr_of!(HW_INIT_DONE) as *mut u8,
        worker_core(),
    )
    .is_some();
    super::dho900_display::init(epoch, boot_ms, cpu_mc);
    if spawned_hw {
        while !HW_INIT_DONE.load(Ordering::Acquire) {
            sched_arm64::yield_if_requested();
        }
    } else {
        super::dho900_hw::init();
    }
    super::dho900_display::refresh_chrome();
}

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
use super::{mm_heap, mmu, pal_arm64, rk3399_boot::{with_store, with_store_kicking, with_store_kicking_unless_faulted, StoreDev}};
use makepad_os_core::{
    arm64::kexec_image_size, hal::HalError,
    ota::Sha256, self_update::{BootDecision, SelfUpdateRecord, UpdateHandoff, UpdatePhase, JOURNAL_TAG, SELF_UPDATE_KEY, TICKET_KEY},
    store::{BlockDevice, Store},
};

const SLOTS: [&[u8]; 2] = [b"/sys/boot/slot-a.Image", b"/sys/boot/slot-b.Image"];
const DIRECT: u8 = UpdateHandoff::DIRECT;

pub(super) fn reserved_key(key: &[u8]) -> bool {
    key == TICKET_KEY || key == SELF_UPDATE_KEY || key == JOURNAL_TAG || SLOTS.contains(&key)
}

pub(super) fn boot_ticket<D: BlockDevice>(s: &mut Store<'_, D>, epoch: u64, pa: u64, key: Option<&[u8; 32]>) -> Option<UpdateHandoff> {
    let mut b = [0; UpdateHandoff::SIZE];
    if s.get_kv(TICKET_KEY, &mut b).ok()? != b.len() { return None; }
    UpdateHandoff::decode(&b, key?, epoch, pa)
}

// The responder shares journal operations with OTA workers and PAL callers.
// Only the responder may service the watchdog while waiting for STORE.
enum UpdateCaller { Responder, Background }

impl UpdateCaller {
    fn with_store<T>(self, f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
        match self {
            Self::Responder => with_store_kicking(f),
            Self::Background => with_store(f),
        }
    }
}

fn persist(caller: UpdateCaller, r: &SelfUpdateRecord, key: &[u8; 32]) -> Result<(), OtaStatus> {
    caller.with_store(|s| { r.stage_authenticated(s, key)?; s.commit() }).map_err(storage_error)
}

fn storage_error(e: HalError) -> OtaStatus {
    match e {
        HalError::InvalidArg | HalError::NotFound => OtaStatus::BadPayload,
        HalError::OutOfMemory | HalError::NoSpace => OtaStatus::OutOfMemory,
        HalError::Corrupt => OtaStatus::BadDigest,
        HalError::Unsupported => OtaStatus::UnsupportedKind,
        _ => OtaStatus::InternalError,
    }
}

fn stage(header: &OtaHeader, payload: &[u8], epoch: u64, device_key: &[u8; 32]) -> Result<u32, OtaStatus> {
    if kexec_image_size(payload).is_none() { return Err(OtaStatus::BadPayload); }
    let slot = header.target_slot;
    let mut record = with_store(|s| {
        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
        match SelfUpdateRecord::read_authenticated(s, device_key) {
            Ok(r) => Ok(r), Err(HalError::NotFound) => Ok(SelfUpdateRecord::default()), Err(e) => Err(e),
        }
    }).map_err(storage_error)?;
    if record.phase() == UpdatePhase::Armed && record.pending_slot() == slot && record.pending_sha256() == header.sha256
        && record.tries_remaining() == header.pending_tries.clamp(1, 5) {
        return Ok(u32::from(slot));
    }
    stage_verified(&mut record, slot, header.sha256, payload, epoch, device_key, &[])?;
    record.arm_trial(header.pending_tries).map_err(|_| OtaStatus::BadPayload)?;
    persist(UpdateCaller::Background, &record, device_key)?;
    Ok(u32::from(slot))
}

/// Journals `Staging`, writes the slot, and journals `Verified` with the digest the store's read
/// path gives back (data CRC and SHA-256), not the receive buffer's.
fn stage_verified(record: &mut SelfUpdateRecord, slot: u8, sha256: [u8; 32], payload: &[u8], epoch: u64, device_key: &[u8; 32], with: &[(&[u8], &[u8])]) -> Result<(), OtaStatus> {
    let key = *SLOTS.get(slot as usize).ok_or(OtaStatus::BadPayload)?;
    let next = epoch.max(record.active_epoch()).checked_add(1).ok_or(OtaStatus::InternalError)?;
    record.begin_stage(slot, sha256, payload.len() as u64, next).map_err(|_| OtaStatus::BadPayload)?;
    persist(UpdateCaller::Background, record, device_key)?;
    let actual = with_store(|s| {
        s.put_kv(key, payload)?;
        if s.device().is_persistent() { s.flush()?; }
        s.device().invalidate_cache();
        s.forget_index();
        pal_arm64::read_store_value(s, key)
    }).map_err(storage_error)?;
    record.mark_verified(Sha256::digest(&actual)).map_err(|_| OtaStatus::BadDigest)?;
    with_store(|s| {
        record.stage_authenticated(s, device_key)?;
        for (k, v) in with {
            s.stage_put_kv(k, v)?;
        }
        s.commit()?;
        if s.device().is_persistent() { s.flush()?; }
        Ok(())
    })
    .map_err(storage_error)
}

struct NextImage<'a> {
    image: Cow<'a, [u8]>,
    slot: u8,
    record: Option<SelfUpdateRecord>,
}

enum BootTarget {
    Factory(Option<SelfUpdateRecord>),
    Image(NextImage<'static>),
}

fn slot_image(slot: u8, digest: [u8; 32]) -> Result<Vec<u8>, OtaStatus> {
    let bytes = with_store_kicking(|s| pal_arm64::read_store_value(s, SLOTS[slot as usize])).map_err(storage_error)?;
    if Sha256::digest(&bytes) != digest { return Err(OtaStatus::BadDigest); }
    Ok(bytes)
}

fn select_boot(key: &[u8; 32], prepared: impl FnOnce(&mut Store<'_, StoreDev>) -> Option<UpdateHandoff>) -> Result<BootTarget, OtaStatus> {
    let (mut r, prepared) = match with_store_kicking(|s| Ok((SelfUpdateRecord::read_authenticated(s, key)?, prepared(s)))) {
        Ok(pair) => pair,
        Err(HalError::NotFound) => return Ok(BootTarget::Factory(None)),
        Err(e) => return Err(storage_error(e)),
    };
    let previous = r.generation();
    // If TX could not enqueue the preceding ACK, retry the same prepared trial.
    // On entry to a new kernel the caller always passes None, consuming a fresh try.
    let decision = if r.phase() == UpdatePhase::TrialBoot
        && prepared == Some(UpdateHandoff { slot: r.pending_slot(), generation: r.generation() }) {
        BootDecision::BootTrial(r.pending_slot())
    } else { r.on_boot_start() };
    if let BootDecision::BootTrial(slot) = decision {
        match slot_image(slot, r.pending_sha256()) {
            Ok(bytes) => return Ok(BootTarget::Image(NextImage { image: Cow::Owned(bytes), slot, record: Some(r) })),
            Err(e @ (OtaStatus::BadPayload | OtaStatus::BadDigest)) => {
                r.reject_trial(e as u32).map_err(|_| OtaStatus::InternalError)?;
            }
            Err(e) => return Err(e),
        }
    }
    let slot = r.active_slot();
    if r.active_sha256() == [0; 32] {
        return Ok(BootTarget::Factory((r.generation() != previous).then_some(r)));
    }
    let bytes = slot_image(slot, r.active_sha256())?;
    Ok(BootTarget::Image(NextImage { image: Cow::Owned(bytes), slot, record: Some(r) }))
}

struct Receipt(Arc<AtomicU64>);
impl Clone for Receipt { fn clone(&self) -> Self { Self(Arc::clone(&self.0)) } }
impl Receipt {
    fn new() -> Self { Self(Arc::new(AtomicU64::new(0))) }
    fn finish(&self, v: Verdict) {
        self.0.store((1 << 63) | (u64::from(v.status as u16) << 32) | u64::from(v.detail), Ordering::Release);
    }
    fn result(&self) -> Option<Verdict> {
        let v = self.0.load(Ordering::Acquire);
        (v != 0).then(|| Verdict { status: OtaStatus::from_u16((v >> 32) as u16), detail: v as u32 })
    }
}

struct Work {
    frame: Vec<u8>, key: [u8; 32], epoch: u64, receipt: Receipt,
}

extern "C" fn do_work(arg: *mut u8) {
    let work = unsafe { Box::from_raw(arg.cast::<Work>()) };
    let result = ota::verify_frame(&work.frame).and_then(|(header, payload)| {
        authorize_ota_header(Some(&work.key), &header)?;
        if header.flags & OTA_FLAG_DRY_RUN != 0 { return Err(OtaStatus::BadPayload); }
        match header.push_kind() {
            Some(PushKind::StartJit) => {
                let key = if payload.is_empty() { ota::DEFAULT_JIT_KEY } else { ota::store_key(payload).ok_or(OtaStatus::BadPayload)? };
                pal_arm64::start_jit_host_from_store(key.as_bytes()).map(|tid| tid as u32).map_err(|_| OtaStatus::BadElf)
            }
            Some(PushKind::KernelSlotStage) => stage(&header, payload, work.epoch, &work.key),
            Some(PushKind::StorePut) => {
                let (key, data) = ota::split_store_put(payload).ok_or(OtaStatus::BadPayload)?;
                if reserved_key(key.as_bytes()) { return Err(OtaStatus::BadPayload); }
                if key == "/sys/std.bundle" {
                    use makepad_os_core::store::{Bundle, EXTENT_KIND_STD_BUNDLE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_STD_BUNDLE};
                    Bundle::parse(data).map_err(|_| OtaStatus::BadPayload)?;
                    let padded_len = data.len().next_multiple_of(STORE_BLOCK_SIZE);
                    let mut padded = Vec::new();
                    padded.try_reserve_exact(padded_len).map_err(|_| OtaStatus::OutOfMemory)?;
                    padded.extend_from_slice(data);
                    padded.resize(padded_len, 0);
                    with_store(|s| {
                        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                        let ext = match s.find_extent(STORE_EXTENT_ID_STD_BUNDLE)? {
                            Some(e) if e.byte_len == data.len() as u64 => e,
                            _ => s.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, data.len() as u64, false, EXTENT_KIND_STD_BUNDLE)?,
                        };
                        s.write_extent(&ext, 0, &padded)?;
                        s.flush()
                    }).map_err(storage_error)?;
                    return Ok(data.len() as u32);
                }
                if key == "/sys/git.pack" || key == "/sys/commercial.pack" {
                    use makepad_os_core::store::{
                        GitPackExtentHeader, EXTENT_KIND_GIT_PACK, STORE_BLOCK_SIZE,
                        STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL,
                    };
                    let header = GitPackExtentHeader::decode(data, data.len() as u64).map_err(|_| OtaStatus::BadPayload)?;
                    let len = header.total_len().map_err(|_| OtaStatus::BadPayload)?;
                    let id = if key == "/sys/git.pack" { STORE_EXTENT_ID_GIT_PACK } else { STORE_EXTENT_ID_GIT_PACK_COMMERCIAL };
                    let src = &data[..len as usize];
                    let full_blocks = src.len() / STORE_BLOCK_SIZE;
                    let full_bytes = full_blocks * STORE_BLOCK_SIZE;
                    with_store(|s| {
                        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                        if s.find_extent(id)?.is_some() {
                            s.free_extent(id)?;
                        }
                        let ext = s.stage_alloc_extent(id, len, false, EXTENT_KIND_GIT_PACK)?;
                        if full_bytes > 0 {
                            s.write_extent(&ext, 0, &src[..full_bytes])?;
                        }
                        if full_bytes < src.len() {
                            let mut tail = [0u8; STORE_BLOCK_SIZE];
                            let rem = src.len() - full_bytes;
                            tail[..rem].copy_from_slice(&src[full_bytes..]);
                            s.write_extent(&ext, full_blocks as u64, &tail)?;
                        }
                        if id == STORE_EXTENT_ID_GIT_PACK {
                            let branch = header.branch_str().ok_or(HalError::Corrupt)?;
                            let sym = alloc::format!("ref: {branch}\n");
                            const HEX: &[u8; 16] = b"0123456789abcdef";
                            let mut hex = [0u8; 40];
                            for (i, &b) in header.head_commit_oid.iter().enumerate() {
                                hex[i * 2] = HEX[(b >> 4) as usize];
                                hex[i * 2 + 1] = HEX[(b & 0xf) as usize];
                            }
                            let oid_hex = core::str::from_utf8(&hex).map_err(|_| HalError::Corrupt)?;
                            let oid = alloc::format!("{oid_hex}\n");
                            let branch_key = alloc::format!("/git/{branch}");
                            for (k, v) in [
                                ("/git/HEAD", sym.as_bytes()),
                                (branch_key.as_str(), oid.as_bytes()),
                                ("/git/shallow", oid.as_bytes()),
                            ] {
                                s.stage_put_kv(k.as_bytes(), v)?;
                            }
                        }
                        s.commit()?;
                        s.flush()
                    }).map_err(storage_error)?;
                    return Ok(data.len() as u32);
                }
                if key == "/mali/verify" && data.is_empty() {
                    with_store(|s| {
                        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                        match s.delete_kv(b"/mali/verify") {
                            Ok(()) | Err(HalError::NotFound) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }).map_err(storage_error)?;
                    return Ok(0);
                }
                with_store(|s| {
                    if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                    s.put_kv(key.as_bytes(), data)?;
                    if s.device().is_persistent() { s.flush()?; }
                    Ok(())
                }).map_err(storage_error)?;
                Ok(data.len() as u32)
            }
            _ => Err(OtaStatus::UnsupportedKind),
        }
    });
    let v = match result {
        Ok(detail) => Verdict { status: OtaStatus::Ok, detail },
        Err(status) => Verdict { status, detail: 0 },
    };
    work.receipt.finish(v);
}

fn worker_core() -> Option<usize> {
    // Leave workers unpinned so the scheduler can honor their core preferences.
    None
}

struct Pending { peer: Endpoint, header: OtaHeader, receipt: Receipt, sent: bool }

impl Board<'_> {
    fn poll_work(&mut self, link: &mut Link) {
        if let Some(p) = &mut self.pending {
            if !p.sent {
                if let Some(v) = p.receipt.result() { p.sent = link.ack(p.peer, v.status, p.header.seq, v.detail); }
            }
        }
    }

    fn receive(&mut self, link: &mut Link, peer: Endpoint, frame: Vec<u8>) -> (u32, Receipt) {
        let receipt = Receipt::new();
        let head = frame.first_chunk().map(OtaHeader::from_bytes);
        if let Some(h) = head.filter(|h| matches!(h.push_kind(), Some(PushKind::StartJit | PushKind::StorePut | PushKind::KernelSlotStage))) {
            let start = || -> Result<(), OtaStatus> {
                if h.magic != ota::OTA_MAGIC || h.version != ota::OTA_VERSION || h.header_crc32 != h.compute_crc32()
                    || h.payload_len as usize != frame.len() - OTA_HEADER_LEN { return Err(OtaStatus::BadPayload); }
                authorize_ota_header(self.ota_key.as_ref(), &h)
            };
            let mut result = start();
            if result.is_ok() {
                if let Some(p) = &self.pending {
                    if p.header == h && p.peer == peer {
                        if let Some(v) = p.receipt.result() { link.ack(peer, v.status, h.seq, v.detail); }
                        return (h.seq, p.receipt.clone());
                    }
                    if !p.sent { result = Err(OtaStatus::InternalError); }
                }
            }
            if result.is_ok() {
                let work = Box::new(Work { frame, key: self.ota_key.unwrap(), epoch: self.epoch, receipt: receipt.clone() });
                let raw = Box::into_raw(work);
                if sched_arm64::spawn_kernel_thread(do_work, raw.cast(), worker_core()).is_some() {
                    self.pending = Some(Pending { peer, header: h, receipt: receipt.clone(), sent: false });
                    return (h.seq, receipt);
                }
                unsafe { drop(Box::from_raw(raw)) };
                result = Err(OtaStatus::OutOfMemory);
            }
            let v = Verdict { status: result.unwrap_err(), detail: 0 };
            receipt.finish(v);
            link.ack(peer, v.status, h.seq, 0);
            return (h.seq, receipt);
        }
        let (seq, v) = self.dispatch(link, peer, &frame);
        receipt.finish(v);
        (seq, receipt)
    }

    fn plan<'a>(&'a self, image: &'a [u8]) -> Result<(kexec::Prepared<'a>, u64), OtaStatus> {
        let t = self.trampoline.as_ref().ok_or(OtaStatus::OutOfMemory)?;
        self.slots.iter().find_map(|s| kexec::Prepared::new(t, image, core::slice::from_ref(s), self.dtb).map(|p| (p, s.base)))
            .ok_or(OtaStatus::BadPayload)
    }

    fn prepare_handoff<'a>(&'a self, next: &'a NextImage<'_>) -> Result<kexec::Prepared<'a>, OtaStatus> {
        let (plan, dest) = self.plan(&next.image)?;
        let key = self.ota_key.as_ref().ok_or(OtaStatus::BadSignature)?;
        let generation = next.record.as_ref().map_or(0, SelfUpdateRecord::generation);
        let marker = UpdateHandoff { slot: next.slot, generation }.encode(key, self.epoch.wrapping_add(1), dest);
        let save_ticket = |s: &mut Store<'static, StoreDev>| {
            if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
            if let Some(r) = &next.record { r.stage_authenticated(s, key)?; }
            s.stage_put_kv(TICKET_KEY, &marker)?;
            s.commit()
        };
        let saved = if next.slot == DIRECT {
            with_store_kicking_unless_faulted(save_ticket).unwrap_or(Err(HalError::NotFound))
        } else {
            with_store_kicking(save_ticket)
        };
        match saved {
            Ok(()) => {}
            Err(HalError::NotFound | HalError::Unsupported) if next.slot == DIRECT => {}
            Err(e) => return Err(storage_error(e)),
        }
        Ok(plan)
    }

    fn commit(&self) -> Result<u32, OtaStatus> {
        commit_booted(UpdateCaller::Responder, self.booted, self.ota_key.as_ref())
    }
}

/// Confirms this boot's trial (repeating a done commit is harmless) and ends its deadline.
fn commit_booted(caller: UpdateCaller, booted: Option<UpdateHandoff>, key: Option<&[u8; 32]>) -> Result<u32, OtaStatus> {
    let proof = booted.filter(|t| t.slot < 2).ok_or(OtaStatus::BadPayload)?;
    let key = key.ok_or(OtaStatus::BadSignature)?;
    let slot = caller.with_store(|s| {
        let mut r = SelfUpdateRecord::read_authenticated(s, key)?;
        let previous = r.generation();
        let slot = proof.confirm(&mut r).map_err(|_| HalError::InvalidArg)?;
        if r.generation() != previous {
            r.stage_authenticated(s, key)?;
            s.commit()?;
        }
        Ok(u32::from(slot))
    }).map_err(storage_error)?;
    TRIAL_DEADLINE_NS.store(0, Ordering::Release);
    Ok(slot)
}

// --- kernel self-update through the PAL (version 9, slots 91..=94) -------------------------------
//
// The same journal and slots as the OTA responder above. A trial jump needs the responder's
// trampoline and NIC, so the PAL asks for it and the responder loop does it
// (`poll_self_update`). The RK3399 watchdog keeps running across the jump: a trial that hangs
// before its responder kicks it resets the board. A trial that runs but never commits resets at
// its deadline. Either way the next boot finds the trial spent and keeps the committed slot.

use makepad_os_core::abi::SelfUpdateStatus;
use makepad_os_core::self_update::{check_stage_image, KernelImageKind, COMMIT_OID_KEY, TRIAL_TIMEOUT_KEY};

const SU_EPERM: i32 = 1;
const SU_ENOENT: i32 = 2;
const SU_EIO: i32 = 5;
const SU_ENOMEM: i32 = 12;
const SU_EBUSY: i32 = 16;
const SU_EINVAL: i32 = 22;
const SU_EFBIG: i32 = 27;
const SU_ETIMEDOUT: i32 = 110;
const REQUEST_TAKEN_NS: u64 = 30_000_000_000;
const PENDING: u32 = u32::MAX;

static SELF_UPDATE_KEY_MATERIAL: RankedIrqSpinLock<Option<[u8; 32]>, super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
static BOOTED: RankedIrqSpinLock<Option<UpdateHandoff>, super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
static SELF_UPDATE_BUSY: AtomicBool = AtomicBool::new(false);
/// When the running trial must have committed (monotonic ns), 0 = no trial running.
static TRIAL_DEADLINE_NS: AtomicU64 = AtomicU64::new(0);
static KEXEC_REQUEST: AtomicU32 = AtomicU32::new(0);
static KEXEC_REPLY: AtomicU32 = AtomicU32::new(PENDING);

static REBOOT_REQUEST: AtomicU32 = AtomicU32::new(0);
static REBOOT_REPLY: AtomicU32 = AtomicU32::new(PENDING);

pub(super) fn pal_reboot_mode(mode: u32) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if mode > makepad_os_core::abi::REBOOT_SAFE_MODE { return -SU_EINVAL; }
    let _busy = match SelfUpdateBusy::take() { Ok(b) => b, Err(e) => return e };
    REBOOT_REPLY.store(PENDING, Ordering::Release);
    // Zero is idle, including when the requested mode is REBOOT_NORMAL (zero).
    REBOOT_REQUEST.store(mode + 1, Ordering::Release);
    wait_request(&REBOOT_REQUEST, &REBOOT_REPLY)
}

fn poll_reboot_request(link: &mut Link) {
    use makepad_os_core::abi::{REBOOT_NORMAL, REBOOT_SAFE_MODE, REBOOT_STOCK_ANDROID};
    let Some(mode) = REBOOT_REQUEST.swap(0, Ordering::AcqRel).checked_sub(1) else { return };
    let wall = pal_arm64::wall_clock_secs_kernel();
    let result = match mode {
        REBOOT_NORMAL => {
            let _ = with_store_kicking(|s| s.flush());
            Ok(())
        }
        REBOOT_STOCK_ANDROID => with_installed_stage1(|mmc, table|
            boot_control::revert_to_stock_android(mmc, table, BootReason::UserRequestedRevert, wall)).map(|_| stock_chirps()),
        REBOOT_SAFE_MODE => with_installed_stage1(|mmc, table| boot_control::arm_safe_mode_next(mmc, table, wall)).map(|_| ()),
        _ => Err(SocError::InvalidArg),
    };
    let rc = match result {
        Ok(()) => kexec::quiesce_and_reset(&mut link.nic),
        Err(SocError::NoDevice) => -19,
        Err(SocError::InvalidArg) => -SU_EINVAL,
        Err(_) => -SU_EIO,
    };
    REBOOT_REPLY.store(rc as u32, Ordering::Release);
    sched_arm64::futex_wake(REBOOT_REPLY.as_ptr(), u32::MAX);
}

/// The trial budget is bound to the generation of the attempt it was written for, so a later
/// trial pushed over the network (which writes none) never inherits it.
fn start_trial_deadline<D: BlockDevice>(s: &mut Store<'_, D>, generation: u64) {
    let mut b = [0; 12];
    let budget = match s.get_kv(TRIAL_TIMEOUT_KEY, &mut b) {
        Ok(12) if b[4..] == generation.to_le_bytes() => u32::from_le_bytes(b[..4].try_into().unwrap()).max(1),
        _ => return,
    };
    TRIAL_DEADLINE_NS.store(timer::monotonic_ns().saturating_add(u64::from(budget) * 1_000_000), Ordering::Release);
    kprintln!("[self-update] trial boot: commit within {} ms or the board resets and rolls back", budget);
}

struct SelfUpdateBusy;

impl SelfUpdateBusy {
    fn take() -> Result<Self, i32> {
        if SELF_UPDATE_BUSY.swap(true, Ordering::AcqRel) { Err(-SU_EBUSY) } else { Ok(Self) }
    }
}

impl Drop for SelfUpdateBusy {
    fn drop(&mut self) {
        SELF_UPDATE_BUSY.store(false, Ordering::Release);
    }
}

fn ota_errno(e: OtaStatus) -> i32 {
    -match e {
        OtaStatus::OutOfMemory => SU_ENOMEM,
        OtaStatus::BadSignature => SU_EPERM,
        OtaStatus::BadPayload => SU_EINVAL,
        _ => SU_EIO,
    }
}

fn read_journal(caller: UpdateCaller, key: &[u8; 32]) -> Result<SelfUpdateRecord, i32> {
    match caller.with_store(|s| SelfUpdateRecord::read_authenticated(s, key)) {
        Ok(r) => Ok(r),
        Err(HalError::NotFound) => Ok(SelfUpdateRecord::default()),
        Err(_) => Err(-SU_EIO),
    }
}

pub extern "C" fn kernel_self_update_stage(img: *const u8, len: usize, expected_sha256: *const u8, commit_oid: *const u8) -> i32 {
    if img.is_null() || expected_sha256.is_null() {
        return -SU_EINVAL;
    }
    if len > makepad_os_core::kernel_verify::KEXEC_MAX_BYTES {
        return -SU_EFBIG;
    }
    let expected: [u8; 32] = unsafe { core::ptr::read_unaligned(expected_sha256.cast()) };
    let oid: [u8; 20] = if commit_oid.is_null() { [0; 20] } else { unsafe { core::ptr::read_unaligned(commit_oid.cast()) } };
    let run = || -> Result<i32, i32> {
        let _busy = SelfUpdateBusy::take()?;
        let key = SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-SU_EPERM)?;
        // The kernel's own copy: the caller's memory is never read twice.
        let mut copy = Vec::new();
        copy.try_reserve_exact(len).map_err(|_| -SU_ENOMEM)?;
        copy.extend_from_slice(unsafe { core::slice::from_raw_parts(img, len) });
        let digest = check_stage_image(KernelImageKind::Arm64Image, &copy, &expected).map_err(|e| {
            kprintln!("[self-update] stage refused: {:?}", e);
            e.errno()
        })?;
        let mut record = read_journal(UpdateCaller::Background, &key)?;
        let running = BOOTED.lock().map(|t| t.slot).filter(|&s| s < 2);
        let slot = record.stage_target(running).map_err(|_| -SU_EBUSY)?;
        let epoch = pal_arm64::boot_epoch();
        stage_verified(&mut record, slot, digest, &copy, epoch, &key, &[(COMMIT_OID_KEY, &oid)]).map_err(ota_errno)?;
        kprintln!("[self-update] staged slot {}: {} KiB", slot, len >> 10);
        Ok(i32::from(slot))
    };
    run().unwrap_or_else(|e| e)
}

pub extern "C" fn kernel_self_update_kexec(trial_timeout_ms: u32) -> i32 {
    let _busy = match SelfUpdateBusy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    KEXEC_REPLY.store(PENDING, Ordering::Release);
    KEXEC_REQUEST.store(trial_timeout_ms.max(1), Ordering::Release);
    wait_request(&KEXEC_REQUEST, &KEXEC_REPLY)
}

fn wait_request(request: &AtomicU32, reply_word: &AtomicU32) -> i32 {
    let deadline = timer::monotonic_ns().saturating_add(REQUEST_TAKEN_NS);
    loop {
        let reply = reply_word.load(Ordering::Acquire);
        if reply != PENDING {
            return reply as i32;
        }
        let now = timer::monotonic_ns();
        let wait = if now >= deadline {
            // Not taken in time: withdraw it. Taken: the responder answers or jumps.
            if request.swap(0, Ordering::AcqRel) != 0 {
                return -SU_ETIMEDOUT;
            }
            -1
        } else {
            (deadline - now) as i64
        };
        sched_arm64::futex_wait(reply_word.as_ptr(), PENDING, wait);
    }
}

pub extern "C" fn kernel_self_update_commit() -> i32 {
    let _busy = match SelfUpdateBusy::take() {
        Ok(b) => b,
        Err(e) => return e,
    };
    let key = *SELF_UPDATE_KEY_MATERIAL.lock();
    let booted = *BOOTED.lock();
    match commit_booted(UpdateCaller::Background, booted, key.as_ref()) {
        Ok(slot) => {
            kprintln!("[self-update] committed slot {}", slot);
            slot as i32
        }
        Err(e) => ota_errno(e),
    }
}

pub extern "C" fn kernel_self_update_status(out: *mut SelfUpdateStatus) -> i32 {
    if out.is_null() {
        return -SU_EINVAL;
    }
    let Some(key) = *SELF_UPDATE_KEY_MATERIAL.lock() else { return -SU_EPERM };
    match read_journal(UpdateCaller::Background, &key) {
        Ok(r) => {
            unsafe { out.write_unaligned(r.status(TRIAL_DEADLINE_NS.load(Ordering::Acquire) != 0)) };
            0
        }
        Err(e) => e,
    }
}

impl Board<'_> {
    /// On the responder: a trial jump asked for through the PAL. Returns only when it did not
    /// happen, after answering the caller.
    fn poll_self_update(&mut self, link: &mut Link) {
        let budget = KEXEC_REQUEST.swap(0, Ordering::AcqRel);
        if budget == 0 {
            return;
        }
        let rc = self.trial_kexec(link, budget);
        KEXEC_REPLY.store(rc as u32, Ordering::Release);
        sched_arm64::futex_wake(KEXEC_REPLY.as_ptr(), u32::MAX);
    }

    fn trial_kexec(&self, link: &mut Link, budget_ms: u32) -> i32 {
        if AUTO_LOADING.load(Ordering::Acquire) || self.pending.as_ref().is_some_and(|p| p.receipt.result().is_none()) {
            return -SU_EBUSY;
        }
        let Some(key) = self.ota_key.as_ref() else { return -SU_EPERM };
        let mut r = match read_journal(UpdateCaller::Responder, key) {
            Ok(r) if r.phase() == UpdatePhase::Verified => r,
            Ok(_) => return -SU_ENOENT,
            Err(e) => return e,
        };
        let slot = r.pending_slot();
        if self.booted.is_some_and(|t| t.slot == slot) {
            return -SU_EPERM;
        }
        if r.arm_trial(1).is_err() {
            return -SU_EIO;
        }
        if let Err(e) = persist(UpdateCaller::Responder, &r, key) {
            return ota_errno(e);
        }
        // Spends the attempt and reads the slot back against its digest.
        let mut next = match select_boot(key, |_| None) {
            Ok(BootTarget::Image(n)) if n.slot == slot => n,
            Ok(BootTarget::Image(NextImage { record: Some(r), .. }) | BootTarget::Factory(Some(r))) => {
                let _ = persist(UpdateCaller::Responder, &r, key);
                kprintln!("[self-update] slot {} could not be read back: rolled back", slot);
                return -SU_EIO;
            }
            Ok(_) => return -SU_EIO,
            Err(e) => return ota_errno(e),
        };
        let generation = next.record.as_ref().map_or(0, SelfUpdateRecord::generation);
        let digest = next.record.as_ref().map_or([0; 32], SelfUpdateRecord::pending_sha256);
        let checked = check_stage_image(KernelImageKind::Arm64Image, &next.image, &digest);
        let mut budget = [0; 12];
        budget[..4].copy_from_slice(&budget_ms.to_le_bytes());
        budget[4..].copy_from_slice(&generation.to_le_bytes());
        let saved = checked.map_err(|e| e.errno()).and_then(|_| with_store_kicking(|s| s.put_kv(TRIAL_TIMEOUT_KEY, &budget)).map_err(|_| -SU_EIO));
        let handoff = saved.and_then(|()| self.prepare_handoff(&next).map_err(ota_errno));
        match handoff {
            Ok(plan) => {
                kprintln!("[self-update] trial kexec into slot {}, {} ms to commit", slot, budget_ms);
                link.exec_image(plan)
            }
            Err(e) => {
                if let Some(r) = next.record.as_mut() {
                    let _ = r.reject_trial(SU_EIO as u32);
                    let _ = persist(UpdateCaller::Responder, r, key);
                }
                kprintln!("[self-update] trial kexec into slot {} failed ({}): rolled back", slot, e);
                e
            }
        }
    }
}
