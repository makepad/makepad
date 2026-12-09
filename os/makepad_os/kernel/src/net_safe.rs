//! The safe-mode responder: the part of the kernel that still answers when everything above it
//! is broken. One thread on the boot core, UDP port 9000 on `NET_GUEST_IP`, OTA frames in, acks
//! out.
//!
//! It alone takes frames from the network device. What it does not answer itself (an ARP
//! request, a ping, an OTA datagram) it copies into a ring for the resident image's network
//! domain, if that has asked for frames: one copy, no waiting, and a frame that finds the
//! ring full or nobody attached is dropped, as on any wire. The domain can stall, crash or
//! be replaced, and this thread answers all the same.
//!
//! It is ahead-of-time compiled kernel code that depends on nothing a JIT or an application
//! can wedge: it never allocates from the heap and never takes the store's or any other
//! long-held lock. Its buffers are static; a pushed frame larger than 64 KiB is put together
//! in a demand-paged window of its own, whose frames go back when the frame is handled. The
//! locks it does take are the brief spin locks of the network driver, the frame allocator and
//! the page tables, and the block driver's per-request mutex when a slot is committed.
//!
//! A frame arrives whole in one datagram (`MKPO`), or as a numbered chunk stream (`MKPU`,
//! stop-and-wait: every chunk is answered with `ChunkAck` and the bytes received so far). The
//! frame's CRC-32 and SHA-256 are checked before anything acts on it.
//!
//! Cost: one copy per received frame and per chunk; one SHA-256 pass over a pushed frame. The
//! thread sleeps on the network interrupt and wakes ten times a second otherwise.

use crate::arch::x86_64::hardware_reboot;
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::watchdog;
use crate::arch::x86_64::RacyCell;
use crate::dev::{console, net};
use crate::mm::{self, vmm, PAGE_SIZE};
use crate::sched;
use crate::sched::futex::futex_wake;
use crate::arch::x86_64::KLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use makepad_os_core::abi::{BootSlotConfig, NET_GUEST_IP, NET_SAFE_UDP_PORT, OTA_MAGIC};
use makepad_os_core::elf::{ParsedElf64, EM_X86_64};
use makepad_os_core::hal::PageFlags;
use makepad_os_core::net_proto::{
    auto_reply, build_arp, build_chunk, build_udp, next_hop_ip, parse_chunk, parse_frame, rewrite_ipv4_dst, rewrite_ipv4_src_and_dst_mac, ChunkAssembler,
    ChunkHeader, ChunkStep, Endpoint, NeighborCache, Packet, ARP_OP_REPLY, ARP_OP_REQUEST, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETHERTYPE_IPV4, ETH_HDR_LEN,
    ETH_MAX_FRAME, ICMP_ECHO_REPLY, IPV4_HDR_LEN, IP_PROTO_TCP, MAC_BROADCAST, TCP_HDR_LEN,
};
use makepad_os_core::ota::{split_patch_payload, verify_frame, OtaAck, OtaHeader, OtaPatchMeta, OtaStatus, PushKind, OTA_ACK_LEN, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_FLAG_SIGNED};
use makepad_os_core::store::{read_boot_slot, write_boot_slot, BlockDevice, STORE_BLOCK_SIZE, STORE_BOOT_SLOT_B};
use makepad_os_core::sync::SpscByteRing;

/// The static reassembly buffer: a chunk stream up to this long needs no memory at all.
const SMALL_STREAM_LEN: usize = 64 << 10;
/// The demand-paged window for longer streams, and so the largest frame that can be pushed.
pub const STREAM_WINDOW_LEN: u64 = 256 << 20;
/// Source patches wait here for the patch service.
const PATCH_RING_LEN: usize = 4 << 20;
/// Frames for the image's network domain wait here: room for some 680 full-size frames.
const NET_RX_RING_LEN: usize = 1 << 20;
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
};

static STARTED: AtomicBool = AtomicBool::new(false);
static IP_IDENT: AtomicU16 = AtomicU16::new(1);
/// Source patches for the patch service: the responder produces, one consumer takes.
static PATCH_RING: SpscByteRing = SpscByteRing::new();
/// Counts queued patches; the consumer sleeps on it.
static PATCH_SEQ: AtomicU32 = AtomicU32::new(0);
/// Frames for the image's network domain: the responder produces, one reader at a time takes.
static NET_RX_RING: SpscByteRing = SpscByteRing::new();
/// Counts forwarded frames; the reader sleeps on it.
static NET_RX_SEQ: AtomicU32 = AtomicU32::new(0);
/// Held for one pop: the ring has one consumer, and the image may ask from several threads.
static NET_RX_READER: KLock<()> = KLock::new(());
/// Set by the thread that gives the ring its memory.
static NET_RX_CLAIMED: AtomicBool = AtomicBool::new(false);
/// Learned IPv4 -> Ethernet MAC neighbor table for bare-metal L2 egress when `BootInfo::net`
/// configures a real LAN identity.
static NEIGHBORS: KLock<NeighborCache<16>> = KLock::new(NeighborCache::new());
/// Desklink TCP port: sustained outbound TLS payload frames feed the return-to-Linux watchdog.
const DESKLINK_TCP_PORT: u16 = 8790;

struct Scratch {
    tx: [u8; ETH_MAX_FRAME],
    datagram: [u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA],
    block: [u8; STORE_BLOCK_SIZE],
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
    small: [u8; SMALL_STREAM_LEN],
    scratch: Scratch,
    streams: Streams,
}

static RESPONDER: RacyCell<Responder> = RacyCell::new(Responder {
    rx: [0; 2048],
    small: [0; SMALL_STREAM_LEN],
    scratch: Scratch { tx: [0; ETH_MAX_FRAME], datagram: [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA], block: [0; STORE_BLOCK_SIZE] },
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
fn send_frame(frame: &[u8]) -> bool {
    let deadline = monotonic_ns() + SEND_WAIT_NS;
    loop {
        if net::send(frame) {
            return true;
        }
        if frame.len() > ETH_MAX_FRAME || !net::is_up() || monotonic_ns() > deadline {
            STATS.replies_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        core::hint::spin_loop();
    }
}

/// Sends one acknowledgement to `peer`. Usable from any thread: the patch service answers a
/// source patch with it once the patch is compiled or refused.
pub fn send_ack(peer: &Endpoint, status: OtaStatus, seq: u32, detail: u32) -> bool {
    let mut frame = [0u8; 128];
    let ack = OtaAck::new(status, seq, crate::boot_info().boot_epoch as u32, detail).to_bytes();
    build_udp(&mut frame, &local(), peer, next_ident(), &ack).is_some_and(|len| send_frame(&frame[..len]))
}

/// What follows the acknowledgement of a `ReadPstore`.
enum ReplyText {
    None,
    /// The crash log, read in place.
    CrashLog,
    /// A copy of the console's RAM ring, taken when the request was answered so its length
    /// stays what the acknowledgement said while the console goes on printing.
    Console(Vec<u8>),
}

/// A `ReadPstore` whose payload is this word asks for the console's RAM ring (what this boot
/// printed) instead of the crash log (what earlier boots died of).
const READ_CONSOLE: &[u8] = b"console";

fn console_snapshot() -> Option<Vec<u8>> {
    // The room is taken before the console's lock is: nothing allocates under it.
    let mut text = Vec::new();
    text.try_reserve_exact(console::RING_LEN).ok()?;
    console::with_ring(|older, newer| {
        text.extend_from_slice(older);
        text.extend_from_slice(newer);
    });
    Some(text)
}

fn send_reply_text(peer: &Endpoint, scratch: &mut Scratch, text: ReplyText) {
    match text {
        ReplyText::None => {}
        ReplyText::CrashLog => {
            let Some(log) = crate::pstore() else { return };
            let (older, newer) = log.text();
            send_text(peer, scratch, older, newer);
        }
        ReplyText::Console(text) => send_text(peer, scratch, &text, &[]),
    }
}

/// Text as `MKPU` chunks, oldest first. Not acknowledged: the reader asks again if it misses
/// one.
fn send_text(peer: &Endpoint, scratch: &mut Scratch, older: &[u8], newer: &[u8]) {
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
        if !send_frame(&scratch.tx[..frame_len]) {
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
    if !PATCH_RING.push(&[&meta, payload]) {
        // The service is behind: the sender repeats the push.
        kprintln!("[net-safe] patch queue full, {} bytes refused", payload.len());
        return Some((OtaStatus::OutOfMemory, 0));
    }
    STATS.patches.fetch_add(1, Ordering::Relaxed);
    PATCH_SEQ.fetch_add(1, Ordering::AcqRel);
    futex_wake(&PATCH_SEQ, 1);
    None
}

struct Outcome {
    ack: Option<(OtaStatus, u32)>,
    text: ReplyText,
}

fn dispatch(header: &OtaHeader, payload: &[u8], peer: &Endpoint, scratch: &mut Scratch) -> Outcome {
    let mut text = ReplyText::None;
    // No verification key is provisioned yet, so a frame that claims a signature cannot be
    // checked and is refused, whatever it asks for; unsigned frames are accepted.
    if header.flags & OTA_FLAG_SIGNED != 0 {
        return Outcome { ack: Some((OtaStatus::BadSignature, 0)), text };
    }
    let ack = match header.push_kind() {
        Some(PushKind::Ping) => {
            watchdog::system_feed();
            STATS.pings.fetch_add(1, Ordering::Relaxed);
            Some((OtaStatus::Ok, mm::free_frames() as u32))
        }
        Some(PushKind::ReadPstore) if payload == READ_CONSOLE => match console_snapshot() {
            Some(snapshot) => {
                watchdog::system_feed();
                let len = snapshot.len() as u32;
                text = ReplyText::Console(snapshot);
                Some((OtaStatus::Ok, len))
            }
            None => Some((OtaStatus::OutOfMemory, 0)),
        },
        Some(PushKind::ReadPstore) => {
            watchdog::system_feed();
            STATS.pstore_reads.fetch_add(1, Ordering::Relaxed);
            text = ReplyText::CrashLog;
            Some((OtaStatus::Ok, pstore_text_len()))
        }
        Some(PushKind::CommitSlot) => {
            watchdog::system_feed();
            Some(commit_slot(&mut scratch.block))
        }
        Some(PushKind::KernelKexec) if header.flags & OTA_FLAG_DRY_RUN != 0 => {
            watchdog::system_feed();
            Some((ParsedElf64::parse(payload, EM_X86_64).map_or_else(crate::kexec::status_of, |_| OtaStatus::Ok), 0))
        }
        Some(PushKind::KernelKexec) => {
            watchdog::system_feed();
            let mut ack = |status, seq, detail| {
                send_ack(peer, status, seq, detail);
                net::drain_tx(DRAIN_NS);
            };
            Some((crate::kexec::execute_kexec(payload, header, &mut ack), 0))
        }
        Some(PushKind::Reboot) => {
            send_ack(peer, OtaStatus::Ok, header.seq, 0);
            net::drain_tx(DRAIN_NS);
            hardware_reboot()
        }
        Some(PushKind::JitSourcePatch) => {
            watchdog::system_feed();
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

fn on_chunk(streams: &mut Streams, small: &mut [u8], scratch: &mut Scratch, peer: Endpoint, header: ChunkHeader, data: &[u8]) {
    let first = header.seq == 0 && header.offset == 0;
    if let Some(done) = streams.done {
        let repeat = done.peer == peer && done.total == header.total_len && (!first || data.get(..STREAM_KEY_LEN) == Some(&done.key[..]));
        if first && !repeat {
            streams.done = None; // a new stream
        } else {
            // A late chunk of the stream that is already handled: the answer again, nothing else.
            if let Some((status, seq, detail)) = done.ack.filter(|_| repeat) {
                send_ack(&peer, status, seq, detail);
            }
            return;
        }
    }
    if !first && peer != streams.peer {
        return; // a stream belongs to the sender that started it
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
                send_ack(&peer, status, header.seq, 0);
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
            send_ack(&peer, OtaStatus::ChunkAck, header.seq, received);
        }
        ChunkStep::Rejected(status) => {
            send_ack(&peer, status, header.seq, 0);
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
                    let outcome = dispatch(&ota, payload, &peer, scratch);
                    (outcome.ack.map(|(status, detail)| (status, ota.seq, detail)), outcome.text)
                }
                Err(status) => (Some((status, 0, 0)), ReplyText::None),
            };
            if let Some((status, seq, detail)) = ack {
                send_ack(&peer, status, seq, detail);
            }
            send_reply_text(&peer, scratch, text);
            streams.done = Some(Done { peer, key, total, ack });
            streams.asm.reset();
            release_window(streams);
        }
    }
}

fn on_datagram(streams: &mut Streams, small: &mut [u8], scratch: &mut Scratch, peer: Endpoint, data: &[u8]) {
    if data.starts_with(&OTA_MAGIC) {
        match verify_frame(data) {
            Ok((header, payload)) => {
                let outcome = dispatch(&header, payload, &peer, scratch);
                if let Some((status, detail)) = outcome.ack.filter(|_| header.flags & OTA_FLAG_EXPECT_ACK != 0) {
                    send_ack(&peer, status, header.seq, detail);
                }
                send_reply_text(&peer, scratch, outcome.text);
            }
            Err(status) => {
                send_ack(&peer, status, 0, 0);
            }
        }
    } else if let Some((header, chunk)) = parse_chunk(data) {
        on_chunk(streams, small, scratch, peer, header, chunk);
    } else {
        STATS.rejected.fetch_add(1, Ordering::Relaxed);
    }
}

fn on_frame(responder: &mut Responder, len: usize) {
    let Responder { rx, small, scratch, streams } = responder;
    let me = local();
    let packet = match parse_frame(&rx[..len]) {
        Ok(packet) => packet,
        Err(_) => {
            STATS.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    // Learn peer IPv4 -> MAC bindings for bare-metal egress L2 framing.
    match packet {
        Packet::Arp { sender_mac, sender_ip, .. } => NEIGHBORS.lock().learn(sender_ip, sender_mac),
        Packet::Icmp { src, .. } | Packet::Udp { src, .. } | Packet::Tcp { src, .. } => NEIGHBORS.lock().learn(src.ip, src.mac),
        Packet::Other => {}
    }
    // What every station answers: who has my address, and a ping.
    if let Some(reply_len) = auto_reply(&me, &packet, next_ident(), &mut scratch.tx) {
        send_frame(&scratch.tx[..reply_len]);
        return;
    }
    match packet {
        Packet::Arp { op: ARP_OP_REPLY, .. } => {
            STATS.arp_replies.fetch_add(1, Ordering::Relaxed);
            forward(&mut rx[..len]);
        }
        Packet::Icmp { dst, kind: ICMP_ECHO_REPLY, .. } if dst.ip == me.ip => {
            STATS.echo_replies.fetch_add(1, Ordering::Relaxed);
            forward(&mut rx[..len]);
        }
        Packet::Udp { src, dst, payload } if dst.ip == me.ip && dst.port == NET_SAFE_UDP_PORT => on_datagram(streams, small, scratch, src, payload),
        // Everything else is the network domain's: TCP, other UDP ports, what nobody here speaks.
        _ => forward(&mut rx[..len]),
    }
}

/// Copies a frame into the network domain's ring and wakes its reader. Never waits: without
/// a reader, or with the ring full, the frame is gone, and a transport above repeats it.
/// When `BootInfo::net` configures a bare-metal LAN IP distinct from `NET_GUEST_IP`, rewrites
/// `dst_ip == bi.net.ip -> NET_GUEST_IP` (RFC 1624) so the guest network domain receives it
/// without needing hardcoded IP changes, while preserving the peer's real `src_ip`.
fn forward(frame: &mut [u8]) {
    if !NET_RX_RING.is_attached() {
        return;
    }
    let cfg = crate::boot_info().net;
    if cfg.present != 0 && cfg.ip != NET_GUEST_IP {
        let _ = rewrite_ipv4_dst(frame, cfg.ip, NET_GUEST_IP);
    }
    if NET_RX_RING.push(&[frame]) {
        STATS.forwarded.fetch_add(1, Ordering::Relaxed);
        NET_RX_SEQ.fetch_add(1, Ordering::AcqRel);
        futex_wake(&NET_RX_SEQ, 1);
    } else {
        STATS.net_rx_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Sends an Ethernet frame produced by the resident network domain.
/// - Active Desklink outbound TLS payload segments (TCP src port 8790, payload >= 64 bytes)
///   feed the return-to-Linux failsafe watchdog.
/// - On bare metal (`BootInfo::net.present != 0` with `ip != NET_GUEST_IP`), translates
///   `src_ip == NET_GUEST_IP -> bi.net.ip` (RFC 1624) and resolves the next-hop Ethernet MAC
///   from the learned neighbor cache (sending an ARP request on cache miss).
pub fn send_from_domain(frame: &[u8]) -> bool {
    if frame.len() >= ETH_HDR_LEN + IPV4_HDR_LEN && u16::from_be_bytes([frame[12], frame[13]]) == ETHERTYPE_IPV4 {
        let ip = &frame[ETH_HDR_LEN..];
        let ihl = usize::from(ip[0] & 0x0F) * 4;
        let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        if ip[0] >> 4 == 4 && ihl >= IPV4_HDR_LEN && total >= ihl && total <= ip.len() && ip[9] == IP_PROTO_TCP {
            let tcp = &ip[ihl..total];
            if tcp.len() >= TCP_HDR_LEN {
                let sport = u16::from_be_bytes([tcp[0], tcp[1]]);
                let tcp_hdr_len = usize::from(tcp[12] >> 4) * 4;
                if sport == DESKLINK_TCP_PORT && tcp_hdr_len >= TCP_HDR_LEN && tcp.len().saturating_sub(tcp_hdr_len) >= 64 {
                    watchdog::system_feed();
                }
            }
        }
    }
    let cfg = crate::boot_info().net;
    if cfg.present == 0 || cfg.ip == NET_GUEST_IP || frame.len() > ETH_MAX_FRAME {
        return net::send(frame);
    }
    // Pass ARP frames and pre-bind DHCP frames (`src_ip = 0.0.0.0`) untouched so DHCP/ARP work
    // cleanly without clobbering `src_ip` or `dst_mac`.
    let is_ipv4 = frame.len() >= ETH_HDR_LEN + IPV4_HDR_LEN && u16::from_be_bytes([frame[12], frame[13]]) == ETHERTYPE_IPV4;
    if !is_ipv4 {
        return net::send(frame);
    }
    let src_ip = [frame[ETH_HDR_LEN + 12], frame[ETH_HDR_LEN + 13], frame[ETH_HDR_LEN + 14], frame[ETH_HDR_LEN + 15]];
    let dst_ip = [frame[ETH_HDR_LEN + 16], frame[ETH_HDR_LEN + 17], frame[ETH_HDR_LEN + 18], frame[ETH_HDR_LEN + 19]];
    if src_ip == [0, 0, 0, 0] {
        return net::send(frame);
    }
    let mut out = [0u8; ETH_MAX_FRAME];
    out[..frame.len()].copy_from_slice(frame);
    let is_broadcast_or_multicast = dst_ip == [255, 255, 255, 255] || (dst_ip[0] & 0xF0) == 0xE0;
    let mut dst_mac = None;
    if !is_broadcast_or_multicast {
        let hop = next_hop_ip(dst_ip, cfg.ip, cfg.prefix, cfg.gateway);
        dst_mac = NEIGHBORS.lock().lookup(hop);
        if dst_mac.is_none() {
            let mut arp = [0u8; 64];
            let me = local();
            if let Some(arp_len) = build_arp(&mut arp, ARP_OP_REQUEST, &me, &Endpoint::new(MAC_BROADCAST, hop, 0)) {
                let _ = net::send(&arp[..arp_len]);
            }
        }
    }
    let _ = rewrite_ipv4_src_and_dst_mac(&mut out[..frame.len()], NET_GUEST_IP, cfg.ip, dst_mac);
    net::send(&out[..frame.len()])
}

fn responder_thread(_: usize) {
    // The one thread that ever touches the responder's buffers.
    let responder = unsafe { &mut *RESPONDER.get() };
    loop {
        let seq = net::rx_seq();
        let mut idle = true;
        while let Some(len) = net::recv(&mut responder.rx) {
            idle = false;
            on_frame(responder, len);
        }
        if idle {
            net::wait_rx(seq, IDLE_WAKE_NS);
        }
    }
}

/// Starts the responder on the boot core, the one core a kexec can be done from. Returns its
/// thread id; `None` without a network device, without memory for the thread, or when it runs
/// already.
pub fn start() -> Option<u64> {
    if !net::is_up() || STARTED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let window = vmm::vma_reserve(vmm::VA_SAFE_STREAM_BASE, STREAM_WINDOW_LEN, vmm::VmaKind::AnonRw, PageFlags::READ.union(PageFlags::WRITE));
    if let Err(e) = window {
        // Frames up to 64 KiB still work from the static buffer; longer ones would fault.
        kprintln!("[net-safe] no stream window: {:?}", e);
        STARTED.store(false, Ordering::Release);
        return None;
    }
    match sched::spawn(responder_thread, 0, Some(0)) {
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

/// Gives the queue its memory (4 MiB of address space, paged in as patches use it) and so
/// declares a consumer: from now on `JitSourcePatch` frames are queued instead of refused.
pub fn attach_patch_consumer() -> Result<(), makepad_os_core::hal::HalError> {
    if PATCH_RING.is_attached() {
        return Ok(());
    }
    vmm::vma_reserve(vmm::VA_PATCH_RING_BASE, PATCH_RING_LEN as u64, vmm::VmaKind::AnonRw, PageFlags::READ.union(PageFlags::WRITE))?;
    unsafe { PATCH_RING.attach(vmm::VA_PATCH_RING_BASE as *mut u8, PATCH_RING_LEN) };
    Ok(())
}

/// The next queued patch, copied into `buf`; waits up to `timeout_ns` for one. `None` when
/// none came, or `buf` is too short for it (`next_patch_len` tells how long it is).
pub fn take_patch(buf: &mut [u8], timeout_ns: u64) -> Option<QueuedPatch<'_>> {
    let deadline = monotonic_ns() + timeout_ns;
    let len = loop {
        let seq = PATCH_SEQ.load(Ordering::Acquire);
        if let Some(len) = PATCH_RING.pop(buf) {
            break len;
        }
        let now = monotonic_ns();
        if now >= deadline || PATCH_RING.peek_len().is_some() {
            return None;
        }
        crate::sched::futex::futex_wait(&PATCH_SEQ, seq, Some(deadline - now));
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
pub fn attach_net_rx_consumer() -> Result<(), makepad_os_core::hal::HalError> {
    if NET_RX_RING.is_attached() {
        return Ok(());
    }
    if NET_RX_CLAIMED.swap(true, Ordering::AcqRel) {
        // Another thread is attaching at this moment: its ring is the ring.
        while NET_RX_CLAIMED.load(Ordering::Acquire) && !NET_RX_RING.is_attached() {
            core::hint::spin_loop();
        }
        return if NET_RX_RING.is_attached() { Ok(()) } else { Err(makepad_os_core::hal::HalError::OutOfMemory) };
    }
    if let Err(e) = vmm::vma_reserve(vmm::VA_NET_RX_RING_BASE, NET_RX_RING_LEN as u64, vmm::VmaKind::AnonRw, PageFlags::READ.union(PageFlags::WRITE)) {
        NET_RX_CLAIMED.store(false, Ordering::Release);
        return Err(e);
    }
    for page in (0..NET_RX_RING_LEN as u64).step_by(PAGE_SIZE as usize) {
        unsafe { ((vmm::VA_NET_RX_RING_BASE + page) as *mut u8).write_volatile(0) };
    }
    unsafe { NET_RX_RING.attach(vmm::VA_NET_RX_RING_BASE as *mut u8, NET_RX_RING_LEN) };
    Ok(())
}

/// The next forwarded frame, copied to `out`. Never waits (see `net_rx_seq_word`). Callers
/// on several threads take turns: each frame goes to one of them.
pub fn try_recv_raw_frame(out: &mut [u8]) -> RawFrame {
    let _one_reader = NET_RX_READER.lock();
    match NET_RX_RING.pop(out) {
        Some(len) => RawFrame::Frame(len),
        None => NET_RX_RING.peek_len().map_or(RawFrame::Empty, RawFrame::TooLong),
    }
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
    if timeout_ns != 0 && PATCH_RING.peek_len().is_none() && PATCH_SEQ.load(Ordering::Acquire) == last_seq {
        crate::sched::futex::futex_wait(&PATCH_SEQ, last_seq, (timeout_ns >= 0).then_some(timeout_ns as u64));
    }
    PATCH_SEQ.load(Ordering::Acquire)
}

/// Length of the next queued patch as `take_patch` copies it (its `OtaPatchMeta`, then the
/// payload), if one is waiting.
pub fn next_patch_len() -> Option<usize> {
    PATCH_RING.peek_len()
}

/// Asks the gateway who it is and pings it: the answers show up in `STATS`.
#[cfg(feature = "selftest")]
pub fn probe_gateway() -> bool {
    use makepad_os_core::abi::{NET_HOST_IP, NET_HOST_MAC};
    use makepad_os_core::net_proto::{build_arp, build_icmp, ARP_OP_REQUEST, ICMP_ECHO_REQUEST, MAC_BROADCAST};
    let mut frame = [0u8; 128];
    let me = local();
    let arp = build_arp(&mut frame, ARP_OP_REQUEST, &me, &Endpoint::new(MAC_BROADCAST, NET_HOST_IP, 0)).is_some_and(|len| send_frame(&frame[..len]));
    // Identifier, sequence number, then data.
    let body = *b"\x4D\x4B\x00\x01makepados";
    let gateway = Endpoint::new(NET_HOST_MAC, NET_HOST_IP, 0);
    arp && build_icmp(&mut frame, ICMP_ECHO_REQUEST, &me, &gateway, next_ident(), &body).is_some_and(|len| send_frame(&frame[..len]))
}

const _: () = assert!(OTA_ACK_LEN + 42 <= 128);
