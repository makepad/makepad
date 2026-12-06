//! Single-owner polled responder. A retransmitted last upload chunk repeats the verdict.
//! The final verdict is enqueued before DMA, timers or other cores are stopped.
use super::{gmac_safe::Gmac, kexec, psci, pstore_console, rk3399_boot::RAMOOPS, timer};
use alloc::vec::Vec;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, BootNetwork, KEXEC_MAX_BYTES},
    dtb::DtbMemRegion,
    net_proto::{self as net, ChunkAssembler, ChunkHeader, ChunkStep, Endpoint, Packet, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{self, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_HEADER_LEN},
};
use makepad_os_rk3399_soc::{mmio::PhysMmio, tsadc_pwm_wdt::Watchdog};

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
        let mut handoff = None;
        let mut reboot = false;
        let result = ota::verify_frame(frame).and_then(|(header, payload)| {
            authorize_ota_header(self.ota_key.as_ref(), &header)?;
            match header.push_kind() {
                Some(PushKind::Ping) if payload.is_empty() => verdict.detail = link.epoch,
                Some(PushKind::KernelKexec) => {
                    let dry = header.flags & OTA_FLAG_DRY_RUN != 0;
                    let trampoline = self.trampoline.as_ref().ok_or(OtaStatus::OutOfMemory)?;
                    let plan = kexec::Prepared::new(trampoline, payload, self.slots, self.dtb).ok_or(OtaStatus::BadPayload)?;
                    if !dry {
                        handoff = Some(plan);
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
                Some(PushKind::Reboot) if payload.is_empty() => {
                    reboot = true;
                }
                Some(PushKind::Ping | PushKind::Reboot) => return Err(OtaStatus::BadPayload),
                _ => return Err(OtaStatus::UnsupportedKind),
            }
            Ok(())
        });
        if let Err(status) = result {
            verdict.status = status;
        }
        if !link.ack(peer, verdict.status, seq, verdict.detail) {
            // A retry must never report successful execution of an action we could not
            // acknowledge and therefore did not perform.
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
    completed: Option<(ChunkHeader, u32, Verdict)>,
    first: Option<OtaHeader>,
    last_progress: u64,
}

impl Upload {
    fn accept(&mut self, board: &Board, link: &mut Link, peer: Endpoint, h: ChunkHeader, data: &[u8]) {
        if h.offset == 0 && h.seq == 0 {
            let Some(head) = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes) else { return };
            let total = h.total_len as usize;
            if head.magic != ota::OTA_MAGIC
                || head.version != ota::OTA_VERSION
                || head.header_crc32 != head.compute_crc32()
                || head.payload_len as usize + OTA_HEADER_LEN != total
                || head.push_kind() != Some(PushKind::KernelKexec)
            {
                link.ack(peer, OtaStatus::BadPayload, head.seq, 0);
                return;
            }
            if total > KEXEC_MAX_BYTES + OTA_HEADER_LEN {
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
        if let Some((last, seq, verdict)) = self.completed {
            if h == last {
                link.ack(peer, verdict.status, seq, verdict.detail);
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
                let (seq, v) = board.dispatch(link, peer, &self.frame);
                self.completed = Some((h, seq, v));
                self.frame = Vec::new();
            }
        }
    }
}

const NO_PEER_RECOVERY_NS: u64 = 35_000_000_000;

pub fn serve(network: BootNetwork, epoch: u64, slots: &[DtbMemRegion], dtb: DtbMemRegion, wdt: Watchdog<PhysMmio>) -> ! {
    let board = Board { trampoline: kexec::Trampoline::new(), slots, dtb, ota_key: network.ota_key };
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
    let mut rx = [0; ETH_MAX_FRAME];
    let mut reply = [0; ETH_MAX_FRAME];
    let mut upload = Upload::default();
    let serve_start_ns = timer::monotonic_ns();
    let mut heard_peer = false;
    loop {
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
        let Ok(packet) = net::parse_frame(&rx[..n]) else { continue };
        if let Some(n) = net::auto_reply(&me, &packet, link.ident, &mut reply) {
            heard_peer = true;
            link.nic.tx_frame(&reply[..n]);
            continue;
        }
        if let Packet::Udp { src, dst, payload } = packet {
            if dst != me {
                continue;
            }
            heard_peer = true;
            if let Some((h, data)) = net::parse_chunk(payload) {
                upload.accept(&board, &mut link, src, h, data);
            } else if payload.starts_with(&ota::OTA_MAGIC) {
                // Even a single-datagram Image must stage in contiguous direct-mapped RAM.
                let frame = payload.to_vec();
                board.dispatch(&mut link, src, &frame);
            }
        }
    }
}
