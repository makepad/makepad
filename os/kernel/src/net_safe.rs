//! The safe-mode responder: the part of the kernel that still answers when everything above it
//! is broken. One thread on any OsJit core, UDP port 9000 on `NET_GUEST_IP`, OTA frames in, acks
//! out.
//!
//! It alone owns the NIC queues. What it does not answer itself (an ARP
//! request, a ping, an OTA datagram) it copies into a ring for the resident image's network
//! domain, if that has asked for frames: one copy, no waiting, and a frame that finds the
//! ring full or nobody attached is dropped, as on any wire. The domain can stall, crash or
//! be replaced, and this thread answers all the same.
//!
//! It is ahead-of-time compiled kernel code that depends on nothing a JIT or an application
//! can wedge. Its packet buffers are static; a pushed frame larger than 64 KiB is put together
//! in a demand-paged window of its own, whose frames go back when the frame is handled. The
//! locks it does take are the brief spin locks of the frame allocator and
//! the page tables, and the block driver's per-request mutex when a slot is committed.
//!
//! A frame arrives whole in one datagram (`MKPO`), or as a numbered chunk stream (`MKPU`,
//! stop-and-wait: every chunk is answered with `ChunkAck` and the bytes received so far). The
//! frame's CRC-32 and SHA-256 are checked before anything acts on it.
//!
//! Copies one record per frame into or out of each PAL ring. The service sleeps on the
//! network interrupt or a TX kick, and wakes the PAL receiver once per forwarded batch.

use crate::arch::x86_64::hardware_reboot;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::watchdog;
use crate::arch::x86_64::RacyCell;
use crate::dev::{console, net};
use crate::mm::{self, vmm, PAGE_SIZE};
use crate::sched;
use crate::sched::mutex::KMutex;
use crate::sched::futex::{futex_wait, futex_wake};
use crate::arch::x86_64::{KLock, RankedKLock};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{BootSlotConfig, CORE_PREF_ANY, NET_GUEST_IP, NET_SAFE_UDP_PORT, OTA_MAGIC, SCHED_CLASS_INTERACTIVE};
use makepad_os_core::elf::{ParsedElf64, EM_X86_64};
use makepad_os_core::hal::{HalError, PageFlags};
use makepad_os_core::lockdep::rank;
use makepad_os_core::safe_hw::{drain_bounded, poll_bounded};
use makepad_os_core::net_proto::{
    auto_reply, build_arp, build_chunk, build_udp, forged_ipv4_address, internet_checksum, next_hop_ip, parse_chunk, parse_frame, rewrite_ipv4_dst, rewrite_ipv4_src_and_dst_mac, ChunkAssembler,
    ChunkHeader, ChunkStep, Endpoint, HeldFrames, NeighborCache, Packet, ARP_OP_REPLY, ARP_OP_REQUEST, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETHERTYPE_IPV4, ETH_HDR_LEN,
    ETH_MAX_FRAME, ICMP_ECHO_REPLY, IPV4_HDR_LEN, IP_PROTO_TCP, IP_PROTO_UDP, MAC_BROADCAST, TCP_HDR_LEN, UDP_HDR_LEN,
};
use makepad_os_core::ota::{split_patch_payload, verify_frame, OtaAck, OtaHeader, OtaPatchMeta, OtaStatus, PushKind, OTA_ACK_LEN, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_FLAG_SIGNED};
use makepad_os_core::ota::{verify_prefix, Maintenance, OTA_CHALLENGE};
use makepad_os_core::store::{read_boot_slot, write_boot_slot, BlockDevice, STORE_BLOCK_SIZE, STORE_BOOT_SLOT_B};
use makepad_os_core::sync::SpscByteRing;

/// The static reassembly buffer: a chunk stream up to this long needs no memory at all.
const SMALL_STREAM_LEN: usize = 64 << 10;
/// The demand-paged window for longer streams, and so the largest frame that can be pushed.
pub const STREAM_WINDOW_LEN: u64 = 256 << 20;
/// Source patches wait here for the patch service.
const PATCH_RING_LEN: usize = 4 << 20;
/// One MiB for each direction, in adjacent kernel-private reservations.
const NET_RING_LEN: usize = 1 << 20;
const TX_BASE: u64 = vmm::VA_NET_RX_RING_BASE + NET_RING_LEN as u64;
const BATCH: usize = 64;
/// Safety net if a TX completion races interrupt re-arming.
const TX_RETRY_NS: u64 = 100_000;
/// The start of an OTA header, through its CRC: tells a repeated stream from a new one.
const STREAM_KEY_LEN: usize = 24;
const IDLE_WAKE_NS: u64 = 100_000_000;
/// How long a reply may wait for a free transmit buffer before it is dropped.
const SEND_WAIT_NS: u64 = 20_000_000;
/// How long the last reply before a kexec or a reboot gets to leave the device.
const DRAIN_NS: u64 = 10_000_000;

/// What the responder has seen and done since boot.
pub struct Stats {
    pub pings: AtomicU32,
    pub pstore_reads: AtomicU32,
    pub commits: AtomicU32,
    pub patches: AtomicU32,
    pub streams: AtomicU32,
    pub arp_replies: AtomicU32,
    pub echo_replies: AtomicU32,
    /// Frames with a bad checksum or cut short, and datagrams that are no OTA traffic.
    pub rejected: AtomicU32,
    pub replies_dropped: AtomicU32,
    /// Frames handed to the image's network domain, and frames it lost to a full ring.
    pub forwarded: AtomicU32,
    pub net_rx_dropped: AtomicU32,
    /// Accepted frames discarded when a removable adapter disappears.
    pub net_tx_dropped: AtomicU32,
}

pub static STATS: Stats = Stats {
    pings: AtomicU32::new(0),
    pstore_reads: AtomicU32::new(0),
    commits: AtomicU32::new(0),
    patches: AtomicU32::new(0),
    streams: AtomicU32::new(0),
    arp_replies: AtomicU32::new(0),
    echo_replies: AtomicU32::new(0),
    rejected: AtomicU32::new(0),
    replies_dropped: AtomicU32::new(0),
    forwarded: AtomicU32::new(0),
    net_rx_dropped: AtomicU32::new(0),
    net_tx_dropped: AtomicU32::new(0),
};

static STARTED: AtomicBool = AtomicBool::new(false);
static IP_IDENT: AtomicU16 = AtomicU16::new(1);
/// Source patches for the patch service: the responder produces, one consumer takes.
static PATCH_RING: SpscByteRing = SpscByteRing::new();
/// Counts queued patches; the consumer sleeps on it.
static PATCH_SEQ: AtomicU32 = AtomicU32::new(0);
/// Frames for the image's network domain: the responder produces, one reader at a time takes.
static NET_RX_RING: SpscByteRing = SpscByteRing::new();
/// The NIC owner alone consumes. A PAL thread or patch service can become
/// the producer for one batch; overlapping calls return backpressure immediately.
static NET_TX_RING: SpscByteRing = SpscByteRing::new();
static TX_PRODUCER: AtomicBool = AtomicBool::new(false);
static SERVICE_SLEEPING: AtomicBool = AtomicBool::new(false);
static REPORT_STATUS: AtomicBool = AtomicBool::new(false);
/// Counts forwarded frames; the reader sleeps on it.
static NET_RX_SEQ: AtomicU32 = AtomicU32::new(0);
/// Held for one pop: the ring has one consumer, and the image may ask from several threads.
static NET_RX_READER: RankedKLock<(), { rank::IRQ_DEV }> = RankedKLock::new(());
/// Only one installer per ring and one patch reader. Unlike a frame, a
/// patch can be several MiB, so leave interrupts enabled for its copy.
static INSTALL: KMutex<(), { rank::KMUTEX_LIFECYCLE }> = KMutex::new(());
static PATCH_READER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static LAST_FEED_NS: AtomicU64 = AtomicU64::new(0);
/// Desklink TCP port: sustained outbound TLS payload frames feed the return-to-Linux watchdog.
const DESKLINK_TCP_PORT: u16 = 8790;

fn feed_watchdog() {
    // All eligible packets and authenticated commands run on the NIC owner.
    let now = monotonic_ns();
    let last = LAST_FEED_NS.load(Ordering::Relaxed);
    if last == 0 || now.saturating_sub(last) >= 100_000_000 {
        LAST_FEED_NS.store(now.max(1), Ordering::Relaxed);
        watchdog::system_feed();
    }
}

struct Scratch {
    auth: Access,
    tx: [u8; ETH_MAX_FRAME],
    datagram: [u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA],
    block: [u8; STORE_BLOCK_SIZE],
}

enum Access {
    Locked,
    LocalVm,
    Paired(Maintenance),
}

impl Access {
    fn load() -> Self {
        let mut bytes = [0; 32];
        let read = crate::store::with(|store| store.get_kv(b"/sys/ota_key", &mut bytes));
        if read == Ok(bytes.len()) && bytes != [0; 32] {
            let mut nonce = [0; 32];
            for word in nonce.chunks_exact_mut(8) {
                word.copy_from_slice(&crate::pal::random_u64().to_le_bytes());
            }
            kprintln!("[net-safe] authenticated maintenance ready");
            Self::Paired(Maintenance::new(bytes, nonce))
        } else if crate::boot_info().boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 {
            Self::LocalVm
        } else {
            kprintln!("[net-safe] no maintenance key, UDP commands disabled");
            Self::Locked
        }
    }

    fn authorize(&mut self, header: &OtaHeader, complete: bool) -> Result<(), OtaStatus> {
        match self {
            Self::Paired(auth) if complete => auth.accept(header),
            Self::Paired(auth) => auth.check(header),
            Self::LocalVm if header.flags & OTA_FLAG_SIGNED == 0 => Ok(()),
            _ => Err(OtaStatus::BadSignature),
        }
    }
}

/// The stream that just completed: its last chunk may arrive again when our answer was lost.
#[derive(Clone, Copy)]
struct Done {
    peer: Endpoint,
    key: [u8; STREAM_KEY_LEN],
    total: u32,
    ack: Option<(OtaStatus, u32, u32)>,
}

struct Streams {
    asm: ChunkAssembler,
    peer: Endpoint,
    /// Bytes of the window the current stream uses; 0 while it fits the static buffer.
    window_len: u64,
    done: Option<Done>,
}

struct Responder {
    rx: [u8; 2048],
    neighbors: NeighborCache<16>,
    held: HeldFrames<16>,
    small: [u8; SMALL_STREAM_LEN],
    scratch: Scratch,
    streams: Streams,
}

static RESPONDER: RacyCell<Responder> = RacyCell::new(Responder {
    rx: [0; 2048],
    neighbors: NeighborCache::new(),
    held: HeldFrames::new(),
    small: [0; SMALL_STREAM_LEN],
    scratch: Scratch { auth: Access::Locked, tx: [0; ETH_MAX_FRAME], datagram: [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA], block: [0; STORE_BLOCK_SIZE] },
    streams: Streams { asm: ChunkAssembler::new(), peer: Endpoint::new([0; 6], [0; 4], 0), window_len: 0, done: None },
});

/// This machine's address: the one the operator put on the boot volume (`BootInfo::net`),
/// else the fixed address of the test network.
pub fn local_ip() -> [u8; 4] {
    let cfg = crate::boot_info().net;
    if cfg.present != 0 {
        cfg.ip
    } else {
        NET_GUEST_IP
    }
}

fn local() -> Endpoint {
    Endpoint::new(net::mac(), local_ip(), NET_SAFE_UDP_PORT)
}

fn next_ident() -> u16 {
    IP_IDENT.fetch_add(1, Ordering::Relaxed)
}

/// Hands a frame to the device, waiting a little (spinning: the caller may hold the CPU for a
/// kexec) when every transmit buffer is in flight.
fn send_frame(nic: &mut net::Device, frame: &[u8]) -> bool {
    send_within(nic, frame, SEND_WAIT_NS)
}

fn send_within(nic: &mut net::Device, frame: &[u8], timeout_ns: u64) -> bool {
    let sent = frame.len() <= ETH_MAX_FRAME && poll_bounded(monotonic_ns, timeout_ns, 1_000_000, || {
        if !net::is_up() { return Ok(Some(false)); }
        Ok(nic.send(frame).then_some(true))
    }, || {
        vmm::service_shootdown();
        core::hint::spin_loop();
    }).unwrap_or(false);
    if !sent { STATS.replies_dropped.fetch_add(1, Ordering::Relaxed); }
    sent
}

/// Source-patch replies and self-test probes run outside the NIC service.
fn queue_control(frame: &[u8]) -> bool {
    let sent = poll_bounded(monotonic_ns, SEND_WAIT_NS, 1_000_000, || {
        Ok((enqueue(&[frame], Origin::Kernel) == 1).then_some(true))
    }, sched::yield_now).unwrap_or(false);
    if !sent { STATS.replies_dropped.fetch_add(1, Ordering::Relaxed); }
    sent
}

pub fn send_ack(peer: &Endpoint, status: OtaStatus, seq: u32, detail: u32) -> bool {
    acknowledge(None, peer, status, seq, detail)
}

/// The owner replies directly, including the last ACK when preemption is disabled.
fn acknowledge(nic: Option<&mut net::Device>, peer: &Endpoint, status: OtaStatus, seq: u32, detail: u32) -> bool {
    let mut frame = [0u8; 128];
    let ack = OtaAck::new(status, seq, crate::boot_info().boot_epoch as u32, detail).to_bytes();
    let Some(len) = build_udp(&mut frame, &local(), peer, next_ident(), &ack) else { return false };
    match nic {
        Some(nic) => send_frame(nic, &frame[..len]),
        None => queue_control(&frame[..len]),
    }
}

/// What follows the acknowledgement of a `ReadPstore`, or of a repeated source patch.
enum ReplyText {
    None,
    /// The crash log, read in place.
    CrashLog,
    /// A copy of the console's RAM ring, taken when the request was answered so its length
    /// stays what the acknowledgement said while the console goes on printing.
    Console(Vec<u8>),
    /// The patch service's answer to a source patch (`ota_patch_reply`).
    Patch(Arc<[u8]>),
}

/// A `ReadPstore` whose payload is this word asks for the console's RAM ring (what this boot
/// printed) instead of the crash log (what earlier boots died of).
const READ_CONSOLE: &[u8] = b"console";

fn console_snapshot() -> Option<Vec<u8>> {
    // The room is taken before the console's lock is: nothing allocates under it.
    let mut text = Vec::new();
    text.try_reserve_exact(console::RING_LEN).ok()?;
    text.resize(console::RING_LEN, 0);
    let used = console::with_ring(|older, newer| {
        let n = older.len() + newer.len();
        text[..older.len()].copy_from_slice(older);
        text[older.len()..n].copy_from_slice(newer);
        n
    });
    text.truncate(used);
    Some(text)
}

fn send_reply_text(nic: &mut net::Device, peer: &Endpoint, scratch: &mut Scratch, text: ReplyText) {
    match text {
        ReplyText::None => {}
        ReplyText::CrashLog => {
            let Some(log) = crate::pstore() else { return };
            let (older, newer) = log.text();
            send_text(nic, peer, scratch, older, newer);
        }
        ReplyText::Console(text) => send_text(nic, peer, scratch, &text, &[]),
        ReplyText::Patch(text) => send_text(nic, peer, scratch, &text, &[]),
    }
}

/// Text as `MKPU` chunks, oldest first. Not acknowledged: the reader asks again if it misses
/// one.
fn send_text(nic: &mut net::Device, peer: &Endpoint, scratch: &mut Scratch, older: &[u8], newer: &[u8]) {
    let start = monotonic_ns();
    let total = older.len() + newer.len();
    let mut piece = [0u8; CHUNK_MAX_DATA];
    let (mut offset, mut seq) = (0, 0);
    while offset < total {
        let len = (total - offset).min(CHUNK_MAX_DATA);
        for (i, byte) in piece[..len].iter_mut().enumerate() {
            let at = offset + i;
            *byte = if at < older.len() { older[at] } else { newer[at - older.len()] };
        }
        let header = ChunkHeader { seq, offset: offset as u32, total_len: total as u32 };
        let Some(n) = build_chunk(&mut scratch.datagram, header, &piece[..len]) else { return };
        let Some(frame_len) = build_udp(&mut scratch.tx, &local(), peer, next_ident(), &scratch.datagram[..n]) else { return };
        let left = SEND_WAIT_NS.saturating_sub(monotonic_ns().wrapping_sub(start));
        if !send_within(nic, &scratch.tx[..frame_len], left) {
            return;
        }
        offset += len;
        seq += 1;
    }
}

fn pstore_text_len() -> u32 {
    crate::pstore().map_or(0, |log| {
        let (older, newer) = log.text();
        (older.len() + newer.len()) as u32
    })
}

/// `CommitSlot`: the one place the booted slot is ever confirmed. The record lives in raw
/// blocks 2 and 3, read and written here without the store.
fn commit_slot(block: &mut [u8]) -> (OtaStatus, u32) {
    // No disk to keep a record on: the RAM disk is never one.
    let Some(mut dev) = crate::store::slot_device().filter(|dev| dev.block_count() > STORE_BOOT_SLOT_B) else {
        return (OtaStatus::UnsupportedKind, 0);
    };
    let Ok(current) = read_boot_slot(&mut dev, block) else { return (OtaStatus::InternalError, 0) };
    let mut config = current.map_or_else(BootSlotConfig::new_default, |rec| rec.config);
    let changed = config.confirm_boot_healthy(crate::boot_info().boot_slot as u8);
    if (changed || current.is_none()) && write_boot_slot(&mut dev, &config, block).is_err() {
        return (OtaStatus::InternalError, 0);
    }
    STATS.commits.fetch_add(1, Ordering::Relaxed);
    (OtaStatus::Ok, u32::from(config.active_slot))
}

/// A patch can take longer to compile than the sender's UDP retry interval. Remember the
/// last accepted request so repeating it only recovers its verdict. Never feed the watchdog
/// or enqueue another compilation on a retry.
struct LastPatch {
    peer: Endpoint,
    header: OtaHeader,
    ack: Option<(OtaStatus, u32)>,
    /// The text that followed the verdict (`ota_patch_reply`): a repeat gets it again.
    text: Option<Arc<[u8]>>,
}

static LAST_PATCH: KLock<Option<LastPatch>> = KLock::new(None);

pub fn send_patch_ack(peer: &Endpoint, status: OtaStatus, seq: u32, detail: u32) -> bool {
    answer_patch(peer, status, seq, detail, None)
}

/// The verdict on a patch with `text` after it: the ack's detail is the text's length.
pub fn send_patch_reply(peer: &Endpoint, status: OtaStatus, seq: u32, text: Arc<[u8]>) -> bool {
    answer_patch(peer, status, seq, text.len() as u32, Some(text))
}

fn answer_patch(peer: &Endpoint, status: OtaStatus, seq: u32, detail: u32, text: Option<Arc<[u8]>>) -> bool {
    // A replaced text is freed after the spin lock, never under it.
    let replaced = {
        let mut last = LAST_PATCH.lock();
        last.as_mut().filter(|last| last.peer == *peer && last.header.seq == seq).and_then(|last| {
            last.ack = Some((status, detail));
            core::mem::replace(&mut last.text, text.clone())
        })
    };
    drop(replaced);
    send_ack(peer, status, seq, detail) && text.is_none_or(|text| queue_text(peer, &text))
}

/// `send_text` from outside the NIC service: each chunk is queued as `queue_control` queues.
fn queue_text(peer: &Endpoint, text: &[u8]) -> bool {
    let mut datagram = [0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
    let mut frame = [0u8; ETH_MAX_FRAME];
    text.chunks(CHUNK_MAX_DATA).enumerate().all(|(i, piece)| {
        let header = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: text.len() as u32 };
        build_chunk(&mut datagram, header, piece)
            .and_then(|n| build_udp(&mut frame, &local(), peer, next_ident(), &datagram[..n]))
            .is_some_and(|len| queue_control(&frame[..len]))
    })
}

/// `JitSourcePatch`: queued for the patch service, which answers it. `None` when it is queued.
fn queue_patch(header: &OtaHeader, payload: &[u8], peer: &Endpoint) -> Option<(OtaStatus, u32)> {
    if split_patch_payload(payload).is_none() {
        return Some((OtaStatus::BadPayload, 0));
    }
    if !PATCH_RING.is_attached() {
        return Some((OtaStatus::UnsupportedKind, 0)); // no patch service is running
    }
    let meta = OtaPatchMeta { seq: header.seq, peer_ip: peer.ip, peer_mac: peer.mac, peer_port: peer.port }.to_bytes();
    if meta.len() + payload.len() + 4 > PATCH_RING_LEN {
        return Some((OtaStatus::PayloadTooLarge, 0));
    }
    let replaced = LAST_PATCH.lock().replace(LastPatch { peer: *peer, header: *header, ack: None, text: None });
    drop(replaced);
    if !PATCH_RING.push(&[&meta, payload]) {
        let replaced = LAST_PATCH.lock().take();
        drop(replaced);
        // The service is behind: the sender repeats the push.
        kprintln!("[net-safe] patch queue full, {} bytes refused", payload.len());
        return Some((OtaStatus::OutOfMemory, 0));
    }
    STATS.patches.fetch_add(1, Ordering::Relaxed);
    PATCH_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&PATCH_SEQ, 1);
    None
}

/// A pushed kernel, lent to the boot core's thread until `KEXEC_TURN` is idle again.
struct KexecJob<'a> {
    nic: &'a mut net::Device,
    header: &'a OtaHeader,
    payload: &'a [u8],
    peer: &'a Endpoint,
    status: OtaStatus,
}

const KEXEC_IDLE: u32 = 0;
const KEXEC_ASKED: u32 = 1;
static KEXEC_TURN: AtomicU32 = AtomicU32::new(KEXEC_IDLE);
static KEXEC_JOB: AtomicPtr<KexecJob<'static>> = AtomicPtr::new(core::ptr::null_mut());

/// A kexec can only be done from the boot core, and the NIC's thread may be on any. A thread
/// pinned there, started by the first push and kept for the next, does it and sends the last
/// acknowledgement, while this one waits. Returns only when the kexec failed.
fn kexec_on_boot_core(nic: &mut net::Device, header: &OtaHeader, payload: &[u8], peer: &Endpoint) -> OtaStatus {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.load(Ordering::Relaxed) {
        if sched::spawn(kexec_thread, 0, Some(0)).is_none() {
            return OtaStatus::OutOfMemory;
        }
        STARTED.store(true, Ordering::Relaxed);
    }
    let mut job = KexecJob { nic, header, payload, peer, status: OtaStatus::InternalError };
    KEXEC_JOB.store((&raw mut job).cast(), Ordering::Relaxed);
    KEXEC_TURN.store(KEXEC_ASKED, Ordering::Release);
    futex_wake(&KEXEC_TURN, 1);
    while KEXEC_TURN.load(Ordering::Acquire) == KEXEC_ASKED {
        futex_wait(&KEXEC_TURN, KEXEC_ASKED, None);
    }
    job.status
}

fn kexec_thread(_: usize) {
    loop {
        while KEXEC_TURN.load(Ordering::Acquire) != KEXEC_ASKED {
            futex_wait(&KEXEC_TURN, KEXEC_IDLE, None);
        }
        {
            // SAFETY: the NIC's thread published the job and touches neither it nor what it
            // borrows until the turn is idle again.
            let job = unsafe { &mut *KEXEC_JOB.load(Ordering::Relaxed) };
            let KexecJob { nic, header, payload, peer, status } = job;
            *status = crate::kexec::execute_kexec(payload, header, &mut |status, seq, detail| {
                acknowledge(Some(nic), peer, status, seq, detail);
                nic.drain_tx(DRAIN_NS);
            });
        }
        KEXEC_TURN.store(KEXEC_IDLE, Ordering::Release);
        futex_wake(&KEXEC_TURN, 1);
    }
}

struct Outcome {
    ack: Option<(OtaStatus, u32)>,
    text: ReplyText,
}

fn dispatch(nic: &mut net::Device, header: &OtaHeader, payload: &[u8], peer: &Endpoint, scratch: &mut Scratch) -> Outcome {
    let mut text = ReplyText::None;
    if header.push_kind() == Some(PushKind::JitSourcePatch) {
        if let Some((ack, patch)) = LAST_PATCH.lock().as_ref().filter(|last| last.peer == *peer && &last.header == header)
            .map(|last| (last.ack, last.text.clone())) {
            return Outcome { ack, text: patch.map_or(ReplyText::None, ReplyText::Patch) };
        }
    }
    if let Err(status) = scratch.auth.authorize(header, true) {
        return Outcome { ack: Some((status, 0)), text };
    }
    let ack = match header.push_kind() {
        Some(PushKind::Ping) => {
            feed_watchdog();
            STATS.pings.fetch_add(1, Ordering::Relaxed);
            Some((OtaStatus::Ok, mm::free_frames() as u32))
        }
        Some(PushKind::ReadPstore) if payload == READ_CONSOLE => match console_snapshot() {
            Some(snapshot) => {
                feed_watchdog();
                let len = snapshot.len() as u32;
                text = ReplyText::Console(snapshot);
                Some((OtaStatus::Ok, len))
            }
            None => Some((OtaStatus::OutOfMemory, 0)),
        },
        Some(PushKind::ReadPstore) => {
            feed_watchdog();
            STATS.pstore_reads.fetch_add(1, Ordering::Relaxed);
            text = ReplyText::CrashLog;
            Some((OtaStatus::Ok, pstore_text_len()))
        }
        Some(PushKind::CommitSlot) => {
            feed_watchdog();
            Some(commit_slot(&mut scratch.block))
        }
        Some(PushKind::KernelKexec) if header.flags & OTA_FLAG_DRY_RUN != 0 => {
            feed_watchdog();
            Some((ParsedElf64::parse(payload, EM_X86_64).map_or_else(crate::kexec::status_of, |_| OtaStatus::Ok), 0))
        }
        Some(PushKind::KernelKexec) => {
            feed_watchdog();
            Some((kexec_on_boot_core(nic, header, payload, peer), 0))
        }
        Some(PushKind::Reboot) => {
            acknowledge(Some(nic), peer, OtaStatus::Ok, header.seq, 0);
            nic.drain_tx(DRAIN_NS);
            hardware_reboot()
        }
        Some(PushKind::JitSourcePatch) => {
            feed_watchdog();
            queue_patch(header, payload, peer)
        }
        // Slot staging and framebuffer snapshots come with the slices that own them.
        _ => Some((OtaStatus::UnsupportedKind, 0)),
    };
    Outcome { ack, text }
}

/// Gives the window's frames back once its stream is handled or abandoned.
fn release_window(streams: &mut Streams) {
    if streams.window_len != 0 {
        let _ = vmm::vma_decommit(vmm::VA_SAFE_STREAM_BASE, streams.window_len.next_multiple_of(PAGE_SIZE));
        streams.window_len = 0;
    }
}

fn on_chunk(nic: &mut net::Device, streams: &mut Streams, small: &mut [u8], scratch: &mut Scratch, peer: Endpoint, header: ChunkHeader, data: &[u8]) {
    let first = header.seq == 0 && header.offset == 0;
    if let Some(done) = streams.done {
        let repeat = done.peer == peer && done.total == header.total_len && (!first || data.get(..STREAM_KEY_LEN) == Some(&done.key[..]));
        if !first || repeat {
            // A late chunk of the stream that is already handled: the answer again, nothing else.
            let ack = done.ack.map(|ack| (ack, None)).or_else(|| {
                let last = LAST_PATCH.lock();
                let patch = last.as_ref().filter(|p| p.peer == peer && p.header.to_bytes()[..STREAM_KEY_LEN] == done.key)?;
                patch.ack.map(|(status, detail)| ((status, patch.header.seq, detail), patch.text.clone()))
            });
            if let Some(((status, seq, detail), text)) = ack.filter(|_| repeat) {
                acknowledge(Some(nic), &peer, status, seq, detail);
                send_reply_text(nic, &peer, scratch, text.map_or(ReplyText::None, ReplyText::Patch));
            }
            return;
        }
    }
    if !first && peer != streams.peer {
        return; // a stream belongs to the sender that started it
    }
    if first {
        if let Err(status) = verify_prefix(data, header.total_len as usize).and_then(|h| scratch.auth.authorize(&h, false)) {
            acknowledge(Some(nic), &peer, status, header.seq, 0);
            return;
        }
        streams.done = None;
    }
    if streams.asm.starts_stream(header, data.len()) {
        release_window(streams);
        streams.asm.reset();
        streams.peer = peer;
        STATS.streams.fetch_add(1, Ordering::Relaxed);
        let total = u64::from(header.total_len);
        if total > small.len() as u64 {
            // The window's frames must leave room for what the frame is for (a kexec stages
            // the kernel a second time).
            let refusal = if total > STREAM_WINDOW_LEN {
                Some(OtaStatus::PayloadTooLarge)
            } else if total.div_ceil(PAGE_SIZE) >= mm::free_frames() as u64 / 2 {
                Some(OtaStatus::OutOfMemory)
            } else {
                None
            };
            if let Some(status) = refusal {
                acknowledge(Some(nic), &peer, status, header.seq, 0);
                return;
            }
            streams.window_len = total;
        }
    }
    let buf: &mut [u8] = if streams.window_len != 0 {
        // The window is this thread's alone; its pages appear as the chunks land in them.
        unsafe { core::slice::from_raw_parts_mut(vmm::VA_SAFE_STREAM_BASE as *mut u8, streams.window_len as usize) }
    } else {
        small
    };
    match streams.asm.push(header, data, buf) {
        ChunkStep::Progress { received } => {
            acknowledge(Some(nic), &peer, OtaStatus::ChunkAck, header.seq, received);
        }
        ChunkStep::Rejected(status) => {
            acknowledge(Some(nic), &peer, status, header.seq, 0);
            // A stream refused at its first chunk has nothing in its window to keep; one that
            // is under way keeps what it has for the chunks that follow.
            if streams.asm.received() == 0 {
                release_window(streams);
            }
        }
        ChunkStep::Complete { total } => {
            let frame = &buf[..total as usize];
            let mut key = [0u8; STREAM_KEY_LEN];
            key.copy_from_slice(&frame[..STREAM_KEY_LEN]);
            let (ack, text) = match verify_frame(frame) {
                Ok((ota, payload)) => {
                    let outcome = dispatch(nic, &ota, payload, &peer, scratch);
                    (outcome.ack.map(|(status, detail)| (status, ota.seq, detail)), outcome.text)
                }
                Err(status) => (Some((status, 0, 0)), ReplyText::None),
            };
            if let Some((status, seq, detail)) = ack {
                acknowledge(Some(nic), &peer, status, seq, detail);
            }
            send_reply_text(nic, &peer, scratch, text);
            streams.done = Some(Done { peer, key, total, ack });
            streams.asm.reset();
            release_window(streams);
        }
    }
}

fn on_datagram(nic: &mut net::Device, streams: &mut Streams, small: &mut [u8], scratch: &mut Scratch, peer: Endpoint, data: &[u8]) {
    if data == OTA_CHALLENGE {
        if let Access::Paired(auth) = &scratch.auth {
            if let Some(len) = build_udp(&mut scratch.tx, &local(), &peer, next_ident(), &auth.challenge()) {
                send_frame(nic, &scratch.tx[..len]);
            }
        }
    } else if data.starts_with(&OTA_MAGIC) {
        match verify_frame(data) {
            Ok((header, payload)) => {
                let outcome = dispatch(nic, &header, payload, &peer, scratch);
                if let Some((status, detail)) = outcome.ack.filter(|_| header.flags & OTA_FLAG_EXPECT_ACK != 0) {
                    acknowledge(Some(nic), &peer, status, header.seq, detail);
                }
                send_reply_text(nic, &peer, scratch, outcome.text);
            }
            Err(status) => {
                acknowledge(Some(nic), &peer, status, 0, 0);
            }
        }
    } else if let Some((header, chunk)) = parse_chunk(data) {
        on_chunk(nic, streams, small, scratch, peer, header, chunk);
    } else {
        STATS.rejected.fetch_add(1, Ordering::Relaxed);
    }
}

/// A complete, unfragmented IPv4 packet. Keep the header and transport
/// slices separate so IPv4 options cannot redirect the UDP port check.
fn ipv4_parts(frame: &[u8]) -> Option<(&[u8], &[u8])> {
    if frame.len() < ETH_HDR_LEN + IPV4_HDR_LEN || frame[12..14] != ETHERTYPE_IPV4.to_be_bytes() {
        return None;
    }
    let ip = &frame[ETH_HDR_LEN..];
    let ihl = usize::from(ip[0] & 15) * 4;
    let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    if ip[0] >> 4 != 4 || ihl < IPV4_HDR_LEN || ihl > total || total > ip.len()
        || u16::from_be_bytes([ip[6], ip[7]]) & 0x3fff != 0
    {
        return None;
    }
    Some(ip[..total].split_at(ihl))
}

/// The domain verifies transport checksums after translation. Keep full
/// parsing and validation in the kernel for anything it might answer.
fn domain_peer(frame: &[u8]) -> Option<([u8; 4], [u8; 6])> {
    let (ip, data) = ipv4_parts(frame)?;
    match ip[9] {
        IP_PROTO_TCP if data.len() >= TCP_HDR_LEN => {}
        IP_PROTO_UDP if data.len() >= UDP_HDR_LEN => {
            if data[2..4] == NET_SAFE_UDP_PORT.to_be_bytes() && ip[16..20] == local_ip() {
                return None;
            }
        }
        _ => return None,
    }
    // Never use a corrupted IP header for neighbor learning.
    if internet_checksum(ip) != 0 { return None; }
    Some((ip[12..16].try_into().ok()?, frame[6..12].try_into().ok()?))
}

/// Whether a neighbor may have `ip`: it is on this machine's network, and not this machine.
fn on_link(ip: [u8; 4]) -> bool {
    let cfg = crate::boot_info().net;
    ip != cfg.ip && next_hop_ip(ip, cfg.ip, cfg.prefix, [255; 4]) == ip
}

fn on_frame(nic: &mut net::Device, responder: &mut Responder, len: usize) -> bool {
    let Responder { rx, small, scratch, streams, neighbors, held: _ } = responder;
    let Some(frame) = rx.get_mut(..len) else {
        STATS.rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    if forged_ipv4_address(frame, &[local_ip(), NET_GUEST_IP]) {
        STATS.rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    if let Some((ip, mac)) = domain_peer(frame) {
        if on_link(ip) { neighbors.note(ip, mac); }
        return forward(frame);
    }
    let me = local();
    let packet = match parse_frame(frame) {
        Ok(packet) => packet,
        Err(_) => {
            STATS.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    };
    match packet {
        Packet::Arp { sender_mac, sender_ip, .. } if on_link(sender_ip) => neighbors.learn(sender_ip, sender_mac),
        Packet::Icmp { src, .. } | Packet::Udp { src, .. } | Packet::Tcp { src, .. } if on_link(src.ip) => neighbors.note(src.ip, src.mac),
        _ => {}
    }
    if let Some(reply_len) = auto_reply(&me, &packet, next_ident(), &mut scratch.tx) {
        send_frame(nic, &scratch.tx[..reply_len]);
        return false;
    }
    match packet {
        Packet::Arp { op: ARP_OP_REPLY, .. } => {
            STATS.arp_replies.fetch_add(1, Ordering::Relaxed);
        }
        Packet::Icmp { dst, kind: ICMP_ECHO_REPLY, .. } if dst.ip == me.ip => {
            STATS.echo_replies.fetch_add(1, Ordering::Relaxed);
        }
        Packet::Udp { src, dst, payload } if dst.ip == me.ip && dst.port == NET_SAFE_UDP_PORT => {
            on_datagram(nic, streams, small, scratch, src, payload);
            return false;
        }
        _ => {}
    }
    forward(frame)
}

/// Ingress NAT (RFC 1624) preserves the peer's real address. A full ring
/// drops the frame as on any wire. Only the end of the batch wakes a reader.
fn forward(frame: &mut [u8]) -> bool {
    if !NET_RX_RING.is_attached() { return false; }
    let cfg = crate::boot_info().net;
    if cfg.present != 0 && cfg.ip != NET_GUEST_IP {
        let _ = rewrite_ipv4_dst(frame, cfg.ip, NET_GUEST_IP);
    }
    // The PAL caps even a large user buffer to ETH_MAX_FRAME. A larger
    // record would block the consumer permanently behind TooLong.
    if frame.len() > ETH_MAX_FRAME || !NET_RX_RING.push(&[frame]) {
        STATS.net_rx_dropped.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

#[repr(u8)]
enum Origin {
    Kernel,
    Domain,
}

fn wake_service() {
    if SERVICE_SLEEPING.swap(false, Ordering::AcqRel) {
        net::wake_service();
    }
}

fn enqueue(frames: &[&[u8]], origin: Origin) -> usize {
    if !STARTED.load(Ordering::Acquire) || !NET_TX_RING.is_attached()
        || TX_PRODUCER.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err()
    {
        return 0;
    }
    let tag = [origin as u8];
    let mut queued = 0;
    for &frame in frames.iter().take(BATCH) {
        if !(ETH_HDR_LEN..=ETH_MAX_FRAME).contains(&frame.len()) || !NET_TX_RING.push(&[&tag, frame]) {
            break;
        }
        queued += 1;
    }
    TX_PRODUCER.store(false, Ordering::Release);
    if queued != 0 { wake_service(); }
    queued
}

/// Enqueue a prefix of at most one service batch. Retry the unaccepted
/// suffix in order. All slices must be kernel-owned copies of whole frames.
pub fn tx_batch(frames: &[&[u8]]) -> usize {
    enqueue(frames, Origin::Domain)
}

pub fn tx_frame(frame: &[u8]) -> bool {
    tx_batch(&[frame]) == 1
}

pub use tx_frame as send_from_domain;

/// Egress NAT and ARP on the owner's retained copy. `None`: the frame waits in `held` for its
/// next hop's answer. Only a transmitted
/// Desklink payload, never a queue attempt or descriptor retry, feeds the watchdog.
fn prepare_egress(nic: &mut net::Device, neighbors: &NeighborCache<16>, held: &mut HeldFrames<16>, frame: &mut [u8]) -> Option<bool> {
    let Some((ip, data)) = ipv4_parts(frame) else { return Some(false) };
    let feed = ip[9] == IP_PROTO_TCP && data.len() >= TCP_HDR_LEN && data[..2] == DESKLINK_TCP_PORT.to_be_bytes()
        && {
            let header_len = usize::from(data[12] >> 4) * 4;
            header_len >= TCP_HDR_LEN && data.len() >= header_len + 64
        };
    let cfg = crate::boot_info().net;
    if cfg.present == 0 || cfg.ip == NET_GUEST_IP || ip[12..16] == [0; 4] {
        return Some(feed);
    }
    let dst_ip = [ip[16], ip[17], ip[18], ip[19]];
    if dst_ip == [255; 4] || dst_ip[0] & 0xf0 == 0xe0 {
        let _ = rewrite_ipv4_src_and_dst_mac(frame, NET_GUEST_IP, cfg.ip, None);
        return Some(feed);
    }
    let hop = next_hop_ip(dst_ip, cfg.ip, cfg.prefix, cfg.gateway);
    let dst_mac = neighbors.lookup(hop);
    let _ = rewrite_ipv4_src_and_dst_mac(frame, NET_GUEST_IP, cfg.ip, dst_mac);
    if dst_mac.is_some() { return Some(feed); }
    let (ask, lost) = held.hold(hop, frame, monotonic_ns());
    if lost { STATS.net_tx_dropped.fetch_add(1, Ordering::Relaxed); }
    if ask {
        let mut arp = [0u8; 64];
        if let Some(len) = build_arp(&mut arp, ARP_OP_REQUEST, &local(), &Endpoint::new(MAC_BROADCAST, hop, 0)) {
            let _ = nic.send(&arp[..len]);
        }
    }
    None
}

fn nic_thread(_: usize) {
    // Only a pinned thread starts in this class, and a busy program must not hold up the network.
    sched::set_thread_sched(SCHED_CLASS_INTERACTIVE as u8, CORE_PREF_ANY as u8);
    let Some(mut nic) = net::Device::take() else {
        kprintln!("[net-safe] failed to acquire network queues");
        STARTED.store(false, Ordering::Release);
        return;
    };
    // SAFETY: STARTED admits exactly one service thread. No other thread
    // touches the responder, including during a patch or hardware report.
    let responder = unsafe { &mut *RESPONDER.get() };
    responder.scratch.auth = Access::load();
    responder.neighbors.set_gateway(crate::boot_info().net.gateway);
    let mut probe = Some(monotonic_ns() + 5_000_000_000);
    let mut report = None;
    let mut tx = [0u8; ETH_MAX_FRAME + 1];
    let mut pending = None;
    loop {
        if cfg!(feature = "ethernet-recovery") {
            if probe.is_some_and(|at| monotonic_ns() >= at) {
                probe = None;
                let gateway = crate::boot_info().net.gateway;
                if gateway != [0; 4] {
                    let mut frame = [0; 64];
                    if let Some(len) = build_arp(&mut frame, ARP_OP_REQUEST, &local(), &Endpoint::new(MAC_BROADCAST, gateway, 0)) {
                        let _ = send_frame(&mut nic, &frame[..len]);
                    }
                }
                report = Some(monotonic_ns() + 2_000_000_000);
            }
            if report.is_some_and(|at| monotonic_ns() >= at) {
                report = None;
                nic.report_status();
            }
        }
        if REPORT_STATUS.load(Ordering::Acquire) {
            REPORT_STATUS.store(false, Ordering::Relaxed);
            nic.report_status();
        }
        let seq = net::service_seq();
        let resume_rx = nic.begin_batch();
        let mut forwarded = 0;
        let received = drain_bounded(BATCH, || {
            let len = nic.recv(&mut responder.rx)?;
            Some(on_frame(&mut nic, responder, len))
        }, |sent| forwarded += u32::from(sent));
        if forwarded != 0 {
            STATS.forwarded.fetch_add(forwarded, Ordering::Relaxed);
            NET_RX_SEQ.fetch_add(forwarded, Ordering::Release);
            futex_wake(&NET_RX_SEQ, 1);
        }
        if pending.is_none() {
            let lost = responder.held.release(&responder.neighbors, monotonic_ns(), |frame| nic.send(frame));
            STATS.net_tx_dropped.fetch_add(lost, Ordering::Relaxed);
        }
        let mut active_payload = false;
        let sent = drain_bounded(BATCH, || {
            let (len, feed) = match pending {
                Some(frame) => frame,
                None => {
                    let len = NET_TX_RING.pop(&mut tx)?;
                    let feed = if tx[0] == Origin::Domain as u8 {
                        match prepare_egress(&mut nic, &responder.neighbors, &mut responder.held, &mut tx[1..len]) {
                            Some(feed) => feed,
                            None => return Some(()),
                        }
                    } else {
                        false
                    };
                    (len, feed)
                }
            };
            if !nic.send(&tx[1..len]) {
                if !net::is_up() {
                    // A detached adapter cannot complete descriptors. Do
                    // not replay its queued packets on the next adapter.
                    pending = None;
                    if STATS.net_tx_dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                        kprintln!("[net-safe] device detached with queued TX frames");
                    }
                    return Some(());
                }
                pending = Some((len, feed));
                return None;
            }
            pending = None;
            active_payload |= feed;
            Some(())
        }, |()| {});
        if active_payload { feed_watchdog(); }
        if received == BATCH || sent == BATCH {
            sched::yield_now();
        } else if received == 0 && sent == 0 {
            if pending.is_none() { nic.drain_tx(0); }
            let mut wait = if pending.is_some() { TX_RETRY_NS } else { IDLE_WAKE_NS };
            if let Some(at) = resume_rx { wait = wait.min(at.saturating_sub(monotonic_ns())); }
            if wait == 0 { continue; }
            // Pair with wake_service's exchange. Either we acquire the
            // producer's publication here or it advances the futex word.
            SERVICE_SLEEPING.swap(true, Ordering::AcqRel);
            if (pending.is_some() || NET_TX_RING.peek_len().is_none()) && !REPORT_STATUS.load(Ordering::Acquire) {
                net::wait_service(seq, wait);
            }
            SERVICE_SLEEPING.swap(false, Ordering::AcqRel);
        }
    }
}

/// Starts the responder, on whichever OsJit core is free: the NIC's interrupt wakes it where it
/// ran last, or on an idle core, and a one-core machine has it on core 0. Returns its thread id;
/// `None` without a network device, without memory for the thread, or when it runs already.
pub fn start() -> Option<u64> {
    if !net::service_enabled() || STARTED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let window = vmm::vma_reserve(vmm::VA_SAFE_STREAM_BASE, STREAM_WINDOW_LEN, vmm::VmaKind::AnonRw, PageFlags::READ.union(PageFlags::WRITE));
    if let Err(e) = window {
        // Frames up to 64 KiB still work from the static buffer; longer ones would fault.
        kprintln!("[net-safe] no stream window: {:?}", e);
        STARTED.store(false, Ordering::Release);
        return None;
    }
    if let Err(e) = attach(&NET_TX_RING, TX_BASE, NET_RING_LEN, true) {
        // Allow direct maintenance traffic even if the image's queue cannot start.
        kprintln!("[net-safe] no transmit ring: {:?}", e);
    }
    match sched::spawn(nic_thread, 0, None) {
        Some(thread) => Some(thread.tid()),
        None => {
            let _ = vmm::vma_release(vmm::VA_SAFE_STREAM_BASE);
            STARTED.store(false, Ordering::Release);
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The patch service's side of the queue: the resident JIT image through the PAL, and the
// self-test.
// ---------------------------------------------------------------------------------------------

/// One source patch as the patch service takes it from the queue.
pub struct QueuedPatch<'a> {
    pub seq: u32,
    pub peer: Endpoint,
    pub path: &'a [u8],
    pub source: &'a [u8],
}

fn attach(ring: &SpscByteRing, base: u64, len: usize, prefault: bool) -> Result<(), HalError> {
    if ring.is_attached() { return Ok(()); }
    let _install = poll_bounded(monotonic_ns, 1_000_000_000, 1_000_000,
        || Ok(INSTALL.try_lock()), sched::yield_now).map_err(|_| HalError::Io)?;
    if ring.is_attached() { return Ok(()); }
    vmm::vma_reserve(base, len as u64, vmm::VmaKind::AnonRw, PageFlags::READ.union(PageFlags::WRITE))?;
    if prefault {
        for page in (0..len as u64).step_by(PAGE_SIZE as usize) {
            // SAFETY: the ring's private writable reservation is not published yet.
            unsafe { ((base + page) as *mut u8).write_volatile(0) };
        }
    }
    // SAFETY: the reserved storage is permanent and publication is serialized.
    unsafe { ring.attach(base as *mut u8, len) };
    Ok(())
}

pub fn attach_patch_consumer() -> Result<(), HalError> {
    if PATCH_RING.is_attached() { return Ok(()); }
    attach(&PATCH_RING, vmm::VA_PATCH_RING_BASE, PATCH_RING_LEN, false)?;
    if crate::boot_info().net.present != 0 {
        let ip = local_ip();
        kprintln!("[maintenance] {}.{}.{}.{}  UDP {}  store {}", ip[0], ip[1], ip[2], ip[3],
            NET_SAFE_UDP_PORT, crate::store::backend_name());
        kprintln!("[maintenance] NIC {}  responder {}  ARP replies {}  ICMP replies {}",
            net::is_up(), STARTED.load(Ordering::Acquire), STATS.arp_replies.load(Ordering::Relaxed),
            STATS.echo_replies.load(Ordering::Relaxed));
        REPORT_STATUS.store(true, Ordering::Release);
        wake_service();
    }
    Ok(())
}

/// The next queued patch, copied into `buf`; waits up to `timeout_ns` for one. `None` when
/// none came, or `buf` is too short for it (`next_patch_len` tells how long it is).
pub fn take_patch(buf: &mut [u8], timeout_ns: u64) -> Option<QueuedPatch<'_>> {
    let start = monotonic_ns();
    let mut pop = || {
        let _reader = PATCH_READER.lock();
        // Observe an empty ring and a too-large head under the same reader lock.
        PATCH_RING.peek_len().map(|_| PATCH_RING.pop(buf))
    };
    let len = if timeout_ns == 0 {
        pop()??
    } else {
        poll_bounded(monotonic_ns, timeout_ns, 1_000_000, || {
            let seq = PATCH_SEQ.load(Ordering::Acquire);
            if let Some(result) = pop() { return Ok(Some(result)); }
            let left = timeout_ns.saturating_sub(monotonic_ns().wrapping_sub(start));
            if left > 0 { crate::sched::futex::futex_wait(&PATCH_SEQ, seq, Some(left)); }
            Ok(None)
        }, vmm::service_shootdown).ok()??
    };
    let (meta, payload) = buf[..len].split_first_chunk::<{ OtaPatchMeta::LEN }>()?;
    let meta = OtaPatchMeta::from_bytes(meta);
    let (path, source) = split_patch_payload(payload)?;
    Some(QueuedPatch { seq: meta.seq, peer: Endpoint::new(meta.peer_mac, meta.peer_ip, meta.peer_port), path, source })
}

// ---------------------------------------------------------------------------------------------
// The network domain's side of the frame ring: the resident JIT image through the PAL
// ---------------------------------------------------------------------------------------------

/// What `try_recv_raw_frame` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawFrame {
    /// A frame of this length was copied out.
    Frame(usize),
    /// The next frame is this long and does not fit the buffer: it stays queued.
    TooLong(usize),
    Empty,
}

/// Gives the frame ring its memory and so declares a reader: from now on the responder
/// copies the frames it does not answer itself into the ring. Every page of the ring is
/// brought in here, on the caller's thread, so the responder's copy never takes a page fault
/// and never asks the frame allocator for anything.
pub fn attach_net_rx_consumer() -> Result<(), HalError> {
    attach(&NET_RX_RING, vmm::VA_NET_RX_RING_BASE, NET_RING_LEN, true)
}

/// Fill a prefix of kernel buffers without waiting. The first unfilled
/// slot says Empty or TooLong; a short buffer never consumes its frame.
pub fn rx_batch(frames: &mut [(&mut [u8], RawFrame)]) -> usize {
    let mut copied = 0;
    for (out, result) in frames.iter_mut().take(BATCH) {
        let _one_reader = NET_RX_READER.lock();
        *result = match NET_RX_RING.peek_len() {
            Some(len) if len > out.len() => RawFrame::TooLong(len),
            Some(_) => NET_RX_RING.pop(out).map_or(RawFrame::Empty, RawFrame::Frame),
            None => RawFrame::Empty,
        };
        if !matches!(*result, RawFrame::Frame(_)) { break; }
        copied += 1;
    }
    copied
}

pub fn try_recv_raw_frame(out: &mut [u8]) -> RawFrame {
    let mut frames = [(out, RawFrame::Empty)];
    rx_batch(&mut frames);
    frames[0].1
}

/// Counts forwarded frames; a reader sleeps on it: read it, try `try_recv_raw_frame`, then
/// wait on the value read.
pub fn net_rx_seq_word() -> &'static AtomicU32 {
    &NET_RX_SEQ
}

/// The queued-patch sequence number, after waiting for it to move on from `last_seq`: returns
/// at once when a patch is waiting or the number differs already, else sleeps on the number
/// until the responder queues one or `timeout_ns` passes (negative: no timeout; 0: no wait).
pub fn wait_patch(last_seq: u32, timeout_ns: i64) -> u32 {
    if timeout_ns != 0 && next_patch_len().is_none() && PATCH_SEQ.load(Ordering::Acquire) == last_seq {
        crate::sched::futex::futex_wait(&PATCH_SEQ, last_seq, (timeout_ns >= 0).then_some(timeout_ns as u64));
    }
    PATCH_SEQ.load(Ordering::Acquire)
}

/// Length of the next queued patch as `take_patch` copies it (its `OtaPatchMeta`, then the
/// payload), if one is waiting.
pub fn next_patch_len() -> Option<usize> {
    let _reader = PATCH_READER.lock();
    PATCH_RING.peek_len()
}

/// Asks the gateway who it is and pings it: the answers show up in `STATS`.
#[cfg(feature = "selftest")]
pub fn probe_gateway() -> bool {
    use makepad_os_core::abi::{NET_HOST_IP, NET_HOST_MAC};
    use makepad_os_core::net_proto::{build_arp, build_icmp, ARP_OP_REQUEST, ICMP_ECHO_REQUEST, MAC_BROADCAST};
    let mut frame = [0u8; 128];
    let me = local();
    let gateway = Endpoint::new(NET_HOST_MAC, NET_HOST_IP, 0);

    // Exercise both dispatch paths on a UDP frame with an IPv4 option.
    // Even an invalid transport checksum on the maintenance port must
    // go through parse_frame rather than the domain fast path.
    let Some(len) = build_udp(&mut frame, &gateway, &me, 0, b"probe") else { return false };
    let ip = &mut frame[ETH_HDR_LEN..];
    let total = u16::from_be_bytes([ip[2], ip[3]]);
    ip.copy_within(IPV4_HDR_LEN..usize::from(total), IPV4_HDR_LEN + 4);
    ip[IPV4_HDR_LEN..IPV4_HDR_LEN + 4].fill(0);
    ip[0] += 1;
    ip[2..4].copy_from_slice(&(total + 4).to_be_bytes());
    ip[10..12].fill(0);
    let checksum = internet_checksum(&ip[..IPV4_HDR_LEN + 4]);
    ip[10..12].copy_from_slice(&checksum.to_be_bytes());
    let probe = &mut frame[..len + 4];
    if domain_peer(probe).is_some() || !matches!(parse_frame(probe), Ok(Packet::Udp { dst, .. }) if dst == me) {
        return false;
    }
    let data = ETH_HDR_LEN + IPV4_HDR_LEN + 4;
    probe[data + UDP_HDR_LEN] ^= 1;
    if domain_peer(probe).is_some() || parse_frame(probe).is_ok() { return false; }
    probe[data + 3] ^= 1;
    if domain_peer(probe) != Some((gateway.ip, gateway.mac)) { return false; }
    probe[ETH_HDR_LEN + 10] ^= 1;
    if domain_peer(probe).is_some() { return false; }

    let arp = build_arp(&mut frame, ARP_OP_REQUEST, &me, &Endpoint::new(MAC_BROADCAST, NET_HOST_IP, 0)).is_some_and(|len| queue_control(&frame[..len]));
    // Identifier, sequence number, then data.
    let body = *b"\x4D\x4B\x00\x01makepados";
    arp && build_icmp(&mut frame, ICMP_ECHO_REQUEST, &me, &gateway, next_ident(), &body).is_some_and(|len| queue_control(&frame[..len]))
}

const _: () = assert!(OTA_ACK_LEN + 42 <= 128);
