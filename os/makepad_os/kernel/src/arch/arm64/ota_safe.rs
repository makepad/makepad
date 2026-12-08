//! Single-owner polled responder. A retransmitted last upload chunk repeats the verdict.
//! The final verdict is enqueued before DMA, timers or other cores are stopped.
use super::{gmac_safe::Gmac, kexec, psci, pstore_console, rk3399_boot::{PhysMmio, RAMOOPS}, timer};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, BootNetwork, KEXEC_MAX_BYTES},
    dtb::DtbMemRegion,
    net_proto::{self as net, ChunkAssembler, ChunkHeader, ChunkStep, Endpoint, Packet, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{self, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_HEADER_LEN},
};
use makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog;

struct Link {
    nic: Gmac,
    me: Endpoint,
    ident: u16,
    epoch: u32,
}

impl Link {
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
}

#[derive(Clone, Copy)]
struct Verdict {
    status: OtaStatus,
    detail: u32,
}

impl Board<'_> {
    fn dispatch(&self, link: &mut Link, peer: Endpoint, frame: &[u8]) -> (u32, Verdict) {
        let seq = frame.get(12..16).map_or(0, |v| u32::from_le_bytes(v.try_into().unwrap()));
        let mut verdict = Verdict { status: OtaStatus::Ok, detail: 0 };
        let mut snapshot = Vec::new();
        let mut next = None;
        let mut reboot = false;
        let result = ota::verify_frame(frame).and_then(|(header, payload)| {
            authorize_ota_header(self.ota_key.as_ref(), &header)?;
            if (AUTO_LOADING.load(Ordering::Acquire) || self.pending.as_ref().is_some_and(|p| p.receipt.result().is_none()))
                && matches!(header.push_kind(), Some(PushKind::CommitSlot | PushKind::Reboot | PushKind::KernelKexec)) {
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
                        b"console" => (pstore_console::CONSOLE_SIZE, pstore_console::console_read_snapshot),
                        b"" => (RAMOOPS.size as usize, pstore_console::crash_read_snapshot),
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
                Some(PushKind::Reboot) if payload.is_empty() && header.flags & OTA_FLAG_DRY_RUN == 0 => {
                    let key = self.ota_key.as_ref().ok_or(OtaStatus::BadSignature)?;
                    let pending_receipt = |s: &mut Store<'_, StoreDev>| {
                        self.slots.iter().find_map(|slot| boot_ticket(s, self.epoch.wrapping_add(1), slot.base, Some(key)))
                    };
                    match select_boot(key, pending_receipt)? {
                        BootTarget::Factory(r) => {
                            if let Some(r) = r { persist(&r, key)?; }
                            reboot = true;
                        }
                        BootTarget::Image(n) => next = Some(n),
                    }
                }
                Some(PushKind::Ping | PushKind::Reboot | PushKind::CommitSlot) => return Err(OtaStatus::BadPayload),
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
                kexec::exec_arm64_image(&mut link.nic, plan);
            }
            if reboot {
                link.nic.drain_and_stop();
                psci::system_reset();
            }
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

const NO_PEER_RECOVERY_NS: u64 = 35_000_000_000;

pub fn serve(network: BootNetwork, epoch: u64, slots: &[DtbMemRegion], dtb: DtbMemRegion, wdt: Watchdog<PhysMmio>) -> ! {
    let booted = with_store(|s| {
        let t = boot_ticket(s, epoch, mmu::kernel_pa(), network.ota_key.as_ref());
        if let Some(proof) = t {
            use makepad_os_core::abi::{BOOT_FLAG_AB_CONFIG, BOOT_FLAG_KEXEC, BOOT_FLAG_ROLLED_BACK, BOOT_FLAG_TRIAL_BOOT};
            let mut flags = BOOT_FLAG_KEXEC;
            if let Some(key) = network.ota_key.as_ref().filter(|_| proof.slot < 2) {
                let r = SelfUpdateRecord::read_authenticated(s, key)?;
                if proof.generation != r.generation() { return Err(HalError::Corrupt); }
                flags |= BOOT_FLAG_AB_CONFIG;
                if r.phase() == UpdatePhase::TrialBoot { flags |= BOOT_FLAG_TRIAL_BOOT; }
                if r.phase() == UpdatePhase::RolledBack { flags |= BOOT_FLAG_ROLLED_BACK; }
            }
            s.delete_kv(TICKET_KEY)?;
            pal_arm64::set_boot_identity(u32::from(if proof.slot == DIRECT { 0 } else { proof.slot }), flags);
        }
        Ok(t)
    }).ok().flatten();
    let mut board = Board { trampoline: kexec::Trampoline::new(), slots, dtb, ota_key: network.ota_key, booted, epoch, pending: None };
    let nic = match Gmac::start(network.mac) {
        Ok(nic) => nic,
        Err(e) => super::uart8250::fatal(|w| {
            let _ = writeln!(w, "[gmac] {e}");
        }),
    };
    super::rk3399_boot::chirp(15);
    timer::delay_us(40_000);
    super::rk3399_boot::chirp(15);
    let me = Endpoint::new(network.mac, network.ipv4.ip, NET_SAFE_UDP_PORT);
    kprintln!("[net] polling {}.{}.{}.{}:{}", me.ip[0], me.ip[1], me.ip[2], me.ip[3], me.port);
    let mut link = Link { nic, me, ident: 0, epoch: epoch as u32 };
    super::rk3399_boot::release_boot_aliases();
    if let Some(key) = board.ota_key.as_ref().filter(|_| board.booted.is_none()) {
        match select_boot(key, |_| None) {
            Ok(BootTarget::Image(n)) => match board.prepare_handoff(&n) {
                Ok(plan) => kexec::exec_arm64_image(&mut link.nic, plan),
                Err(e) => kprintln!("[ota] cannot boot journal image: {:?}", e),
            },
            Ok(BootTarget::Factory(Some(r))) => {
                if let Err(e) = persist(&r, key) { kprintln!("[ota] rollback journal: {:?}", e); }
            }
            Err(e) => kprintln!("[ota] boot journal: {:?}", e),
            _ => {}
        }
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
    AUTO_LOADING.store(true, Ordering::Release);
    if sched_arm64::spawn_kernel_thread(autoboot_jit, core::ptr::null_mut(), worker_core()).is_none() {
        AUTO_LOADING.store(false, Ordering::Release);
    }
    loop {
        sched_arm64::yield_if_requested();
        board.poll_work(&mut link);
        if tx_len.is_none() { tx_len = RAW_TX.pop(&mut tx); }
        if tx_len.is_some_and(|n| link.nic.tx_frame(&tx[..n])) { tx_len = None; }
        if pstore_console::faulted() {
            loop {
                core::hint::spin_loop();
            }
        }
        if heard_peer || timer::monotonic_ns().saturating_sub(serve_start_ns) < NO_PEER_RECOVERY_NS {
            wdt.kick();
        } else {
            let dbg = link.nic.debug_summary();
            super::uart8250::fatal(|w| {
                let _ = writeln!(w, "[net-timeout] {dbg}");
            });
        }
        let Some(n) = link.nic.poll_rx(&mut rx) else {
            super::dho900_hw::poll();
            super::dho900_display::tick_frame();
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
use makepad_os_core::sync::{SpscByteRing, TicketSpinLock};
use super::sched_arm64;

static RAW_RX: SpscByteRing = SpscByteRing::new();
static RAW_TX: SpscByteRing = SpscByteRing::new();
static READER: TicketSpinLock<()> = TicketSpinLock::new(());
static WRITER: TicketSpinLock<()> = TicketSpinLock::new(());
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
    unsafe { core::ptr::copy_nonoverlapping(mac.to_le_bytes().as_ptr(), out, 6) };
    0
}

pub extern "C" fn net_tx_frame(frame: *const u8, len: usize) -> i32 {
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    if frame.is_null() || !(net::ETH_HDR_LEN..=ETH_MAX_FRAME).contains(&len) { return -22; }
    let data = unsafe { core::slice::from_raw_parts(frame, len) };
    let _writer = WRITER.lock();
    if RAW_TX.push(&[data]) { 0 } else { -11 }
}

pub extern "C" fn net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    if MAC.load(Ordering::Acquire) == 0 { return -19; }
    if out.is_null() { return -22; }
    RX_ATTACHED.store(true, Ordering::Release);
    let dst = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    loop {
        let seq = RX_SEQ.load(Ordering::Acquire);
        {
            let _reader = READER.lock();
            if let Some(n) = RAW_RX.pop(dst).or_else(|| RAW_RX.peek_len()) { return n as i64; }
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

static AUTO_LOADING: AtomicBool = AtomicBool::new(false);

extern "C" fn autoboot_jit(_: *mut u8) {
    let _kernel = super::sched_arm64::critical_section();
    match super::pal_arm64::start_jit_host_from_store(ota::DEFAULT_JIT_KEY.as_bytes()) {
        Ok(_) | Err("JIT image absent") => {}
        Err(e) => kprintln!("[jit] boot image: {}", e),
    }
    AUTO_LOADING.store(false, Ordering::Release);
}

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
use super::{mmu, pal_arm64, rk3399_boot::{with_store, StoreDev}};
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

fn persist(r: &SelfUpdateRecord, key: &[u8; 32]) -> Result<(), OtaStatus> {
    with_store(|s| { r.stage_authenticated(s, key)?; s.commit() }).map_err(storage_error)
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
    let key = *SLOTS.get(slot as usize).ok_or(OtaStatus::BadPayload)?;
    let mut record = with_store(|s| {
        if !matches!(s.device(), StoreDev::Ram(_)) { return Err(HalError::Unsupported); }
        match SelfUpdateRecord::read_authenticated(s, device_key) {
            Ok(r) => Ok(r), Err(HalError::NotFound) => Ok(SelfUpdateRecord::default()), Err(e) => Err(e),
        }
    }).map_err(storage_error)?;
    if record.phase() == UpdatePhase::Armed && record.pending_slot() == slot && record.pending_sha256() == header.sha256
        && record.tries_remaining() == header.pending_tries.clamp(1, 5) {
        return Ok(u32::from(slot));
    }
    let next = epoch.max(record.active_epoch()).checked_add(1).ok_or(OtaStatus::InternalError)?;
    record.begin_stage(slot, header.sha256, payload.len() as u64, next).map_err(|_| OtaStatus::BadPayload)?;
    persist(&record, device_key)?;
    with_store(|s| s.put_kv(key, payload)).map_err(storage_error)?;
    // Verify the store's read path (data CRC and SHA-256), not the receive buffer.
    let actual = pal_arm64::read_store_value(key).map_err(storage_error)?;
    record.mark_verified(Sha256::digest(&actual)).map_err(|_| OtaStatus::BadDigest)?;
    persist(&record, device_key)?;
    record.arm_trial(header.pending_tries).map_err(|_| OtaStatus::BadPayload)?;
    persist(&record, device_key)?;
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
    let bytes = pal_arm64::read_store_value(SLOTS[slot as usize]).map_err(storage_error)?;
    if Sha256::digest(&bytes) != digest { return Err(OtaStatus::BadDigest); }
    Ok(bytes)
}

fn select_boot(key: &[u8; 32], prepared: impl FnOnce(&mut Store<'_, StoreDev>) -> Option<UpdateHandoff>) -> Result<BootTarget, OtaStatus> {
    let (mut r, prepared) = match with_store(|s| Ok((SelfUpdateRecord::read_authenticated(s, key)?, prepared(s)))) {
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
    let _kernel = super::sched_arm64::critical_section();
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
                with_store(|s| {
                    if !matches!(s.device(), StoreDev::Ram(_)) { return Err(HalError::Unsupported); }
                    s.put_kv(key.as_bytes(), data)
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
    (1..super::MAX_CPUS).find(|&c| psci::CPUS[c].online.load(Ordering::Acquire)
        && psci::role(c) == makepad_os_core::hal::CoreRole::OsJit)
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
        let saved = with_store(|s| {
            if !matches!(s.device(), StoreDev::Ram(_)) { return Err(HalError::Unsupported); }
            if let Some(r) = &next.record { r.stage_authenticated(s, key)?; }
            s.stage_put_kv(TICKET_KEY, &marker)?;
            s.commit()
        });
        match saved {
            Ok(()) => {}
            Err(HalError::NotFound | HalError::Unsupported) if next.slot == DIRECT => {}
            Err(e) => return Err(storage_error(e)),
        }
        Ok(plan)
    }

    fn commit(&self) -> Result<u32, OtaStatus> {
        let proof = self.booted.filter(|t| t.slot < 2).ok_or(OtaStatus::BadPayload)?;
        let key = self.ota_key.as_ref().ok_or(OtaStatus::BadSignature)?;
        with_store(|s| {
            let mut r = SelfUpdateRecord::read_authenticated(s, key)?;
            let previous = r.generation();
            let slot = proof.confirm(&mut r).map_err(|_| HalError::InvalidArg)?;
            if r.generation() != previous {
                r.stage_authenticated(s, key)?;
                s.commit()?;
            }
            Ok(u32::from(slot))
        }).map_err(storage_error)
    }
}
