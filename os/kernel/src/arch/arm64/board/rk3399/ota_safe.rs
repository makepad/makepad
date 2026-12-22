//! Single-owner polled responder. A retransmitted last upload chunk repeats the verdict.
//! The final verdict is enqueued before DMA, timers or other cores are stopped.
use super::update::*;
use super::{gmac_safe::Gmac, jit_image_load, kexec, pstore_console, rk3399_boot::PhysMmio, timer};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, BootNetwork, KEXEC_MAX_BYTES},
    dtb::DtbMemRegion,
    net_proto::{self as net, ChunkAssembler, ChunkHeader, ChunkStep, Endpoint, Packet, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{self, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_HEADER_LEN},
    ota_patch::{Answer, PatchDesk, Received, ANSWER_MAX_LEN},
    pool_wire::Cancel,
    store::OVERLAY_SOURCE_PREFIXES,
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
    heard_peer: bool,
    tx: [u8; ETH_MAX_FRAME],
    tx_len: Option<usize>,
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
            tx: [0; ETH_MAX_FRAME], tx_len: None, reply: [0; ETH_MAX_FRAME], rx_overruns: 0,
        }
    }

    /// Keep the raw bridge and the diagnostic UI moving between maintenance
    /// packets, including while the pool decoder pulls its next bytes.
    fn poll<'a>(&mut self, rx: &'a mut [u8; ETH_MAX_FRAME]) -> Option<(Endpoint, &'a [u8])> {
        if self.tx_len.is_none() { self.tx_len = raw_net::pop_raw_tx(&mut self.tx); }
        if self.tx_len.is_some_and(|n| self.nic.tx_frame(&self.tx[..n])) { self.tx_len = None; }
        super::dho900_hw::poll();
        super::dho900_display::tick_frame();
        let n = self.nic.poll_rx(rx)?;
        if let Ok(packet) = net::parse_frame(&rx[..n]) {
            if let Some(len) = net::auto_reply(&self.me, &packet, self.ident, &mut self.reply) {
                self.heard_peer = true;
                self.nic.tx_frame(&self.reply[..len]);
                return None;
            }
            if let Packet::Udp { src, dst, payload } = packet {
                if dst == self.me {
                    self.heard_peer = true;
                    return Some((src, payload));
                }
            }
        }
        if !raw_net::push_raw_rx(&rx[..n]) {
            self.rx_overruns = self.rx_overruns.saturating_add(1);
            if self.rx_overruns.is_power_of_two() { kprintln!("[net] raw RX overruns {}", self.rx_overruns); }
        }
        None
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
        let selector = makepad_os_core::jit_manifest::POOL_SELECTOR_KEY.as_bytes();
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
            if import_interrupted() || timer::monotonic_ns().saturating_sub(self.last_progress) >= 3_000_000_000 {
                return None;
            }
            self.wdt.kick();
            sched_arm64::yield_if_requested();
            let Some((src, payload)) = self.link.poll(&mut rx) else { continue };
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
    ota_key: Option<[u8; 32]>,
    booted: Option<UpdateHandoff>,
    epoch: u64,
    pending: Option<Pending>,
    // The single responder owns this buffer across the snapshot and all its TX chunks.
    snapshot: Vec<u8>,
    // A verified selector write survives a failed TX enqueue. Reuse its counter on a retry.
    stock_receipt: Option<(Endpoint, u32, u32)>,
    // A delayed retry of a clear must not delete any subsequent StorePut.
    cache_receipt: Option<(Endpoint, u32, u32)>,
    overlay_receipt: Option<(Endpoint, u32, u32)>,
    /// The last source patch queued for the image's patch service, and its answer.
    patches: PatchDesk,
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

enum Reset { Factory, Stock, OutOfMemory }

impl Board<'_> {
    fn pool_packet(&mut self, link: &mut Link, peer: Endpoint, bytes: &[u8]) {
        use makepad_os_core::{jit_manifest::POOL_SELECTOR_KEY, ota::pool::{decode, Op}};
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
            let selector = POOL_SELECTOR_KEY.as_bytes();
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
            if (AUTO_LOADING.load(Ordering::Acquire) || (self.pending.is_some() && work_result().is_none()))
                && matches!(header.push_kind(), Some(PushKind::CommitSlot | PushKind::Reboot | PushKind::RebootStock | PushKind::KernelKexec | PushKind::CacheClear | PushKind::ClearOverlaySrc))
            {
                return Err(OtaStatus::InternalError);
            }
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
                        b"threads" => {
                            _preemption = Some(sched_arm64::defer_preemption());
                            sched_arm64::dump_threads_to(&mut self.snapshot)
                        }
                        b"" => pstore_console::crash_read_snapshot(&mut self.snapshot),
                        _ => return Err(OtaStatus::BadPayload),
                    };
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
                    reset = Some(Reset::Stock);
                }
                Some(PushKind::Reboot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    let key = self.ota_key.as_ref().ok_or(OtaStatus::BadSignature)?;
                    let pending_receipt = |s: &mut Store<'_, StoreDev>| {
                        self.slots.iter().find_map(|slot| boot_ticket(s, self.epoch.wrapping_add(1), slot.base, Some(key)))
                    };
                    match PushKind::Reboot.kexec_or_reset(select_boot(key, pending_receipt))? {
                        Some(BootTarget::Factory(r)) => {
                            if let Some(r) = r { persist(UpdateCaller::Responder, &r, key)?; }
                            let _ = with_store_kicking(|s| s.flush());
                            reset = Some(Reset::Factory);
                        }
                        Some(BootTarget::Image(n)) => next = Some((PushKind::Reboot, n)),
                        None => reset = Some(Reset::OutOfMemory),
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
                handoff = kind.kexec_or_reset(self.prepare_handoff(image))?;
                if handoff.is_none() { reset = Some(Reset::OutOfMemory); }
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
            // The journal and receipt retain any prepared trial for a retry.
            return (seq, Verdict { status: OtaStatus::InternalError, detail: 0 });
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
    fn accept(&mut self, board: &mut Board, link: &mut Link, peer: Endpoint, h: ChunkHeader, data: &[u8]) {
        if h.offset == 0 && h.seq == 0 {
            let Some(head) = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes) else { return };
            let total = h.total_len as usize;
            if head.magic != ota::OTA_MAGIC
                || head.version != ota::OTA_VERSION
                || head.header_crc32 != head.compute_crc32()
                || head.payload_len as usize + OTA_HEADER_LEN != total
                || !matches!(head.push_kind(), Some(PushKind::KernelKexec | PushKind::StorePut | PushKind::KernelSlotStage | PushKind::JitSourcePatch))
            {
                link.ack(peer, OtaStatus::BadPayload, head.seq, 0);
                return;
            }
            let max_payload = match head.push_kind() {
                Some(PushKind::StorePut) => ota::STORE_PUT_MAX_BYTES,
                Some(PushKind::JitSourcePatch) => ota_patch::MAX_PATCH,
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
                match self.first.filter(|first| first.push_kind() == Some(PushKind::JitSourcePatch)) {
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
    use makepad_os_core::arm64::parse_ota_key;
    let img = with_store_kicking(|s| pal_arm64::read_store_value(s, b"/boot/kernel.Image")).map_err(|_| "kernel image unavailable")?;
    let digest = with_store_kicking(|s| pal_arm64::read_store_value(s, b"/boot/kernel.sha256")).map_err(|_| "kernel digest unavailable")?;
    let expected = core::str::from_utf8(&digest).ok().and_then(|s| parse_ota_key(s.trim_ascii())).ok_or("invalid kernel digest")?;
    if Sha256::digest(&img) != expected || kexec_image_size(&img).is_none() { return Err("invalid store kernel"); }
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
    if let Some(key) = network.ota_key.as_ref().filter(|_| policy.safe_mode) {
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
        ota_key: network.ota_key,
        booted,
        epoch,
        pending: None,
        snapshot,
        stock_receipt: None,
        cache_receipt: None,
        overlay_receipt: None,
        patches: PatchDesk::default(),
        answer: Vec::new(),
        stability_committed: !policy.safe_mode && policy.strikes == 0 && !policy.strike_test,
        clean_dtb: None,
    };
    super::rk3399_boot::release_boot_aliases();
    if let Some(key) = board.ota_key.filter(|_| !policy.safe_mode && board.booted.is_none()) {
        match select_boot(&key, |_| None) {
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
    let (launch_app, preload) = prepare_boot_app(policy);
    let mut link = Link::start(&network, epoch);
    let mut rx = [0; ETH_MAX_FRAME];
    let mut upload = Upload::default();
    let serve_start_ns = timer::monotonic_ns();
    raw_net::init_raw_bridge(network.mac);
    let args = PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, launch_app, preload };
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
        board.poll_patch_answers(&mut link);
        board.poll_self_update(&mut link);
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
        let Some((src, payload)) = link.poll(&mut rx) else { continue };
        if payload.starts_with(&ota::OTA_POOL_MAGIC) {
            board.pool_packet(&mut link, src, payload);
        } else if let Some((h, data)) = net::parse_chunk(payload) {
            upload.accept(&mut board, &mut link, src, h, data);
        } else if payload.starts_with(&ota::OTA_MAGIC) {
            // Emergency commands borrow the RX frame: neither a frame copy nor
            // an asynchronous receipt can be allocated on an exhausted heap.
            let kind = payload.first_chunk().map(OtaHeader::from_bytes).and_then(|h| h.push_kind());
            if matches!(kind, Some(PushKind::Ping | PushKind::ReadPstore | PushKind::Reboot | PushKind::CacheClear)) {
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
    super::dho900_display::draw_safe_mode_notice(strikes);
}

fn prepare_boot_app(policy: Stage2Policy) -> (bool, Option<jit_image_load::Preload>) {
    let boot_elf = with_store_kicking(|s| s.stat_kv(ota::DEFAULT_JIT_KEY.as_bytes()));
    NO_BOOT_ELF.store(matches!(boot_elf, Ok(None)), Ordering::Release);
    let cores = super::psci::online_count();
    if cores < 2 { kprintln!("[smp] only core 0 online: no app, OTA stays reachable"); }
    let launch_app = boot_launches_app(policy.no_app, matches!(boot_elf, Ok(Some(_))), cores);
    let preload = if launch_app {
        sched_arm64::enable_big_cores_for_os(true);
        AUTO_LOADING.store(true, Ordering::Release);
        jit_image_load::spawn_preload(ota::DEFAULT_JIT_KEY.as_bytes())
    } else { None };
    (launch_app, preload)
}

extern "C" fn boot_peripherals_and_jit(arg: *mut u8) {
    let PeriphBoot { epoch, boot_ms, cpu_mc, dtb, policy, launch_app, preload } = *unsafe { Box::from_raw(arg.cast::<PeriphBoot>()) };
    if launch_app {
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
        let launch = match preload {
            Some(preload) => preload.finish().and_then(|elf| jit_image_load::start_jit_host(&elf, ota::DEFAULT_JIT_KEY, splash)),
            None => pal_arm64::start_jit_host_from_store(ota::DEFAULT_JIT_KEY.as_bytes(), splash),
        };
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
    stage_verified(&mut record, slot, header.sha256, payload, epoch, device_key, &[])?;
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

// The responder admits one asynchronous worker at a time. Its result
// remains here until acknowledged, then the upload caches its own copy.
static WORK_RESULT: AtomicU64 = AtomicU64::new(0);

fn work_result() -> Option<Verdict> {
    let v = WORK_RESULT.load(Ordering::Acquire);
    (v != 0).then(|| Verdict { status: OtaStatus::from_u16((v >> 32) as u16), detail: v as u32 })
}

struct Work {
    frame: Vec<u8>, key: [u8; 32], epoch: u64,
}

extern "C" fn do_work(arg: *mut u8) {
    let work = unsafe { Box::from_raw(arg.cast::<Work>()) };
    let result = ota::verify_frame(&work.frame).and_then(|(header, payload)| {
        authorize_ota_header(Some(&work.key), &header)?;
        if header.flags & OTA_FLAG_DRY_RUN != 0 { return Err(OtaStatus::BadPayload); }
        match header.push_kind() {
            Some(PushKind::StartJit) => {
                let key = if payload.is_empty() { ota::DEFAULT_JIT_KEY } else { ota::store_key(payload).ok_or(OtaStatus::BadPayload)? };
                pal_arm64::start_jit_host_from_store(key.as_bytes(), jit_image_load::Splash::Off).map(|tid| tid as u32).map_err(|_| OtaStatus::BadElf)
            }
            Some(PushKind::KernelSlotStage) => stage(&header, payload, work.epoch, &work.key),
            Some(PushKind::StorePut) => {
                let (key, data) = ota::split_store_put(payload).ok_or(OtaStatus::BadPayload)?;
                if reserved_key(key.as_bytes()) { return Err(OtaStatus::BadPayload); }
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
                    check_raw_put(key.as_bytes())?;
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
    WORK_RESULT.store((1 << 63) | (u64::from(v.status as u16) << 32) | u64::from(v.detail), Ordering::Release);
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
            Ok(Received::Queued | Received::Pending) => (seq, None),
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
            self.patches.answered(&answer);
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
        if head.is_some_and(|h| h.push_kind() == Some(PushKind::JitSourcePatch)) {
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
                result = self.ota_key.ok_or(OtaStatus::BadSignature).and_then(|key| {
                    let work = mm_heap::try_box(Work { frame, key, epoch: self.epoch }).map_err(|_| OtaStatus::OutOfMemory)?;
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
// --- kernel self-update through the PAL (version 9, slots 91..=94) -------------------------------
//
// The same journal and slots as the OTA responder above. A trial jump needs the responder's
// trampoline and NIC, so the PAL asks for it and the responder loop does it
// (`poll_self_update`). The RK3399 watchdog keeps running across the jump: a trial that hangs
// before its responder kicks it resets the board. A trial that runs but never commits resets at
// its deadline. Either way the next boot finds the trial spent and keeps the committed slot.

use makepad_os_core::self_update::{check_stage_image, roll_back_journal, rollback_target, KernelImageKind, RollbackRefusal, TRIAL_TIMEOUT_KEY};

static REBOOT_REQUEST: AtomicU32 = AtomicU32::new(0);
static REBOOT_REPLY: AtomicU32 = AtomicU32::new(PENDING);

pub(super) fn pal_reboot_mode(mode: u32) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -SU_EPERM; }
    if mode > makepad_os_core::abi::REBOOT_MODE_MAX { return -SU_EINVAL; }
    let _busy = match SelfUpdateBusy::take() { Ok(b) => b, Err(e) => return e };
    REBOOT_REPLY.store(PENDING, Ordering::Release);
    // Zero is idle, including when the requested mode is REBOOT_NORMAL (zero).
    REBOOT_REQUEST.store(mode + 1, Ordering::Release);
    wait_request(&REBOOT_REQUEST, &REBOOT_REPLY)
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
            let _ = with_store_kicking(|s| s.flush());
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

    fn trial_kexec(&mut self, link: &mut Link, budget_ms: u32) -> i32 {
        if AUTO_LOADING.load(Ordering::Acquire) || (self.pending.is_some() && work_result().is_none()) {
            return -SU_EBUSY;
        }
        let Some(key) = self.ota_key else { return -SU_EPERM };
        let mut r = match read_journal(UpdateCaller::Responder, &key) {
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
        if let Err(e) = persist(UpdateCaller::Responder, &r, &key) {
            return ota_errno(e);
        }
        // Spends the attempt and reads the slot back against its digest.
        let mut next = match select_boot(&key, |_| None) {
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
                    let _ = persist(UpdateCaller::Responder, r, &key);
                }
                kprintln!("[self-update] trial kexec into slot {} failed ({}): rolled back", slot, e);
                e
            }
        }
    }
}
