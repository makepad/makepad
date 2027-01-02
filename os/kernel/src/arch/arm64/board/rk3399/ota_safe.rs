//! Single-owner responder: it polls the card while there is work and sleeps on its interrupt
//! while there is none. A retransmitted last upload chunk repeats the verdict.
//! The final verdict is enqueued before DMA, timers or other cores are stopped. A verdict that
//! cannot be sent, a stalled store and a stalled worker all still let an authenticated reboot out.
use super::update::*;
use super::{gmac_safe::{self, Gmac, RxPoll, StallClock}, jit_image_load, kexec, pstore_console, rk3399_boot::PhysMmio, timer};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, format_snapshot, BootNetwork, KEXEC_MAX_BYTES},
    dtb::DtbMemRegion,
    net_proto::{self as net, ChunkAssembler, ChunkHeader, ChunkStep, Endpoint, Packet, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{self, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_HEADER_LEN},
    ota_patch::{served, Answer, PatchDesk, Received, ANSWER_MAX_LEN},
    pool_wire::Cancel,
    store::{KV_FLAG_TOMBSTONE, OVERLAY_SOURCE_PREFIXES},
    lockdep::rank,
    sync::RankedIrqSpinLock,
};
use super::Arm64;
use makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog;
use makepad_os_rk3399_soc::{boot_control::{self, BootReason}, dwmmc::{DwMmc, ParmTable}, SocError, SocResult};
use super::rk3399_boot::{chirp, store_is_persistent, store_stage2_src, try_with_sd_boot_control, with_sd_boot_control_kicking, Stage2Policy, STORE_RETRY_US};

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

/// The most frames moved each way before servicing the diagnostic UI and watchdog.
const BRIDGE_BURST: usize = 32;
/// At 100 Mbit/s the 64 RX descriptors hold 430 µs of minimum-sized
/// frames including preamble and gap. Leave half for wake and dispatch.
const RX_RECHECK_NS: i64 = 200_000;
/// The longest sleep with the card's interrupt to end it: the watchdog's period is 25 s, and a
/// trial kernel asked for through the PAL waits 30 s to be taken.
const IDLE_NS: u64 = 1_000_000_000;
/// How often a boot that is not confirmed yet is looked at for its first good frame.
const HEALTH_LOOK_NS: u64 = 250_000_000;
/// The same for the answer to a source patch, which the image leaves without a word.
const ANSWER_LOOK_NS: u64 = 5_000_000;
/// A transfer without progress for this long is given up.
const TRANSFER_STALL_NS: u64 = 3_000_000_000;

enum LinkPoll<'a> {
    Maintenance(Endpoint, &'a [u8]),
    Progress,
    Idle,
}

struct Link {
    nic: Gmac,
    me: Endpoint,
    ident: u16,
    epoch: u32,
    heard_peer: bool,
    tx: [u8; ETH_MAX_FRAME],
    tx_len: Option<usize>,
    /// Frames `poll` still takes before it serves the bridge's sends and the diagnostic UI again.
    rx_burst: usize,
    reply: [u8; ETH_MAX_FRAME],
    rx_overruns: u64,
}

impl Link {
    fn start(network: &BootNetwork, epoch: u64) -> Self {
        let nic = match Gmac::start(network.mac) {
            Ok(nic) => nic,
            Err(e) => super::uart8250::fatal(|w| {
                let _ = writeln!(w, "[gmac] {e}");
            }),
        };
        let me = Endpoint::new(network.mac, network.ipv4.ip, NET_SAFE_UDP_PORT);
        kprintln!("[net] polling {}.{}.{}.{}:{}", me.ip[0], me.ip[1], me.ip[2], me.ip[3], me.port);
        Self {
            nic, me, ident: 0, epoch: epoch as u32, heard_peer: false,
            tx: [0; ETH_MAX_FRAME], tx_len: None, rx_burst: 0, reply: [0; ETH_MAX_FRAME], rx_overruns: 0,
        }
    }

    /// Keep the raw bridge and the diagnostic UI moving between maintenance
    /// packets, including while the pool decoder pulls its next bytes.
    fn poll<'a>(&mut self, rx: &'a mut [u8; ETH_MAX_FRAME]) -> LinkPoll<'a> {
        // A partial pass resumes after a maintenance datagram. Always
        // revisit TX before declaring the bridge idle.
        let mut progress = self.rx_burst != 0;
        if self.rx_burst == 0 {
            progress = self.drain_bridge_tx();
            super::dho900_display::tick_frame();
            self.rx_burst = BRIDGE_BURST;
        }
        while self.rx_burst != 0 {
            self.rx_burst -= 1;
            match self.nic.poll_rx(rx) {
                RxPoll::Empty => self.rx_burst = 0,
                RxPoll::Discarded => progress = true,
                RxPoll::Frame(n) if self.route_frame(&rx[..n]) => return match net::parse_frame(&rx[..n]) {
                    Ok(Packet::Udp { src, payload, .. }) => LinkPoll::Maintenance(src, payload),
                    _ => LinkPoll::Progress,
                },
                RxPoll::Frame(_) => progress = true,
            }
        }
        if progress { LinkPoll::Progress } else { LinkPoll::Idle }
    }

    /// Sleeps until the card or the image has a frame, another thread wants the responder
    /// (`raw_net::wake_service`), or `until`.
    fn wait_idle(&mut self, until: u64) {
        let line = &gmac_safe::LINE;
        if !line.can_park() { return raw_net::wait_service(RX_RECHECK_NS); }
        let blocked = self.tx_len.is_some();
        let (fired, start) = (line.fired(), timer::monotonic_ns());
        let mut wait = until.saturating_sub(start).min(IDLE_NS).min(self.nic.next_look_ns()).min(line.idle_ns());
        if super::dho900_display::draws_frames() { wait = wait.min(super::dho900_display::FRAME_NS); }
        if wait == 0 || !self.nic.arm_irq(blocked) { return; }
        raw_net::wait_service(wait as i64);
        let timed_out = timer::monotonic_ns().saturating_sub(start) >= wait;
        // Without a link nothing is armed, and nothing is missed.
        line.waited(fired, timed_out, self.nic.has_work(blocked));
    }

    /// Hands the card the frames the image queued, as many as it has room for.
    fn drain_bridge_tx(&mut self) -> bool {
        let mut queued = false;
        for _ in 0..BRIDGE_BURST {
            if self.tx_len.is_none() { self.tx_len = raw_net::pop_raw_tx(&mut self.tx); }
            let Some(n) = self.tx_len else { break };
            // A full ring keeps the frame here for the next pass.
            if !self.nic.tx_queue(&self.tx[..n]) { break; }
            self.tx_len = None;
            queued = true;
        }
        if queued { self.nic.tx_kick(); }
        queued
    }

    /// Return true for a maintenance datagram. Answer or forward other frames here.
    fn route_frame(&mut self, frame: &[u8]) -> bool {
        if let Some(packet) = net::parse_maintenance_frame(frame) {
            if let Some(len) = net::auto_reply(&self.me, &packet, self.ident, &mut self.reply) {
                self.heard_peer = true;
                self.nic.tx_frame(&self.reply[..len]);
                return false;
            }
            if matches!(packet, Packet::Udp { dst, .. } if dst == self.me) {
                self.heard_peer = true;
                return true;
            }
        }
        if !raw_net::push_raw_rx(frame) {
            self.rx_overruns = self.rx_overruns.saturating_add(1);
            if self.rx_overruns.is_power_of_two() { kprintln!("[net] raw RX overruns {}", self.rx_overruns); }
        }
        false
    }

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

    /// Text after an ack whose detail is its length, in `MKPU` chunks. Not acknowledged: the
    /// reader asks again if it misses one.
    fn send_text(&mut self, peer: Endpoint, text: &[u8]) {
        let mut datagram = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
        for (i, piece) in text.chunks(CHUNK_MAX_DATA).enumerate() {
            let h = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: text.len() as u32 };
            let Some(n) = net::build_chunk(&mut datagram, h, piece) else { return };
            if !self.send(peer, &datagram[..n]) {
                return;
            }
        }
    }

    /// A source patch's answer: the ack, then its text.
    fn answer_patch(&mut self, peer: Endpoint, seq: u32, status: OtaStatus, detail: u32, text: &[u8]) {
        if self.ack(peer, status, seq, detail) {
            self.send_text(peer, text);
        }
    }
}

/// The importer's pull reader owns the maintenance socket until commit,
/// abort or loss of progress. Never dispatch a nested Store or A/B command.
struct PoolPort<'a> {
    link: &'a mut Link,
    peer: Endpoint,
    wdt: &'a Watchdog<PhysMmio>,
    last_progress: u64,
    key: &'a [u8; 32],
    token: [u8; 32],
}

impl ota::pool::Port for PoolPort<'_> {
    fn send(&mut self, bytes: &[u8]) {
        self.link.send(self.peer, bytes);
    }

    fn protect(&mut self) -> Result<(), makepad_os_core::jit_cache_pack::ArchiveError> {
        let selector = makepad_os_core::jit_cache_pack::RELEASE_SELECTOR_KEY.as_bytes();
        super::boot_store::pool_holds().lock().protect(selector).map(|_| ()).map_err(|e| {
            if e == -SU_ENOMEM { HalError::OutOfMemory.into() } else { HalError::AlreadyMapped.into() }
        })
    }

    fn progress(&mut self) {
        self.last_progress = timer::monotonic_ns();
    }

    fn recv(&mut self, out: &mut [u8; ota::pool::MAX_PACKET]) -> Option<usize> {
        let mut rx = [0; ETH_MAX_FRAME];
        loop {
            let give_up = self.last_progress.saturating_add(TRANSFER_STALL_NS);
            if import_interrupted() || timer::monotonic_ns() >= give_up {
                return None;
            }
            self.wdt.kick();
            sched_arm64::yield_if_requested();
            let (src, payload) = match self.link.poll(&mut rx) {
                LinkPoll::Maintenance(src, payload) => (src, payload),
                LinkPoll::Progress => continue,
                LinkPoll::Idle => {
                    // Without the card's interrupt an upload is worth a core.
                    if gmac_safe::LINE.can_park() { self.link.wait_idle(give_up); }
                    continue;
                }
            };
            // A separate reset-pool invocation has its own UDP port.
            if src != self.peer && ota::pool::decode(self.key, payload).is_some_and(|p| {
                p.op == ota::pool::Op::Reset && p.token == self.token && p.value == 0 && p.body.is_empty()
            }) {
                self.peer = src;
            }
            if src == self.peer {
                out.get_mut(..payload.len())?.copy_from_slice(payload);
                return Some(payload.len());
            }
        }
    }
}

fn import_interrupted() -> bool {
    pstore_console::faulted() || REBOOT_REQUEST.load(Ordering::Acquire) != 0 || KEXEC_REQUEST.load(Ordering::Acquire) != 0
}

/// Feeds the watchdog while the importer hashes and stages between packets: a single image
/// page can take longer to write than the watchdog period.
struct ImportLiveness<'a>(&'a Watchdog<PhysMmio>);

impl Cancel for ImportLiveness<'_> {
    fn cancelled(&self) -> bool {
        import_interrupted()
    }

    /// Each step of a long import keeps the watchdog fed and lets a waiting thread run.
    fn progress(&self) {
        self.0.kick();
        sched_arm64::yield_if_requested();
    }
}

struct Board<'a> {
    pool: ota::pool::Session,
    trampoline: Option<kexec::Trampoline>,
    slots: &'a [DtbMemRegion],
    wdt: &'a Watchdog<PhysMmio>,
    dtb: DtbMemRegion,
    /// Authenticates network requests: the store's key, else the boot arguments'.
    ota_key: Option<[u8; 32]>,
    /// Seals the journal and the kexec tickets: the boot arguments' key if they hold one, since
    /// a kernel started before the store is up knows no other.
    seal_key: Option<[u8; 32]>,
    /// The boot arguments hold a key: a new network key leaves `seal_key` alone.
    sealed_by_bootargs: bool,
    booted: Option<UpdateHandoff>,
    epoch: u64,
    pending: Option<Pending>,
    work_stall: StallClock,
    // The single responder owns this buffer across the snapshot and all its TX chunks.
    snapshot: Vec<u8>,
    // A delayed retry of a clear must not delete any subsequent StorePut.
    cache_receipt: Option<(Endpoint, u32, u32)>,
    overlay_receipt: Option<(Endpoint, u32, u32)>,
    /// The last source patch queued for the image's patch service, and its answer.
    patches: PatchDesk,
    /// The image has a patch it did not answer yet.
    awaits_answer: bool,
    /// Room for one answer record, taken at the first answer.
    answer: Vec<u8>,
    stability_committed: bool,
    clean_dtb: Option<DtbMemRegion>,
}

#[derive(Clone, Copy)]
struct Verdict {
    status: OtaStatus,
    detail: u32,
}

/// `NoStore`: the store is stalled or failing, so it is neither read nor flushed. The next boot
/// reads the journal again.
enum Reset { Factory, Stock, OutOfMemory, NoStore }

/// The boot-time loader and an OTA job both finish well within this. Cutting off a slower one
/// loses that job only: the store commits whole transactions.
const WORK_STALL_NS: u64 = 30_000_000_000;

/// The one background store job at a time, as a command that wants the machine finds it.
#[derive(Clone, Copy)]
enum WorkState { Idle, Running, Stalled }

#[derive(Clone, Copy)]
enum Admission { Run, Refuse, ResetWithoutStore }

/// `store_free`: STORE's holder let go within the store lock's deadline.
const fn admit(kind: PushKind, work: WorkState, store_free: bool) -> Admission {
    match (kind, work) {
        (PushKind::CommitSlot | PushKind::CacheClear | PushKind::ClearOverlaySrc, WorkState::Idle) => Admission::Run,
        (PushKind::CommitSlot | PushKind::CacheClear | PushKind::ClearOverlaySrc, _) => Admission::Refuse,
        (PushKind::Reboot | PushKind::RebootStock | PushKind::KernelKexec, WorkState::Running) => Admission::Refuse,
        (PushKind::Reboot, WorkState::Stalled) => Admission::ResetWithoutStore,
        (PushKind::Reboot, WorkState::Idle) if !store_free => Admission::ResetWithoutStore,
        // The first two write to the card, and a kexec must find its DMA at rest. A read is not
        // worth the fatal error of the store lock's deadline.
        (PushKind::RebootStock | PushKind::KernelKexec | PushKind::StoreRead, _) if !store_free => Admission::Refuse,
        _ => Admission::Run,
    }
}

// Checked whenever a kernel for the board is compiled, like the boot health policy below.
const _: () = {
    use PushKind::*;
    assert!(matches!(admit(Reboot, WorkState::Idle, true), Admission::Run));
    assert!(matches!(admit(Reboot, WorkState::Running, true), Admission::Refuse));
    assert!(matches!(admit(Reboot, WorkState::Stalled, true), Admission::ResetWithoutStore));
    assert!(matches!(admit(Reboot, WorkState::Stalled, false), Admission::ResetWithoutStore));
    assert!(matches!(admit(Reboot, WorkState::Idle, false), Admission::ResetWithoutStore));
    assert!(matches!(admit(KernelKexec, WorkState::Running, true), Admission::Refuse));
    assert!(matches!(admit(KernelKexec, WorkState::Stalled, true), Admission::Run));
    assert!(matches!(admit(KernelKexec, WorkState::Stalled, false), Admission::Refuse));
    assert!(matches!(admit(RebootStock, WorkState::Idle, false), Admission::Refuse));
    assert!(matches!(admit(CommitSlot, WorkState::Stalled, true), Admission::Refuse));
    assert!(matches!(admit(Ping, WorkState::Stalled, false), Admission::Run));
    assert!(matches!(admit(StoreRead, WorkState::Running, true), Admission::Run));
    assert!(matches!(admit(StoreRead, WorkState::Running, false), Admission::Refuse));
};

/// Waits out a STORE holder up to the store lock's own deadline. Unlike taking the lock to use
/// it, a holder that never lets go is an answer here, not a fatal error.
fn store_free(wdt: &Watchdog<PhysMmio>) -> bool {
    wdt.wait_for_store(|| super::boot_store::STORE.try_lock(), pstore_console::faulted, || super::dho900_hw::sleep_us(STORE_RETRY_US)).is_ok()
}

impl Board<'_> {
    fn work(&mut self) -> WorkState {
        let idle = !AUTO_LOADING.load(Ordering::Acquire) && (self.pending.is_none() || work_result().is_some());
        let stalled = self.work_stall.observe(timer::monotonic_ns(), idle) >= WORK_STALL_NS;
        if idle { WorkState::Idle } else if stalled { WorkState::Stalled } else { WorkState::Running }
    }

    fn admit(&mut self, kind: PushKind) -> Admission {
        let work = self.work();
        let wants_store = matches!(kind, PushKind::StoreRead)
            || matches!(kind, PushKind::Reboot | PushKind::RebootStock | PushKind::KernelKexec) && !matches!(work, WorkState::Running);
        admit(kind, work, !wants_store || store_free(self.wdt))
    }

    fn pool_packet(&mut self, link: &mut Link, peer: Endpoint, bytes: &[u8]) {
        use makepad_os_core::{jit_cache_pack::RELEASE_SELECTOR_KEY, ota::pool::{decode, Op}};
        let Some(key) = self.ota_key else { return };
        let Some(packet) = decode(&key, bytes) else { return };
        let ready = !AUTO_LOADING.load(Ordering::Acquire) && TRIAL_DEADLINE_NS.load(Ordering::Acquire) == 0
            && self.pending.as_ref().is_none_or(|p| p.sent);
        let mut challenge = [0; 32];
        if packet.op == Op::Hello {
            crate::entropy::RNG.lock().fill_bytes(&mut challenge);
            challenge[..8].copy_from_slice(&self.epoch.to_le_bytes());
            challenge[8..16].copy_from_slice(&timer::counter().to_le_bytes());
        }
        let mut port = PoolPort { link, peer, wdt: self.wdt, key: &key, token: packet.token, last_progress: timer::monotonic_ns() };
        let result = with_store_kicking(|store| {
            let selector = RELEASE_SELECTOR_KEY.as_bytes();
            let admission = if !ready || !store.device().is_ota_writable() {
                Err(OtaStatus::UnsupportedKind)
            } else if !super::boot_store::pool_holds().lock().ota_pool_idle(selector) {
                Err(OtaStatus::Protected)
            } else {
                Ok(())
            };
            let before = store.superblock().generation;
            self.pool.handle(store, &mut port, &key, packet, super::store_mmap::mount_seq(), challenge, admission, &ImportLiveness(self.wdt));
            if store.superblock().generation != before {
                super::boot_store::pool_holds().lock().published(selector);
            }
            Ok(())
        });
        if let Err(e) = result { kprintln!("[ota] pool unavailable: {:?}", e); }
        if let Some(refusal) = self.pool.take_refusal() { kprintln!("[ota] pool upload {refusal}"); }
    }

    fn dispatch(&mut self, link: &mut Link, peer: Endpoint, frame: &[u8]) -> (u32, Verdict) {
        let seq = frame.get(12..16).map_or(0, |v| u32::from_le_bytes(v.try_into().unwrap()));
        let mut verdict = Verdict { status: OtaStatus::Ok, detail: 0 };
        let mut snapshot_len = 0;
        let mut _preemption = None;
        let mut next = None;
        let mut reset = None;
        let result = ota::verify_frame(frame).and_then(|(header, payload)| {
            authorize_ota_header(self.ota_key.as_ref(), &header)?;
            let admission = header.push_kind().map_or(Admission::Run, |kind| self.admit(kind));
            if matches!(admission, Admission::Refuse) { return Err(OtaStatus::InternalError); }
            match header.push_kind() {
                Some(PushKind::Ping) if payload.is_empty() => verdict.detail = link.epoch,
                Some(PushKind::KernelKexec) => {
                    let dry = header.flags & OTA_FLAG_DRY_RUN != 0;
                    if dry { self.plan(payload)?; } else {
                        next = Some((PushKind::KernelKexec, NextImage { image: Cow::Borrowed(payload), slot: DIRECT, record: None }));
                    }
                }
                Some(PushKind::ReadPstore) => {
                    if self.snapshot.is_empty() { return Err(OtaStatus::OutOfMemory); }
                    snapshot_len = match payload {
                        b"console" => {
                            super::uart8250::try_drain(0);
                            pstore_console::console_read_snapshot(&mut self.snapshot)
                        }
                        b"sched" => sched_arm64::activity_snapshot(&mut self.snapshot),
                        b"threads" => {
                            _preemption = Some(sched_arm64::defer_preemption());
                            sched_arm64::dump_threads_to(&mut self.snapshot)
                        }
                        b"" => pstore_console::crash_read_snapshot(&mut self.snapshot),
                        _ => return Err(OtaStatus::BadPayload),
                    };
                    verdict.detail = snapshot_len as u32;
                }
                Some(PushKind::StoreRead) => {
                    let (key, offset, max_len) = ota::split_store_read(payload)
                        .filter(|(key, ..)| ota::is_allowed_store_read_key(key)).ok_or(OtaStatus::BadPayload)?;
                    if self.snapshot.is_empty() { return Err(OtaStatus::OutOfMemory); }
                    let out = &mut self.snapshot[..];
                    snapshot_len = with_store_kicking(|store| {
                        if key == ota::STARTUP_COHORT_DIR { return list_startup_cohorts(store, out); }
                        let snap = store.snapshot_kv(key.as_bytes())?;
                        let n = (max_len as usize).min(ota::STORE_READ_MAX_BYTES).min(out.len());
                        store.read_snapshot(&snap, u64::from(offset), &mut out[..n])
                    }).map_err(storage_error)?;
                    verdict.detail = snapshot_len as u32;
                }
                Some(PushKind::CommitSlot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    verdict.detail = self.commit()?;
                }
                Some(PushKind::CacheClear) => {
                    if !payload.is_empty() || header.flags & OTA_FLAG_DRY_RUN != 0 { return Err(OtaStatus::BadPayload); }
                    verdict.detail = match self.cache_receipt {
                        Some((from, seq, count)) if from == peer && seq == header.seq => count,
                        _ => {
                            let wdt = self.wdt;
                            let count = with_store_kicking(|store| {
                                if !store.device().is_ota_writable() { return Err(HalError::Unsupported); }
                                if !super::boot_store::pool_holds().lock().ota_can_clear_cache() {
                                    return Err(HalError::AlreadyMapped);
                                }
                                // The manifest vouches for the rest: it goes first, in a commit of its own.
                                let manifest = makepad_os_core::jit_manifest::JIT_MANIFEST_PATH.as_bytes();
                                let present = store.stat_kv(manifest)?.is_some();
                                if present {
                                    store.delete_kv(manifest)?;
                                    store.flush()?;
                                    wdt.kick();
                                }
                                let removed = store.delete_prefix_with(b"/cache/", || wdt.kick())?;
                                store.flush()?;
                                Ok(removed + u32::from(present))
                            }).map_err(storage_error)?;
                            self.cache_receipt = Some((peer, header.seq, count));
                            count
                        }
                    };
                }
                Some(PushKind::ClearOverlaySrc) => {
                    if !payload.is_empty() || header.flags & OTA_FLAG_DRY_RUN != 0 { return Err(OtaStatus::BadPayload); }
                    verdict.detail = match self.overlay_receipt {
                        Some((from, seq, count)) if from == peer && seq == header.seq => count,
                        _ => {
                            let wdt = self.wdt;
                            let count = with_store_kicking(|store| {
                                if !store.device().is_ota_writable() { return Err(HalError::Unsupported); }
                                let removed = store.delete_prefixes_with(&OVERLAY_SOURCE_PREFIXES, || wdt.kick())?;
                                store.flush()?;
                                Ok(removed)
                            }).map_err(storage_error)?;
                            kprintln!("[ota] cleared {count} /overlay/src/ and /overlay/deleted/ keys");
                            self.overlay_receipt = Some((peer, header.seq, count));
                            count
                        }
                    };
                }
                Some(PushKind::RebootStock) if payload == ota::REBOOT_STOCK_PAYLOAD && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    let report = with_installed_stage1(|mmc, table| boot_control::revert_to_stock_android(
                        mmc, table, BootReason::OtaRequestedRevert, pal_arm64::wall_clock_secs_kernel(),
                    )).map_err(|e| match e {
                        SocError::NoDevice => OtaStatus::UnsupportedKind,
                        _ => OtaStatus::InternalError,
                    })?;
                    verdict.detail = report.reverts_total;
                    reset = Some(Reset::Stock);
                }
                Some(PushKind::Reboot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    let key = self.seal_key.as_ref().ok_or(OtaStatus::BadSignature)?;
                    if matches!(admission, Admission::ResetWithoutStore) {
                        kprintln!("[ota] store stalled: resetting without a flush");
                        reset = Some(Reset::NoStore);
                        return Ok(());
                    }
                    if !kexec::gpu_can_quiesce() {
                        // A handoff would end in a reset with a trial's attempt spent. Reset now:
                        // the next boot selects.
                        let _ = with_store_kicking(|s| s.flush());
                        reset = Some(Reset::Factory);
                        return Ok(());
                    }
                    let target = select_boot(key).and_then(|target| {
                        if let BootTarget::Factory(Some(r)) = &target { persist(UpdateCaller::Responder, r, key)?; }
                        Ok(target)
                    });
                    match target {
                        Ok(BootTarget::Factory(_)) => {
                            let _ = with_store_kicking(|s| s.flush());
                            reset = Some(Reset::Factory);
                        }
                        Ok(BootTarget::Image(n)) => next = Some((PushKind::Reboot, n)),
                        Err(e) => reset = Some(reset_after(e)),
                    }
                }
                Some(PushKind::Ping | PushKind::Reboot | PushKind::RebootStock | PushKind::CommitSlot) => return Err(OtaStatus::BadPayload),
                _ => return Err(OtaStatus::UnsupportedKind),
            }
            Ok(())
        });
        let mut handoff = None;
        let result = result.and_then(|()| {
            if let Some((kind, image)) = &next {
                match (kind, self.prepare_handoff(image)) {
                    (_, Ok(plan)) => handoff = Some(plan),
                    (PushKind::Reboot, Err(e)) => reset = Some(reset_after(e)),
                    (_, Err(e)) => return Err(e),
                }
            }
            if let Some(Reset::OutOfMemory) = reset {
                // USB flush allocates a registry job. RAM and SD can flush without heap.
                let _ = with_store_kicking_unless_faulted(|s| {
                    if matches!(s.device(), StoreDev::UsbMsc(_)) { return Ok(()); }
                    s.flush()
                });
            }
            Ok(())
        });
        if let Err(status) = result {
            verdict.status = status;
        }
        if !link.ack(peer, verdict.status, seq, verdict.detail) {
            if handoff.is_none() && reset.is_none() {
                return (seq, Verdict { status: OtaStatus::InternalError, detail: 0 });
            }
            // The command is authenticated and prepared, and leaving is what frees a wedged card.
            kprintln!("[ota] verdict not sent: leaving without it");
        }
        if result.is_ok() {
            if let Some(plan) = handoff {
                link.exec_image(plan);
            }
            if let Some(Reset::Stock) = reset {
                timer::delay_us(50_000);
                stock_chirps();
            }
            if reset.is_some() { kexec::quiesce_and_reset(&mut link.nic); }
            link.send_text(peer, &self.snapshot[..snapshot_len]);
        }
        (seq, verdict)
    }
}

/// Lists the cohorts a `StoreRead` may name into `out`, a `<name> <byte length>` line each.
fn list_startup_cohorts<D: BlockDevice>(store: &mut Store<'_, D>, out: &mut [u8]) -> Result<usize, HalError> {
    let mut listed = Ok(());
    let len = format_snapshot(out, |w| {
        let mut full = Ok(());
        listed = store.for_each_kv(ota::STARTUP_COHORT_DIR.as_bytes(), |rec| {
            let Ok(key) = core::str::from_utf8(rec.key()) else { return };
            let name = &key[ota::STARTUP_COHORT_DIR.len()..];
            if name.is_empty() || rec.flags & KV_FLAG_TOMBSTONE != 0 || !ota::is_allowed_store_read_key(key) { return; }
            full = full.and_then(|()| writeln!(w, "{name} {}", rec.byte_len));
        });
        full
    });
    listed.map(|()| len)
}

/// How an authenticated reboot leaves when it cannot select or prepare its slot image.
fn reset_after(e: OtaStatus) -> Reset {
    kprintln!("[ota] no image to jump to ({e:?}): resetting");
    if e == OtaStatus::OutOfMemory { Reset::OutOfMemory } else { Reset::NoStore }
}

#[derive(Default)]
struct Upload {
    peer: Option<Endpoint>,
    frame: Vec<u8>,
    assembler: ChunkAssembler,
    completed: Option<(ChunkHeader, u32, Option<Verdict>)>,
    first: Option<OtaHeader>,
    last_progress: u64,
}

impl Upload {
    fn active(&self, now: u64) -> bool {
        self.peer.is_some() && self.completed.is_none() && now.saturating_sub(self.last_progress) < TRANSFER_STALL_NS
    }

    fn accept(&mut self, board: &mut Board, link: &mut Link, peer: Endpoint, h: ChunkHeader, data: &[u8]) {
        if h.offset == 0 && h.seq == 0 {
            let Some(head) = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes) else { return };
            let total = h.total_len as usize;
            if head.magic != ota::OTA_MAGIC
                || head.version != ota::OTA_VERSION
                || head.header_crc32 != head.compute_crc32()
                || head.payload_len as usize + OTA_HEADER_LEN != total
                || !matches!(head.push_kind(), Some(PushKind::KernelKexec | PushKind::StorePut | PushKind::KernelSlotStage | PushKind::JitSourcePatch | PushKind::AppControl))
            {
                link.ack(peer, OtaStatus::BadPayload, head.seq, 0);
                return;
            }
            let max_payload = match head.push_kind() {
                Some(PushKind::StorePut) => ota::STORE_PUT_MAX_BYTES,
                Some(PushKind::JitSourcePatch | PushKind::AppControl) => ota_patch::MAX_PATCH,
                _ => KEXEC_MAX_BYTES,
            };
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
            if self.peer != Some(peer) && self.active(timer::monotonic_ns()) {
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
                match self.first.filter(|first| served(first.push_kind())) {
                    // The patch service answers a patch: its answer again, text and all.
                    Some(first) => board.repeat_patch(link, peer, &first),
                    None => if let Some(v) = receipt { link.ack(peer, v.status, *seq, v.detail); },
                }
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

/// Core 0 runs the OTA responder. With no other core online the app's loader never runs and
/// `AUTO_LOADING` would hold off every reboot and kexec, so that boot starts no app.
const fn boot_launches_app(no_app: bool, elf_staged: bool, cores_online: usize) -> bool {
    !no_app && elf_staged && cores_online > 1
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
    assert!(boot_launches_app(false, true, 2));
    assert!(!boot_launches_app(false, true, 1));
    assert!(!boot_launches_app(true, true, 6));
    assert!(!boot_launches_app(false, false, 6));
};

fn stock_chirps() {
    chirp(40);
    timer::delay_us(60_000);
    chirp(40);
    timer::delay_us(60_000);
    chirp(40);
}

fn bootargs_tokens(args: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    args.split(move |c: char| {
        if c == '"' { quoted = !quoted; }
        !quoted && c.is_ascii_whitespace()
    }).filter(|s| !s.is_empty())
}

fn rewrite_bootargs(args: &str, drop_prefixes: &[&str], append: Option<&str>) -> Option<alloc::string::String> {
    let extra = append.map_or(0, |s| s.len() + 1);
    let mut text = alloc::string::String::new();
    text.try_reserve_exact(args.len().checked_add(extra)?).ok()?;
    for token in bootargs_tokens(args) {
        if drop_prefixes.iter().any(|p| token.starts_with(p)) {
            continue;
        }
        if !text.is_empty() { text.push(' '); }
        text.push_str(token);
    }
    if let Some(tail) = append {
        if !text.is_empty() { text.push(' '); }
        text.push_str(tail);
    }
    Some(text)
}

fn patch_dtb_frames(
    src: DtbMemRegion,
    strip_initrd: bool,
    rewrite: impl FnOnce(&str) -> Option<alloc::string::String>,
) -> Result<(DtbMemRegion, usize), &'static str> {
    // SAFETY: the boot memory map reserves the input DTB; its direct mapping survives alias release.
    let blob = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(src.base) as *const u8, src.size as usize) };
    let patched = makepad_os_core::dtb::patch_chosen_bootargs(blob, strip_initrd, rewrite)
        .ok_or("cannot rewrite boot DTB")?;
    if patched.len() > 2 << 20 { return Err("patched DTB exceeds boot window"); }
    let order = mm_heap::order_for(patched.len(), 4096);
    let pa = mm_heap::alloc_frames_below(order, 1 << 32).ok_or("no low memory for patched DTB")?;
    // SAFETY: fresh contiguous frames hold the entire blob and the HHDM maps them writable.
    unsafe { core::ptr::copy_nonoverlapping(patched.as_ptr(), mmu::phys_to_virt(pa) as *mut u8, patched.len()) };
    Ok((DtbMemRegion { base: pa, size: patched.len() as u64 }, order))
}

fn chain_store_kernel(board: &Board<'_>, network: &BootNetwork) -> Result<(), &'static str> {
    let img = factory_image(UpdateCaller::Responder).map_err(|e| match e {
        HalError::NotFound => "no store kernel",
        _ => "invalid store kernel",
    })?;
    if kexec_image_size(&img).is_none() { return Err("invalid store kernel"); }
    let trampoline = board.trampoline.as_ref().ok_or("no kexec trampoline")?;
    let drop: &[&str] = if board.stability_committed {
        &["mkp_chained=", "mkp_strikes=", "mkp_safe="]
    } else {
        &["mkp_chained="]
    };
    let (dtb, order) = patch_dtb_frames(board.dtb, true, |args| {
        rewrite_bootargs(args, drop, Some("mkp_chained=1"))
    })?;
    let Some(plan) = kexec::Prepared::new(trampoline, &img, board.slots, dtb) else {
        mm_heap::free_frames(dtb.base, order);
        return Err("no disjoint kexec destination");
    };
    let _ = with_store_kicking(|s| s.flush());
    kprintln!("[boot] chaining into store /boot/kernel.Image");
    Link::start(network, board.epoch).exec_image(plan)
}

pub fn serve(network: BootNetwork, policy: Stage2Policy, epoch: u64, slots: &[DtbMemRegion], dtb: DtbMemRegion, wdt: Watchdog<PhysMmio>, boot_ms: u64, cpu_mc: Option<i32>) -> ! {
    if policy.safe_mode { super::dho900_hw::poll_all_devices(); }
    let stored_key = stored_ota_key(UpdateCaller::Responder, network.ota_key.is_none());
    let ota_key = stored_key.or(network.ota_key).map(|text| derived_ota_key(&text));
    let seal_key = network.ota_key.map(|text| derived_ota_key(&text)).or(ota_key);
    wdt.kick();
    let booted = with_store_kicking(|s| {
        let t = boot_ticket(s, epoch, mmu::kernel_pa(), seal_key.as_ref());
        if let Some(proof) = t {
            use makepad_os_core::abi::{BOOT_FLAG_AB_CONFIG, BOOT_FLAG_KEXEC, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT};
            let mut flags = BOOT_FLAG_KEXEC;
            if policy.safe_mode { flags |= makepad_os_core::abi::BOOT_FLAG_SAFE_MODE; }
            if let Some(key) = seal_key.as_ref().filter(|_| proof.slot < 2) {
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
    *SELF_UPDATE_KEY_MATERIAL.lock() = seal_key;
    *BOOTED.lock() = booted;
    if let Some(key) = seal_key.as_ref().filter(|_| policy.safe_mode) {
        // Before the resident image's PAL table is built: it carries the flags.
        if with_store_kicking(|s| Ok(rollback_target(s, key).is_ok())).unwrap_or(false) {
            pal_arm64::or_boot_flags(makepad_os_core::abi::BOOT_FLAG_ROLLBACK_READY);
        }
    }
    let mut snapshot = Vec::new();
    let capacity = pstore_console::CONSOLE_SIZE.max(pstore_console::CRASH_RECORD_SIZE);
    if snapshot.try_reserve_exact(capacity).is_ok() { snapshot.resize(capacity, 0); }
    let mut board = Board {
        pool: ota::pool::Session::default(),
        trampoline: kexec::Trampoline::new(),
        slots,
        wdt: &wdt,
        dtb,
        ota_key,
        seal_key,
        sealed_by_bootargs: network.ota_key.is_some(),
        booted,
        epoch,
        pending: None,
        work_stall: StallClock::default(),
        snapshot,
        cache_receipt: None,
        overlay_receipt: None,
        patches: PatchDesk::default(),
        awaits_answer: false,
        answer: Vec::new(),
        stability_committed: !policy.safe_mode && policy.strikes == 0 && !policy.strike_test,
        clean_dtb: None,
    };
    super::rk3399_boot::release_boot_aliases();
    if let Some(key) = board.seal_key.filter(|_| !policy.safe_mode && board.booted.is_none()) {
        match select_boot(&key) {
            Ok(BootTarget::Image(n)) => match board.prepare_handoff(&n) {
                Ok(plan) => Link::start(&network, epoch).exec_image(plan),
                Err(e) => kprintln!("[ota] cannot boot journal image: {:?}", e),
            },
            Ok(BootTarget::Factory(Some(r))) => {
                if let Err(e) = persist(UpdateCaller::Responder, &r, &key) { kprintln!("[ota] rollback journal: {:?}", e); }
            }
            Err(e) => kprintln!("[ota] boot journal: {:?}", e),
            _ => {}
        }
    }
    if !policy.safe_mode && !policy.chained && board.booted.is_none() && store_is_persistent() {
        if let Err(e) = chain_store_kernel(&board, &network) { kprintln!("[boot] continuing factory boot: {}", e); }
    }
    // Only a handoff needs a NIC above. Otherwise overlap PHY reset with the SD read.
    let (resident, preload) = prepare_boot_app(policy);
    let mut link = Link::start(&network, epoch);
    let mut rx = [0; ETH_MAX_FRAME];
    let mut upload = Upload::default();
    let serve_start_ns = timer::monotonic_ns();
    raw_net::init_raw_bridge(network.mac);
    let args = PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, resident, preload };
    let launched = mm_heap::try_box(args).is_ok_and(|args| {
        let raw = Box::into_raw(args).cast::<u8>();
        if sched_arm64::spawn_kernel_thread(boot_peripherals_and_jit, raw, worker_core()).is_some() { return true; }
        // SAFETY: no worker took ownership.
        unsafe { drop(Box::from_raw(raw.cast::<PeriphBoot>())) };
        false
    });
    if !launched {
        jit_image_load::abort_preload();
        AUTO_LOADING.store(false, Ordering::Release);
        super::dho900_display::init(epoch, boot_ms, cpu_mc);
        super::dho900_hw::init();
        super::dho900_display::refresh_chrome();
    }
    let mut commit_retries = 0;
    let mut next_commit_ns = boot_control::STABILITY_COMMIT_NS;
    // The emergency boot path may be on the initial stack without a
    // schedulable thread or a working timer. Keep that path polled.
    let can_park = sched_arm64::thread_current() != 0 && timer::ticks() != 0;
    if can_park {
        super::dho900_hw::attach_console_line();
        let name = b"rk-net";
        sched_arm64::thread_set_name(name.as_ptr(), name.len());
        sched_arm64::thread_set_sched(makepad_os_core::abi::SCHED_CLASS_UI, makepad_os_core::abi::CORE_PREF_ANY);
    }
    if policy.strike_test && policy.strikes == 0 {
        let outcome = with_sd_boot_control_kicking(false, |mmc, table| boot_control::begin_boot_attempt(
            mmc, table, pal_arm64::wall_clock_secs_kernel(),
        ));
        kprintln!("[boot-ctrl] strike test: {:?}", outcome);
    }
    loop {
        sched_arm64::yield_if_requested();
        super::uart8250::try_drain(256);
        // The fault owner is writing the persistent report and owns the
        // watchdog. Do not start a competing handoff or touch its UART.
        if pstore_console::faulted() {
            // SAFETY: stop the responder until the watchdog resets the SoC.
            unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
            continue;
        }
        board.poll_work(&mut link, &mut upload);
        board.work();
        board.poll_patch_answers(&mut link);
        board.poll_self_update(&mut link);
        board.poll_key_request();
        let deadline = TRIAL_DEADLINE_NS.load(Ordering::Acquire);
        if deadline != 0 && timer::monotonic_ns() > deadline {
            // The trial never committed: reset, and the next boot rolls it back.
            kprintln!("[self-update] the trial boot did not commit in time; resetting");
            kexec::quiesce_and_reset(&mut link.nic);
        }
        poll_reboot_request(&mut link, &wdt);
        let now = timer::monotonic_ns();
        if !board.stability_committed && commit_retries < 3 && now >= next_commit_ns && boot_healthy(policy) {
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
                    board.stability_committed = true;
                    kprintln!("[boot-ctrl] committed stable (strikes=0, seq={seq})");
                }
                Some(Err(e)) => {
                    commit_retries += 1;
                    next_commit_ns = timer::monotonic_ns().saturating_add(2_000_000_000);
                    kprintln!("[boot-ctrl] commit_boot_stable err: {e:?}");
                }
            }
        }
        if network.net_timeout_ns == 0 || link.heard_peer || now.saturating_sub(serve_start_ns) < network.net_timeout_ns {
            wdt.kick();
        } else {
            let dbg = link.nic.debug_summary();
            super::uart8250::fatal(|w| {
                let _ = writeln!(w, "[net-timeout] {dbg}");
            });
        }
        let (src, payload) = match link.poll(&mut rx) {
            LinkPoll::Maintenance(src, payload) => (src, payload),
            LinkPoll::Progress => continue,
            LinkPoll::Idle => {
                // Without the card's interrupt an upload is worth a core.
                if can_park && !import_interrupted() && (gmac_safe::LINE.can_park() || !upload.active(now)) {
                    let mut until = u64::MAX;
                    if deadline != 0 { until = until.min(deadline.saturating_add(1)); }
                    if !board.stability_committed && commit_retries < 3 { until = until.min(next_commit_ns.max(now + HEALTH_LOOK_NS)); }
                    if board.awaits_answer { until = until.min(now + ANSWER_LOOK_NS); }
                    if network.net_timeout_ns != 0 && !link.heard_peer { until = until.min(serve_start_ns.saturating_add(network.net_timeout_ns)); }
                    link.wait_idle(until);
                }
                continue;
            }
        };
        if payload.starts_with(&ota::OTA_POOL_MAGIC) {
            board.pool_packet(&mut link, src, payload);
        } else if let Some((h, data)) = net::parse_chunk(payload) {
            upload.accept(&mut board, &mut link, src, h, data);
        } else if payload.starts_with(&ota::OTA_MAGIC) {
            // Emergency commands borrow the RX frame: neither a frame copy nor
            // an asynchronous receipt can be allocated on an exhausted heap.
            let kind = payload.first_chunk().map(OtaHeader::from_bytes).and_then(|h| h.push_kind());
            if matches!(kind, Some(PushKind::Ping | PushKind::ReadPstore | PushKind::StoreRead | PushKind::Reboot | PushKind::CacheClear)) {
                board.dispatch(&mut link, src, payload);
            } else {
                let mut frame = Vec::new();
                if frame.try_reserve_exact(payload.len()).is_err() {
                    let seq = payload.first_chunk().map(OtaHeader::from_bytes).map_or(0, |h| h.seq);
                    link.ack(src, OtaStatus::OutOfMemory, seq, 0);
                } else {
                    frame.extend_from_slice(payload);
                    board.receive(&mut link, src, frame);
                }
            }
        }
    }
}

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use super::sched_arm64;
use super::{ota_patch, raw_net};

static NO_BOOT_ELF: AtomicBool = AtomicBool::new(false);
static AUTO_LOADING: AtomicBool = AtomicBool::new(false);

struct PeriphBoot {
    /// The resident to start, `None` for the kernel's own diagnostic screen.
    resident: Option<BootResident>,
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
    super::dho900_display::draw_safe_mode_notice(strikes);
}

/// What this boot starts, and its image on the way in. Safe mode takes the shared resident.
fn prepare_boot_app(policy: Stage2Policy) -> (Option<BootResident>, Option<jit_image_load::Preload>) {
    let picked = if policy.safe_mode {
        with_store_kicking(shared_resident_key).map(|key| key.map(|key| BootResident { key, pair: None, trial: false }))
            .map_err(ResidentReject::Store)
    } else {
        boot_resident(UpdateCaller::Responder).and_then(|r| match with_store_kicking(|s| s.stat_kv(r.key)) {
            Ok(found) => Ok(found.map(|_| r)),
            Err(e) => Err(ResidentReject::Store(e)),
        })
    };
    if let Err(e) = &picked { kprintln!("[jit] this slot's resident is refused: {:?}", e); }
    NO_BOOT_ELF.store(matches!(picked, Ok(None)), Ordering::Release);
    let cores = super::psci::online_count();
    if cores < 2 { kprintln!("[smp] only core 0 online: no app, OTA stays reachable"); }
    let resident = picked.ok().flatten();
    let resident = resident.filter(|_| boot_launches_app(policy.no_app, true, cores));
    let preload = resident.and_then(|r| {
        sched_arm64::enable_big_cores_for_os(true);
        AUTO_LOADING.store(true, Ordering::Release);
        jit_image_load::spawn_preload(r.key)
    });
    (resident, preload)
}

extern "C" fn boot_peripherals_and_jit(arg: *mut u8) {
    // SAFETY: `arg` is the leaked `Box<PeriphBoot>` of the one spawn of this thread, which owns it.
    let PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, resident, preload } = *unsafe { Box::from_raw(arg.cast::<PeriphBoot>()) };
    if let Some(resident) = resident {
        super::dho900_display::release_to_userspace();
        super::dho900_hw::release_to_userspace();
        // Allocate and bind the boot splash framebuffer and power on Mali PD_GPU (<1 ms).
        let fb_ok = super::dho900_display::init_fb_early(epoch, boot_ms, cpu_mc);
        if fb_ok {
            super::dho900_display::update_boot_splash(100, jit_image_load::LOADING_JIT, false);
            if policy.safe_mode { show_safe_mode_notice(policy.strikes); }
        }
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
        // The panel is on its way first; USB enumerates behind the JIT load.
        start_usb_after_net(dtb);
        super::boot_prof::mark("usb_started");
        let splash = jit_image_load::Splash::Boot;
        let name = ota::store_key(resident.key).unwrap_or("the store");
        let loaded = preload.map(jit_image_load::Preload::finish);
        let launch = jit_image_load::verify_resident(&resident).and_then(|()| match loaded {
            Some(elf) => jit_image_load::start_jit_host(&elf?, name, splash),
            None => pal_arm64::start_jit_host_from_store(resident.key, splash),
        });
        match launch {
            Ok(_) | Err("JIT image absent") => {}
            Err(e) => {
                kprintln!("[jit] boot image: {}", e);
                if fb_ok {
                    super::dho900_display::update_boot_splash(100, e, true);
                }
            }
        }
        AUTO_LOADING.store(false, Ordering::Release);
        return;
    }
    start_usb_after_net(dtb);
    super::boot_prof::mark("usb_started");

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
        if makepad_os_core::safe_hw::poll_bounded(timer::monotonic_ns, 3_000_000_000, 3_000_000,
            || Ok(HW_INIT_DONE.load(Ordering::Acquire).then_some(())), || sched_arm64::yield_now()).is_err() {
            kprintln!("[hw] diagnostic init still pending");
            return;
        }
    } else {
        super::dho900_hw::init();
    }
    super::dho900_display::refresh_chrome();
}

use alloc::{borrow::Cow, boxed::Box};
use super::{mm_heap, mmu, pal_arm64, boot_store::{with_store, StoreDev}, rk3399_boot::{with_store_kicking, with_store_kicking_unless_faulted}};
use makepad_os_core::{
    arm64::kexec_image_size, hal::HalError,
    ota::Sha256, self_update::{BootDecision, SelfUpdateRecord, UpdateHandoff, UpdatePhase, TICKET_KEY},
    store::{BlockDevice, Store},
};

const DIRECT: u8 = UpdateHandoff::DIRECT;

pub(super) fn boot_ticket<D: BlockDevice>(s: &mut Store<'_, D>, epoch: u64, pa: u64, key: Option<&[u8; 32]>) -> Option<UpdateHandoff> {
    let mut b = [0; UpdateHandoff::SIZE];
    if s.get_kv(TICKET_KEY, &mut b).ok()? != b.len() { return None; }
    UpdateHandoff::decode(&b, key?, epoch, pa)
}

// The responder shares journal operations with OTA workers and PAL callers.
// Only the responder may service the watchdog while waiting for STORE.
fn stage(header: &OtaHeader, payload: &[u8], epoch: u64, device_key: &[u8; 32]) -> Result<u32, OtaStatus> {
    if kexec_image_size(payload).is_none() { return Err(OtaStatus::BadPayload); }
    let slot = header.target_slot;
    if usize::from(slot) >= SLOTS.len() { return Err(OtaStatus::BadPayload); }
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
    stage_verified(&mut record, slot, header.sha256, payload, epoch, device_key)?;
    record.arm_trial(header.pending_tries).map_err(|_| OtaStatus::BadPayload)?;
    persist(UpdateCaller::Background, &record, device_key)?;
    Ok(u32::from(slot))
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
    let key = SLOTS.get(usize::from(slot)).ok_or(OtaStatus::BadPayload)?;
    let bytes = with_store_kicking(|s| pal_arm64::read_store_value(s, key)).map_err(storage_error)?;
    if Sha256::digest(&bytes) != digest { return Err(OtaStatus::BadDigest); }
    Ok(bytes)
}

fn select_boot(key: &[u8; 32]) -> Result<BootTarget, OtaStatus> {
    let mut r = match with_store_kicking(|s| SelfUpdateRecord::read_authenticated(s, key)) {
        Ok(r) => r,
        Err(HalError::NotFound) => return Ok(BootTarget::Factory(None)),
        Err(e) => return Err(storage_error(e)),
    };
    let previous = r.generation();
    if let BootDecision::BootTrial(slot) = r.on_boot_start() {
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

// The responder admits one asynchronous worker at a time. Its result
// remains here until acknowledged, then the upload caches its own copy.
static WORK_RESULT: AtomicU64 = AtomicU64::new(0);

fn work_result() -> Option<Verdict> {
    let v = WORK_RESULT.load(Ordering::Acquire);
    (v != 0).then(|| Verdict { status: OtaStatus::from_u16((v >> 32) as u16), detail: v as u32 })
}

struct Work {
    frame: Vec<u8>, key: [u8; 32], seal_key: [u8; 32], epoch: u64,
}

extern "C" fn do_work(arg: *mut u8) {
    let work = unsafe { Box::from_raw(arg.cast::<Work>()) };
    let result = ota::verify_frame(&work.frame).and_then(|(header, payload)| {
        authorize_ota_header(Some(&work.key), &header)?;
        if header.flags & OTA_FLAG_DRY_RUN != 0 { return Err(OtaStatus::BadPayload); }
        match header.push_kind() {
            Some(PushKind::StartJit) => {
                let key = if payload.is_empty() { ota::RESIDENT_WIRE_KEY } else { ota::store_key(payload).ok_or(OtaStatus::BadPayload)? };
                let key = match SHARED_RESIDENT_KEYS.contains(&key.as_bytes()) {
                    true => with_store(|s| installed_resident_key(s)).map_err(storage_error)?,
                    false => key.as_bytes(),
                };
                pal_arm64::start_jit_host_from_store(key, jit_image_load::Splash::Off).map(|tid| tid as u32).map_err(|_| OtaStatus::BadElf)
            }
            Some(PushKind::KernelSlotStage) => stage(&header, payload, work.epoch, &work.seal_key),
            Some(PushKind::StorePut) => {
                let (key, data) = ota::split_store_put(payload).ok_or(OtaStatus::BadPayload)?;
                if reserved_key(key.as_bytes()) { return Err(OtaStatus::BadPayload); }
                // The device's own key never changes over the network.
                if OTA_KEY_PATHS.contains(&key.as_bytes()) { return Err(OtaStatus::Protected); }
                if key == "/sys/std.bundle" {
                    use makepad_os_core::store::{Bundle, EXTENT_KIND_STD_BUNDLE, STORE_EXTENT_ID_STD_BUNDLE};
                    Bundle::parse(data).map_err(|_| OtaStatus::BadPayload)?;
                    with_store(|s| {
                        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                        s.stage_put_extent(STORE_EXTENT_ID_STD_BUNDLE, data, EXTENT_KIND_STD_BUNDLE)?;
                        s.commit()?;
                        s.flush()
                    }).map_err(storage_error)?;
                    return Ok(data.len() as u32);
                }
                if key == "/sys/git.pack" || key == "/sys/commercial.pack" {
                    use makepad_os_core::store::{
                        GitPackExtentHeader, EXTENT_KIND_GIT_PACK,
                        STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL,
                    };
                    let header = GitPackExtentHeader::decode(data, data.len() as u64).map_err(|_| OtaStatus::BadPayload)?;
                    let len = header.total_len().map_err(|_| OtaStatus::BadPayload)?;
                    let id = if key == "/sys/git.pack" { STORE_EXTENT_ID_GIT_PACK } else { STORE_EXTENT_ID_GIT_PACK_COMMERCIAL };
                    let src = data.get(..len as usize).ok_or(OtaStatus::BadPayload)?;
                    with_store(|s| {
                        if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
                        s.stage_put_extent(id, src, EXTENT_KIND_GIT_PACK)?;
                        if id == STORE_EXTENT_ID_GIT_PACK {
                            let branch = header.branch_str().ok_or(HalError::Corrupt)?.as_bytes();
                            let end = 5 + branch.len();
                            let mut sym = [0; 46];
                            sym[..5].copy_from_slice(b"ref: ");
                            sym[5..end].copy_from_slice(branch);
                            sym[end] = b'\n';
                            s.stage_put_kv(b"/git/HEAD", &sym[..=end])?;
                            sym[..5].copy_from_slice(b"/git/");
                            const HEX: &[u8; 16] = b"0123456789abcdef";
                            let mut oid = [b'\n'; 41];
                            for (i, &b) in header.head_commit_oid.iter().enumerate() {
                                oid[i * 2] = HEX[(b >> 4) as usize];
                                oid[i * 2 + 1] = HEX[(b & 0xf) as usize];
                            }
                            s.stage_put_kv(&sym[..end], &oid)?;
                            s.stage_put_kv(b"/git/shallow", &oid)?;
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
                    let key = raw_put_key(s, key.as_bytes(), data)?;
                    check_raw_put(key)?;
                    s.put_kv(key, data)?;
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
    WORK_RESULT.store((1 << 63) | (u64::from(v.status as u16) << 32) | u64::from(v.detail), Ordering::Release);
    raw_net::wake_service();
}

fn worker_core() -> Option<usize> {
    // Leave workers unpinned so the scheduler can honor their core preferences.
    None
}

struct Pending { peer: Endpoint, header: OtaHeader, sent: bool }

impl Board<'_> {
    /// A source patch, authenticated as every store write is, for the image's patch service.
    /// The service answers it (`poll_patch_answers`); until then the patch has no verdict and
    /// a repeat of it gets nothing.
    fn receive_patch(&mut self, link: &mut Link, peer: Endpoint, frame: &[u8]) -> (u32, Option<Verdict>) {
        let seq = frame.get(12..16).map_or(0, |v| u32::from_le_bytes(v.try_into().unwrap()));
        let checked = ota::verify_frame(frame)
            .and_then(|(header, payload)| authorize_ota_header(self.ota_key.as_ref(), &header).map(|()| (header, payload)));
        let received = match checked {
            Ok((header, payload)) => self.patches.receive(peer, &header, payload, ota_patch::queue),
            Err(status) => Err(status),
        };
        match received {
            Ok(Received::Queued | Received::Pending) => {
                self.awaits_answer = true;
                (seq, None)
            }
            Ok(Received::Answered { status, detail, text }) => {
                link.answer_patch(peer, seq, status, detail, text);
                (seq, Some(Verdict { status, detail }))
            }
            Err(status) => {
                link.ack(peer, status, seq, 0);
                (seq, Some(Verdict { status, detail: 0 }))
            }
        }
    }

    /// A repeated last chunk of the patch in hand: its answer again, once it has one.
    fn repeat_patch(&self, link: &mut Link, peer: Endpoint, header: &OtaHeader) {
        if let Some(Received::Answered { status, detail, text }) = self.patches.repeat(peer, header) {
            link.answer_patch(peer, header.seq, status, detail, text);
        }
    }

    /// Sends the answers the image's patch service left, and keeps the last for repeats.
    fn poll_patch_answers(&mut self, link: &mut Link) {
        while let Some(len) = ota_patch::next_answer_len() {
            if self.answer.len() < len {
                let need = len.max(ANSWER_MAX_LEN) - self.answer.len();
                // The record waits in its ring for a later pass.
                if self.answer.try_reserve_exact(need).is_err() { return; }
                self.answer.resize(len.max(ANSWER_MAX_LEN), 0);
            }
            let Some(n) = ota_patch::take_answer(&mut self.answer) else { return };
            let Some(answer) = Answer::decode(&self.answer[..n]) else { continue };
            if self.patches.answered(&answer) { self.awaits_answer = false; }
            link.answer_patch(answer.peer(), answer.meta.seq, answer.status, answer.detail, answer.text);
        }
    }

    fn poll_work(&mut self, link: &mut Link, upload: &mut Upload) {
        let Some(p) = self.pending.as_mut().filter(|p| !p.sent) else { return };
        let Some(v) = work_result() else { return };
        if upload.peer == Some(p.peer) && upload.first == Some(p.header) {
            if let Some((_, _, receipt)) = &mut upload.completed { *receipt = Some(v); }
        }
        p.sent = link.ack(p.peer, v.status, p.header.seq, v.detail);
    }

    fn receive(&mut self, link: &mut Link, peer: Endpoint, frame: Vec<u8>) -> (u32, Option<Verdict>) {
        let head = frame.first_chunk().map(OtaHeader::from_bytes);
        if head.is_some_and(|h| served(h.push_kind())) {
            return self.receive_patch(link, peer, &frame);
        }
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
                        let verdict = work_result();
                        if let Some(v) = verdict { link.ack(peer, v.status, h.seq, v.detail); }
                        return (h.seq, verdict);
                    }
                    if !p.sent { result = Err(OtaStatus::InternalError); }
                }
            }
            if result.is_ok() {
                result = self.ota_key.zip(self.seal_key).ok_or(OtaStatus::BadSignature).and_then(|(key, seal_key)| {
                    let work = mm_heap::try_box(Work { frame, key, seal_key, epoch: self.epoch }).map_err(|_| OtaStatus::OutOfMemory)?;
                    let raw = Box::into_raw(work);
                    self.pending = None;
                    WORK_RESULT.store(0, Ordering::Release);
                    if sched_arm64::spawn_kernel_thread(do_work, raw.cast(), worker_core()).is_some() {
                        self.pending = Some(Pending { peer, header: h, sent: false });
                        return Ok(());
                    }
                    // SAFETY: only a successfully spawned worker consumes the pointer.
                    unsafe { drop(Box::from_raw(raw)) };
                    Err(OtaStatus::OutOfMemory)
                });
            }
            let Err(status) = result else { return (h.seq, None) };
            link.ack(peer, status, h.seq, 0);
            return (h.seq, Some(Verdict { status, detail: 0 }));
        }
        let (seq, v) = self.dispatch(link, peer, &frame);
        (seq, Some(v))
    }

    fn plan_with_dtb<'a>(&'a self, image: &'a [u8], dtb: DtbMemRegion) -> Result<(kexec::Prepared<'a>, u64), OtaStatus> {
        let t = self.trampoline.as_ref().ok_or(OtaStatus::OutOfMemory)?;
        self.slots.iter().find_map(|s| kexec::Prepared::new(t, image, core::slice::from_ref(s), dtb).map(|p| (p, s.base)))
            .ok_or(OtaStatus::BadPayload)
    }

    fn plan<'a>(&'a self, image: &'a [u8]) -> Result<(kexec::Prepared<'a>, u64), OtaStatus> {
        self.plan_with_dtb(image, self.dtb)
    }

    fn handoff_dtb(&mut self) -> Result<DtbMemRegion, OtaStatus> {
        if !self.stability_committed {
            return Ok(self.dtb);
        }
        if let Some(dtb) = self.clean_dtb {
            return Ok(dtb);
        }
        // SAFETY: the boot memory map reserves the input DTB; its direct mapping survives alias release.
        let blob = unsafe { core::slice::from_raw_parts(mmu::phys_to_virt(self.dtb.base) as *const u8, self.dtb.size as usize) };
        let has_stale_strike = makepad_os_core::dtb::DtbView::parse(blob)
            .ok()
            .and_then(|v| v.chosen_bootargs())
            .is_some_and(|args| bootargs_tokens(args).any(|t| t.starts_with("mkp_strikes=") || t.starts_with("mkp_safe=")));
        if !has_stale_strike {
            return Ok(self.dtb);
        }
        let (dtb, _order) = patch_dtb_frames(self.dtb, false, |args| {
            rewrite_bootargs(args, &["mkp_strikes=", "mkp_safe="], None)
        }).map_err(|e| {
            kprintln!("[ota] cannot strip stale strike bootargs: {}", e);
            if e == "no low memory for patched DTB" { OtaStatus::OutOfMemory } else { OtaStatus::InternalError }
        })?;
        self.clean_dtb = Some(dtb);
        Ok(dtb)
    }

    fn prepare_handoff<'a>(&'a mut self, next: &'a NextImage<'_>) -> Result<kexec::Prepared<'a>, OtaStatus> {
        let dtb = self.handoff_dtb()?;
        let (plan, dest) = self.plan_with_dtb(&next.image, dtb)?;
        let key = self.seal_key.as_ref().ok_or(OtaStatus::BadSignature)?;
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
        commit_booted(UpdateCaller::Responder, self.booted, self.seal_key.as_ref())
    }
}

/// Confirms this boot's trial (repeating a done commit is harmless) and ends its deadline.
// --- kernel self-update through the PAL (version 9, slots 91..=94) -------------------------------
//
// The same journal and slots as the OTA responder above. A trial jump needs the responder's
// trampoline and NIC, so the PAL asks for it and the responder loop does it
// (`poll_self_update`). The RK3399 watchdog keeps running across the jump: a trial that hangs
// before its responder kicks it resets the board. A trial that runs but never commits resets at
// its deadline. Either way the next boot finds the trial spent and keeps the committed slot.

use makepad_os_core::ota_phrase::{OtaKeyText, OTA_KEY_FILE_MAX, OTA_KEY_PATHS};
use makepad_os_core::self_update::{check_stage_image, roll_back_journal, rollback_target, installed_resident_key, raw_put_key, shared_resident_key, SHARED_RESIDENT_KEYS, KernelImageKind, ResidentReject, RollbackRefusal, TRIAL_TIMEOUT_KEY};

static REBOOT_REQUEST: AtomicU32 = AtomicU32::new(0);
static REBOOT_REPLY: AtomicU32 = AtomicU32::new(PENDING);

pub(super) fn pal_reboot_mode(mode: u32) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if mode > makepad_os_core::abi::REBOOT_MODE_MAX { return -SU_EINVAL; }
    let _busy = match SelfUpdateBusy::take() { Ok(b) => b, Err(e) => return e };
    REBOOT_REPLY.store(PENDING, Ordering::Release);
    // Zero is idle, including when the requested mode is REBOOT_NORMAL (zero).
    REBOOT_REQUEST.store(mode + 1, Ordering::Release);
    raw_net::wake_service();
    wait_request(&REBOOT_REQUEST, &REBOOT_REPLY)
}

/// A key file for the responder, which owns the keys in force.
struct NewKey { file: [u8; OTA_KEY_FILE_MAX], len: usize, key: [u8; 32] }

static NEW_KEY: RankedIrqSpinLock<Option<NewKey>, Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(None);
static NEW_KEY_IDENT: AtomicU64 = AtomicU64::new(0);
static KEY_REQUEST: AtomicU32 = AtomicU32::new(0);
static KEY_REPLY: AtomicU32 = AtomicU32::new(PENDING);

/// Stores the device's new OTA key and answers to it from the next packet on.
pub(super) fn put_ota_key(file: &[u8], text: &OtaKeyText) -> Result<u64, i32> {
    let _busy = SelfUpdateBusy::take()?;
    let mut new = NewKey { file: [0; OTA_KEY_FILE_MAX], len: file.len(), key: derived_ota_key(text) };
    new.file.get_mut(..file.len()).ok_or(-SU_EINVAL)?.copy_from_slice(file);
    *NEW_KEY.lock() = Some(new);
    KEY_REPLY.store(PENDING, Ordering::Release);
    KEY_REQUEST.store(1, Ordering::Release);
    raw_net::wake_service();
    match wait_request(&KEY_REQUEST, &KEY_REPLY) {
        0 => Ok(NEW_KEY_IDENT.load(Ordering::Acquire)),
        e => Err(e),
    }
}

fn soc_errno(e: SocError) -> i32 {
    match e {
        SocError::NoDevice => -19,
        SocError::InvalidArg => -SU_EINVAL,
        _ => -SU_EIO,
    }
}

/// Leaves safe mode for good: the next boot starts with no strikes. A card without Stage-1 has
/// no strike record to clear.
fn clear_strikes(wall: u64) -> Result<(), i32> {
    match with_installed_stage1(|mmc, table| boot_control::clear_strikes_by_user(mmc, table, wall)) {
        Ok(_) | Err(SocError::NoDevice) => Ok(()),
        Err(e) => Err(soc_errno(e)),
    }
}

/// Makes the kernel the last confirmed update replaced active again, once its slot reads back
/// as the image that was confirmed away. Writes nothing when it refuses.
fn roll_back_kernel() -> Result<(), i32> {
    let key = SELF_UPDATE_KEY_MATERIAL.lock().ok_or(-SU_EPERM)?;
    let rolled = with_store_kicking(|s| {
        let rolled = roll_back_journal(s, &key, |s, target| {
            pal_arm64::read_store_value(s, SLOTS[usize::from(target.slot)])
                .is_ok_and(|img| check_stage_image(KernelImageKind::Arm64Image, &img, &target.sha256).is_ok())
        });
        if rolled.is_ok() { s.flush()?; }
        Ok(rolled)
    }).map_err(|_| -SU_EIO)?;
    let slot = rolled.map_err(RollbackRefusal::errno)?;
    kprintln!("[safe-mode] rolled back to the kernel in slot {}", slot);
    Ok(())
}

fn poll_reboot_request(link: &mut Link, wdt: &Watchdog<PhysMmio>) {
    use makepad_os_core::abi::{REBOOT_NORMAL, REBOOT_RESET_LOCAL, REBOOT_RETRY_NORMAL, REBOOT_ROLLBACK_KERNEL, REBOOT_SAFE_MODE, REBOOT_STOCK_ANDROID};
    let Some(mode) = REBOOT_REQUEST.swap(0, Ordering::AcqRel).checked_sub(1) else { return };
    wdt.kick();
    let wall = pal_arm64::wall_clock_secs_kernel();
    let result = match mode {
        REBOOT_NORMAL => {
            if store_free(wdt) { let _ = with_store_kicking(|s| s.flush()); }
            Ok(())
        }
        REBOOT_STOCK_ANDROID => with_installed_stage1(|mmc, table|
            boot_control::revert_to_stock_android(mmc, table, BootReason::UserRequestedRevert, wall)).map(|_| stock_chirps()).map_err(soc_errno),
        REBOOT_SAFE_MODE => with_installed_stage1(|mmc, table| boot_control::arm_safe_mode_next(mmc, table, wall)).map(|_| ()).map_err(soc_errno),
        REBOOT_RETRY_NORMAL => clear_strikes(wall),
        REBOOT_RESET_LOCAL => with_store_kicking(|s| {
            let deleted = s.reset_local_state_with(|| wdt.kick())?;
            s.flush()?;
            wdt.kick();
            Ok(deleted)
        }).map_err(|_| -SU_EIO).and_then(|deleted| {
            kprintln!("[safe-mode] deleted {} /overlay and /cache keys", deleted);
            clear_strikes(wall)
        }),
        REBOOT_ROLLBACK_KERNEL => roll_back_kernel().and_then(|()| {
            wdt.kick();
            clear_strikes(wall)
        }),
        _ => Err(-SU_EINVAL),
    };
    let rc = match result {
        Ok(()) => kexec::quiesce_and_reset(&mut link.nic),
        Err(e) => e,
    };
    REBOOT_REPLY.store(rc as u32, Ordering::Release);
    sched_arm64::futex_wake(REBOOT_REPLY.as_ptr(), u32::MAX);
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
        answer_kexec(rc);
    }

    fn poll_key_request(&mut self) {
        if KEY_REQUEST.swap(0, Ordering::AcqRel) == 0 { return; }
        let new = NEW_KEY.lock().take();
        let rc = new.ok_or(-SU_EINVAL).and_then(|new| self.replace_key(&new)).err().unwrap_or(0);
        KEY_REPLY.store(rc as u32, Ordering::Release);
        sched_arm64::futex_wake(KEY_REPLY.as_ptr(), u32::MAX);
    }

    /// The key file and, where the key seals them, the journal's records change in one commit.
    fn replace_key(&mut self, new: &NewKey) -> Result<(), i32> {
        // A worker holds the keys it started with.
        if !matches!(self.work(), WorkState::Idle) || !store_free(self.wdt) { return Err(-SU_EBUSY); }
        let seals = !self.sealed_by_bootargs;
        let old = self.seal_key;
        let (ident, flushed) = with_store_kicking(|s| {
            if !s.device().is_ota_writable() { return Err(HalError::Unsupported); }
            if seals { makepad_os_core::self_update::stage_reseal(s, old.as_ref(), &new.key)?; }
            let ident = s.put_kv_ident(OTA_KEY_PATHS[0], &new.file[..new.len])?;
            Ok((ident, s.flush()))
        }).map_err(|e| -pal_arm64::errno(e))?;
        self.ota_key = Some(new.key);
        if seals {
            self.seal_key = self.ota_key;
            *SELF_UPDATE_KEY_MATERIAL.lock() = self.ota_key;
        }
        NEW_KEY_IDENT.store(ident, Ordering::Release);
        kprintln!("[ota] /etc/ota.key replaced: in force now");
        flushed.map_err(|e| -pal_arm64::errno(e))
    }

    fn trial_kexec(&mut self, link: &mut Link, budget_ms: u32) -> i32 {
        if !matches!(self.admit(PushKind::KernelKexec), Admission::Run) {
            return -SU_EBUSY;
        }
        let Some(key) = self.seal_key else { return -SU_EPERM };
        let mut r = match read_journal(UpdateCaller::Responder, &key) {
            Ok(r) if r.phase() == UpdatePhase::Verified => r,
            Ok(_) => return -SU_ENOENT,
            Err(e) => return e,
        };
        let slot = r.pending_slot();
        if self.booted.is_some_and(|t| t.slot == slot) {
            return -SU_EPERM;
        }
        // Nothing is spent on a trial that could not leave this kernel. Its memory size is only
        // in its header, so this one's stands in until the image is read back.
        let size = r.pending_size().max(super::mmu::kernel_image_len());
        if !kexec::has_destination(size, self.slots, self.dtb) || !kexec::gpu_can_quiesce() {
            kprintln!("[self-update] slot {} not tried: no safe handoff now", slot);
            return -SU_EBUSY;
        }
        if r.arm_trial(1).is_err() {
            return -SU_EIO;
        }
        if let Err(e) = persist(UpdateCaller::Responder, &r, &key) {
            return ota_errno(e);
        }
        // Spends the attempt and reads the slot back against its digest.
        let mut next = match select_boot(&key) {
            Ok(BootTarget::Image(n)) if n.slot == slot => n,
            Ok(BootTarget::Image(NextImage { record: Some(r), .. }) | BootTarget::Factory(Some(r))) => {
                let _ = persist(UpdateCaller::Responder, &r, &key);
                kprintln!("[self-update] slot {} could not be read back: rolled back", slot);
                return -SU_EIO;
            }
            Ok(_) => return -SU_EIO,
            Err(e) => return ota_errno(e),
        };
        let generation = next.record.as_ref().map_or(0, SelfUpdateRecord::generation);
        let digest = next.record.as_ref().map_or([0; 32], SelfUpdateRecord::pending_sha256);
        let checked = check_stage_image(KernelImageKind::Arm64Image, &next.image, &digest);
        let budget = trial_budget(budget_ms, generation);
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
                    let _ = persist(UpdateCaller::Responder, r, &key);
                }
                kprintln!("[self-update] trial kexec into slot {} failed ({}): rolled back", slot, e);
                e
            }
        }
    }
}
