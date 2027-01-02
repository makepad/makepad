//! Stage-2 UDP OTA responder on `NET_SAFE_UDP_PORT` (9000): answers `Ping`, `Reboot`,
//! `ReadPstore`, and chunked `MKPU` `KernelKexec` uploads straight into `KexecRx` without
//! buffering the 120-byte header in the kexec staging area.
//!
//! `ReadPstore` (here and on the USB-C console) answers its payload: `""` or `"crash"` the
//! newest `/var/crash/` report, kept since this boot's harvest so no reply takes the store's
//! lock; `"console"` the kernel log's tail. Over UDP the text follows the ACK (`detail` its
//! length) as `MKPU` chunks, as on the other boards. Only authenticated UDP
//! also accepts `"sched"` for cumulative scheduling and network counters.
//!
//! Two signed requests change the store, in recovery and while the resident runs. `apple-house`
//! does the writing, and the answer follows when it is durable:
//! * `KernelSlotStage` puts a kernel into the inactive slot and arms its trial. It starts with
//!   the next reboot.
//! * `RebootStock` restarts into Stage-2 recovery, once: USB-C and Ethernet stay up and the
//!   resident is not started. The boot after that is a normal one.
use super::super::{
    apple_cpu_dvfs::service_policy::text_reply,
    apple_kexec::{Prepared, SmpKexecHandoff},
    boot_store::StoreDev,
    timer, Arm64,
};
use super::apple_hw::{self, DMA_OWNER_DCP, DMA_OWNER_SERROR};
use super::apple_m0_contract::PING_CAP_HOTLOAD_OK;
use super::apple_jit::{self, OtaJob};
use super::KexecRx;
use alloc::{sync::Arc, vec::Vec};
use core::{fmt::Write, sync::atomic::{AtomicBool, Ordering}};
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, parse_ota_key},
    dtb::{DtbMemRegion, DtbRegionList},
    kernel_verify::KEXEC_MAX_BYTES,
    net_proto::{build_chunk, build_udp, parse_chunk, ChunkHeader, Endpoint, NetDevice, CHUNK_HDR_LEN, CHUNK_MAX_DATA, ETH_MAX_FRAME},
    ota::{
        verify_frame, OtaAck, OtaHeader, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_EXPECT_ACK,
        OTA_FLAG_SIGNED, OTA_HEADER_LEN, OTA_MAGIC, OTA_VERSION, REBOOT_STOCK_PAYLOAD,
    },
    store::Store,
    sync::IrqSpinLock,
};
use makepad_os_apple_core::{
    apple_adt::MAX_FDT_SIZE,
    apple_silicon::ApplePlatformInfo,
};

const STALE_PEER_NS: u64 = 3_000_000_000;
const FINAL_ACK_REPEATS: usize = 3;
/// The longest `ReadPstore` payload: the name of what to read.
const READ_PSTORE_MAX_PAYLOAD: usize = 16;
/// The longest datagram that is a whole request: a header and a name or a confirmation.
const CONTROL_MAX: usize = OTA_HEADER_LEN + if READ_PSTORE_MAX_PAYLOAD > REBOOT_STOCK_PAYLOAD.len() { READ_PSTORE_MAX_PAYLOAD } else { REBOOT_STOCK_PAYLOAD.len() };
/// How long one reply chunk may wait for room in the transmit ring.
const TEXT_SEND_WAIT_NS: u64 = 20_000_000;
/// The kernel log is a 64 KiB ring: its whole tail.
const CONSOLE_TAIL: usize = 64 * 1024;

/// The newest crash report, as `arm_crash_slot` found it after this boot's harvest.
static CRASH_REPORT: IrqSpinLock<Option<Arc<[u8]>>, Arm64> = IrqSpinLock::new(None);

/// Reads the newest crash report in `/var/crash/`: the last name in its index.
pub(super) fn newest_crash_report(s: &mut Store<'static, StoreDev>) -> Option<Vec<u8>> {
    use crate::crash_harvest::{get_small, CRASH_DIR, INDEX_KEY};
    let index = get_small(s, INDEX_KEY).ok()??;
    let name = core::str::from_utf8(&index).ok()?.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    get_small(s, [CRASH_DIR, name, ".txt"].concat().as_bytes()).ok()?
}

/// Keeps `report` for `ReadPstore` replies.
pub(super) fn keep_crash_report(report: Option<Vec<u8>>) {
    let report = report.map(Arc::<[u8]>::from);
    let old = core::mem::replace(&mut *CRASH_REPORT.lock(), report);
    drop(old);
}

/// The text a `ReadPstore` with `payload` asks for, possibly empty.
pub(super) fn read_pstore(payload: &[u8]) -> Result<Vec<u8>, OtaStatus> {
    let mut text = Vec::new();
    match payload {
        b"" | b"crash" => {
            let report = CRASH_REPORT.lock().clone();
            if let Some(report) = report {
                text.try_reserve_exact(report.len()).map_err(|_| OtaStatus::OutOfMemory)?;
                text.extend_from_slice(&report);
            }
        }
        b"console" => {
            text.try_reserve_exact(CONSOLE_TAIL).map_err(|_| OtaStatus::OutOfMemory)?;
            apple_hw::log_tail(CONSOLE_TAIL, |piece| text.extend_from_slice(piece));
        }
        _ => return Err(OtaStatus::BadPayload),
    }
    Ok(text)
}

/// The boot arguments hold a key, so the store needs none of its own.
static KEY_IN_BOOTARGS: AtomicBool = AtomicBool::new(false);
/// A key put in force since the last signed request, wherever [`NetOta`] runs.
static NEW_KEY: IrqSpinLock<Option<[u8; 32]>, Arm64> = IrqSpinLock::new(None);

pub fn key_in_bootargs() -> bool { KEY_IN_BOOTARGS.load(Ordering::Acquire) }

pub fn use_ota_key(key: [u8; 32]) { *NEW_KEY.lock() = Some(key); }

/// Extract a single valid `mkp_ota_key=<six words or 64 hex digits>` from `/chosen/bootargs`.
/// Fails closed (`None`) if absent, malformed, or repeated.
fn parse_bootargs_ota_key(bootargs: Option<&str>) -> Option<[u8; 32]> {
    let mut found = None;
    for token in bootargs?.split_ascii_whitespace() {
        if token == "mkp_ota_key" {
            return None;
        }
        if let Some(text) = token.strip_prefix("mkp_ota_key=") {
            if found.is_some() {
                return None;
            }
            found = Some(parse_ota_key(text)?);
        }
    }
    found
}

#[derive(Clone)]
pub struct NetOtaContext {
    pub chip: u16,
    pub ram: DtbRegionList,
    pub reserved: DtbRegionList,
    pub fb: Option<DtbMemRegion>,
    pub epoch: u32,
    pub capability: u32,
    pub ota_key: Option<[u8; 32]>,
    pub smp_handoff: Option<SmpKexecHandoff>,
}

impl NetOtaContext {
    pub fn new(chip: u16, info: &ApplePlatformInfo, kexec_allowed: bool, bootargs: Option<&str>) -> Self {
        let ota_key = parse_bootargs_ota_key(bootargs);
        KEY_IN_BOOTARGS.store(ota_key.is_some(), Ordering::Release);
        let net_kexec_ready = kexec_allowed && ota_key.is_some();
        let capability = super::stage2_ping(chip, net_kexec_ready);
        Self {
            chip,
            ram: info.memory,
            reserved: info.reserved_memory,
            fb: info.simplefb.map(|f| DtbMemRegion { base: f.phys_base, size: f.size }),
            epoch: timer::counter() as u32,
            capability,
            ota_key,
            smp_handoff: None,
        }
    }

    pub fn configure_smp_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        if safe {
            self.smp_handoff = handoff;
        } else {
            self.capability &= !PING_CAP_HOTLOAD_OK;
            self.smp_handoff = None;
        }
    }
}

struct ActiveUpload {
    peer: Endpoint,
    header: OtaHeader,
    total_len: u32,
    received: u32,
    next_seq: u32,
    last_progress_ns: u64,
    parser: OtaStreamParser,
    staging: KexecRx,
}

/// A request whose outcome `apple-house` decides.
struct StoreJob {
    peer: Endpoint,
    /// The address the request came to: its answer leaves from there.
    local: Endpoint,
    header: OtaHeader,
    total_len: u32,
    /// The answer, for a peer that missed it. `None` while the job runs.
    answer: Option<OtaAck>,
}

pub struct NetOta {
    ctx: NetOtaContext,
    upload: Option<ActiveUpload>,
    job: Option<StoreJob>,
    pub kexec: Option<Prepared>,
    pub reboot: bool,
    /// A signed request arrived since [`Self::take_host_contact`].
    host_contact: bool,
}

impl NetOta {
    pub fn new(ctx: NetOtaContext) -> Self {
        Self { ctx, upload: None, job: None, kexec: None, reboot: false, host_contact: false }
    }

    pub fn has_key(&self) -> bool { self.ctx.ota_key.is_some() }

    /// Whether a host with the key is at work here: it asked for something since the last call,
    /// or its upload or store job is not finished.
    pub fn take_host_contact(&mut self) -> bool {
        core::mem::take(&mut self.host_contact) || self.upload.is_some() || self.job_running()
    }

    /// Anybody may send an unsigned `Ping`: it is answered, but is no contact.
    fn authorize(&mut self, header: &OtaHeader) -> Result<(), OtaStatus> {
        if let Some(key) = NEW_KEY.lock().take() { self.ctx.ota_key = Some(key); }
        authorize_ota_header(self.ctx.ota_key.as_ref(), header)?;
        self.host_contact |= header.flags & OTA_FLAG_SIGNED != 0;
        Ok(())
    }

    pub fn set_ota_key(&mut self, key: [u8; 32]) {
        self.ctx.ota_key = Some(key);
    }

    pub fn configure_smp_kexec(&mut self, safe: bool, handoff: Option<SmpKexecHandoff>) {
        self.ctx.configure_smp_kexec(safe, handoff);
    }

    pub fn on_udp(
        &mut self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        dst_port: u16,
        payload: &[u8],
        ident: &mut u16,
        log: &mut dyn Write,
    ) -> bool {
        if dst_port != NET_SAFE_UDP_PORT || self.kexec.is_some() || self.reboot {
            return false;
        }
        if let Some((chunk, data)) = parse_chunk(payload) {
            return self.on_chunk(dev, local, peer, chunk, data, ident, log);
        }
        if (OTA_HEADER_LEN..=CONTROL_MAX).contains(&payload.len()) && payload[..4] == OTA_MAGIC {
            return self.on_control(dev, local, peer, payload, ident, log);
        }
        false
    }

    fn send_ack(
        &self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        ack: OtaAck,
        ident: &mut u16,
    ) -> bool {
        let mut frame = [0u8; ETH_MAX_FRAME];
        let src = Endpoint::new(local.mac, local.ip, NET_SAFE_UDP_PORT);
        let Some(n) = build_udp(&mut frame, &src, &peer, *ident, &ack.to_bytes()) else { return false };
        *ident = ident.wrapping_add(1);
        dev.send(&frame[..n])
    }

    fn send_final_ack(
        &self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        ack: OtaAck,
        ident: &mut u16,
    ) {
        for _ in 0..FINAL_ACK_REPEATS {
            let _ = self.send_ack(dev, local, peer, ack, ident);
            timer::delay_us(200);
        }
        let start = timer::monotonic_ns();
        while !dev.tx_idle() && timer::monotonic_ns().saturating_sub(start) < 20_000_000 {
            core::hint::spin_loop();
        }
        // Let the last ACK leave the PHY wire before quiescing the NIC.
        timer::delay_us(3_000);
    }

    fn job_running(&self) -> bool { self.job.as_ref().is_some_and(|j| j.answer.is_none()) }

    /// Hands `job` over. Its answer comes now or through [`Self::poll_job`].
    fn submit(&mut self, dev: &mut dyn NetDevice, job: OtaJob, request: StoreJob, ident: &mut u16) {
        self.job = Some(request);
        if let Some(result) = apple_jit::submit_ota_job(job) { self.finish_job(dev, result, ident); }
    }

    /// Answers a finished job through the NIC its request came in on.
    pub fn poll_job(&mut self, dev: &mut dyn NetDevice, mac: [u8; 6], ident: &mut u16) {
        if !self.job.as_ref().is_some_and(|j| j.answer.is_none() && j.local.mac == mac) { return; }
        if let Some(result) = apple_jit::take_ota_result() { self.finish_job(dev, result, ident); }
    }

    fn finish_job(&mut self, dev: &mut dyn NetDevice, (status, detail): (OtaStatus, u32), ident: &mut u16) {
        let Some(mut job) = self.job.take() else { return };
        let ack = OtaAck::new(status, job.header.seq, self.ctx.epoch, detail);
        self.send_final_ack(dev, &job.local, job.peer, ack, ident);
        self.reboot |= status == OtaStatus::Ok && job.header.push_kind() == Some(PushKind::RebootStock);
        job.answer = Some(ack);
        self.job = Some(job);
    }

    fn on_control(
        &mut self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        bytes: &[u8],
        ident: &mut u16,
        log: &mut dyn Write,
    ) -> bool {
        let Some(raw) = bytes.first_chunk::<OTA_HEADER_LEN>() else { return false };
        let h = OtaHeader::from_bytes(raw);
        let read = h.push_kind() == Some(PushKind::ReadPstore);
        let hold = h.push_kind() == Some(PushKind::RebootStock);
        let mut text = Vec::new();
        let (status, detail) = if h.version != OTA_VERSION {
            (OtaStatus::BadMagicOrVersion, 0)
        } else if h.header_crc32 != h.compute_crc32() {
            (OtaStatus::BadHeaderCrc, 0)
        } else if bytes.len() - OTA_HEADER_LEN != h.payload_len as usize
            || (h.payload_len != 0 && !read && !hold)
            || h.flags & !(OTA_FLAG_EXPECT_ACK | OTA_FLAG_SIGNED) != 0
        {
            (OtaStatus::BadPayload, 0)
        } else if let Err(status) = self.authorize(&h) {
            (status, 0)
        } else if read {
            match verify_frame(bytes).and_then(|(_, payload)| {
                if payload != b"sched" { return read_pstore(payload); }
                text_reply(super::super::sched_arm64::activity_snapshot).ok_or(OtaStatus::OutOfMemory)
            }) {
                Ok(t) => {
                    text = t;
                    (OtaStatus::Ok, text.len() as u32)
                }
                Err(status) => (status, 0),
            }
        } else if hold {
            match verify_frame(bytes) {
                Ok((_, payload)) if payload == REBOOT_STOCK_PAYLOAD => {
                    // A repeated request, or one behind a store write: the peer asks again.
                    if self.job_running() { return false; }
                    let _ = writeln!(log, "[net-ota] Authenticated reboot into recovery requested over Ethernet");
                    let request = StoreJob { peer, local: *local, header: h, total_len: 0, answer: None };
                    self.submit(dev, OtaJob::HoldRecovery, request, ident);
                    return true;
                }
                Ok(_) => (OtaStatus::BadPayload, 0),
                Err(status) => (status, 0),
            }
        } else {
            match h.push_kind() {
                Some(PushKind::Ping) => (OtaStatus::Ok, self.ctx.capability),
                Some(PushKind::Reboot) => {
                    let _ = writeln!(log, "[net-ota] Authenticated Reboot requested over Ethernet");
                    let ack = OtaAck::new(OtaStatus::Ok, h.seq, self.ctx.epoch, 0);
                    self.send_final_ack(dev, local, peer, ack, ident);
                    self.reboot = true;
                    return true;
                }
                _ => (OtaStatus::UnsupportedKind, 0),
            }
        };
        let ack = OtaAck::new(status, h.seq, self.ctx.epoch, detail);
        let sent = self.send_ack(dev, local, peer, ack, ident);
        if sent {
            self.send_text(dev, local, peer, &text, ident);
        }
        sent
    }

    /// A `ReadPstore` reply's text as `MKPU` chunks, oldest first. Not acknowledged: the
    /// reader asks again for a snapshot it missed part of.
    fn send_text(&self, dev: &mut dyn NetDevice, local: &Endpoint, peer: Endpoint, text: &[u8], ident: &mut u16) {
        let src = Endpoint::new(local.mac, local.ip, NET_SAFE_UDP_PORT);
        let mut datagram = [0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
        let mut frame = [0u8; ETH_MAX_FRAME];
        for (i, piece) in text.chunks(CHUNK_MAX_DATA).enumerate() {
            let h = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: text.len() as u32 };
            let Some(n) = build_chunk(&mut datagram, h, piece) else { return };
            let Some(m) = build_udp(&mut frame, &src, &peer, *ident, &datagram[..n]) else { return };
            *ident = ident.wrapping_add(1);
            let start = timer::monotonic_ns();
            while !dev.send(&frame[..m]) {
                if timer::monotonic_ns().saturating_sub(start) >= TEXT_SEND_WAIT_NS { return; }
                core::hint::spin_loop();
            }
        }
    }

    fn on_chunk(
        &mut self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        h: ChunkHeader,
        data: &[u8],
        ident: &mut u16,
        log: &mut dyn Write,
    ) -> bool {
        let end = u64::from(h.offset) + data.len() as u64;
        if data.is_empty() || data.len() > CHUNK_MAX_DATA || (h.total_len as usize) < OTA_HEADER_LEN || end > u64::from(h.total_len) {
            return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::BadMagicOrVersion, h.seq, self.ctx.epoch, 0), ident);
        }
        let now = timer::monotonic_ns();
        // Chunks sent again after the last one arrived: everything is here, or already answered.
        if let Some(job) = self.job.as_ref().filter(|j| j.peer == peer && j.total_len == h.total_len) {
            let head = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes);
            if h.offset != 0 || head == Some(job.header) {
                let ack = job.answer.unwrap_or(OtaAck::new(OtaStatus::ChunkAck, h.seq, self.ctx.epoch, h.total_len));
                return self.send_ack(dev, local, peer, ack, ident);
            }
        }
        if h.seq == 0 && h.offset == 0 {
            // One store job at a time. The peer asks again.
            if self.job_running() { return false; }
            let Some(head) = data.first_chunk::<OTA_HEADER_LEN>().map(OtaHeader::from_bytes) else {
                return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::BadMagicOrVersion, h.seq, self.ctx.epoch, 0), ident);
            };
            let payload_len = head.payload_len as usize;
            let reject = if head.magic != OTA_MAGIC || head.version != OTA_VERSION {
                Some(OtaStatus::BadMagicOrVersion)
            } else if head.header_crc32 != head.compute_crc32() {
                Some(OtaStatus::BadHeaderCrc)
            } else if head.flags & !(OTA_FLAG_EXPECT_ACK | OTA_FLAG_SIGNED) != 0 {
                Some(OtaStatus::BadPayload)
            } else if let Err(status) = self.authorize(&head) {
                Some(status)
            } else if !match head.push_kind() {
                Some(PushKind::KernelKexec) => self.ctx.capability & PING_CAP_HOTLOAD_OK != 0
                    && apple_hw::dma_owners_outstanding() & (DMA_OWNER_DCP | DMA_OWNER_SERROR) == 0,
                // Nothing runs from it before a reboot, so the live devices do not matter.
                Some(PushKind::KernelSlotStage) => head.flags & OTA_FLAG_SIGNED != 0 && head.target_slot <= 1,
                _ => false,
            } {
                Some(OtaStatus::UnsupportedKind)
            } else if payload_len.checked_add(OTA_HEADER_LEN) != Some(h.total_len as usize) {
                Some(OtaStatus::BadPayload)
            } else if payload_len > KEXEC_MAX_BYTES + if head.push_kind() == Some(PushKind::KernelKexec) { MAX_FDT_SIZE } else { 0 } {
                Some(OtaStatus::PayloadTooLarge)
            } else if payload_len < 64 {
                Some(OtaStatus::BadPayload)
            } else {
                None
            };
            if let Some(status) = reject {
                return self.send_ack(dev, local, peer, OtaAck::new(status, head.seq, self.ctx.epoch, 0), ident);
            }
            if let Some(cur) = self.upload.as_ref() {
                if cur.peer == peer && cur.header == head && cur.received >= data.len() as u32 {
                    return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::ChunkAck, h.seq, self.ctx.epoch, cur.received), ident);
                }
                if cur.peer != peer && now.saturating_sub(cur.last_progress_ns) < STALE_PEER_NS {
                    return false;
                }
            }
            self.upload = None;
            self.job = None;
            let Some(mut staging) = KexecRx::new(payload_len) else {
                return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::OutOfMemory, head.seq, self.ctx.epoch, 0), ident);
            };
            let mut parser = OtaStreamParser::new(KEXEC_MAX_BYTES + MAX_FDT_SIZE);
            let mut header_ready = false;
            for &b in &data[..OTA_HEADER_LEN] {
                match parser.push_header_byte(b) {
                    ParseStep::NeedMore => {}
                    ParseStep::HeaderReady(_) => header_ready = true,
                    ParseStep::Error(e) => {
                        return self.send_ack(dev, local, peer, OtaAck::new(e, head.seq, self.ctx.epoch, 0), ident);
                    }
                    ParseStep::FrameComplete(_) => {
                        return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::BadPayload, head.seq, self.ctx.epoch, 0), ident);
                    }
                }
            }
            if !header_ready {
                return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::BadPayload, head.seq, self.ctx.epoch, 0), ident);
            }
            let tail = &data[OTA_HEADER_LEN..];
            let step = if tail.is_empty() {
                ParseStep::NeedMore
            } else {
                parser.push_payload_chunk(tail, staging.bytes())
            };
            let up = ActiveUpload {
                peer,
                header: head,
                total_len: h.total_len,
                received: data.len() as u32,
                next_seq: 1,
                last_progress_ns: now,
                parser,
                staging,
            };
            return self.handle_step(dev, local, peer, h.seq, up, step, ident, log);
        }

        let Some(mut up) = self.upload.take() else {
            return false;
        };
        if up.peer != peer {
            self.upload = Some(up);
            return false;
        }
        if h.total_len != up.total_len || h.seq != up.next_seq || h.offset != up.received {
            let received = up.received;
            self.upload = Some(up);
            return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::ChunkAck, h.seq, self.ctx.epoch, received), ident);
        }
        let step = up.parser.push_payload_chunk(data, up.staging.bytes());
        up.received = end as u32;
        up.next_seq += 1;
        up.last_progress_ns = now;
        self.handle_step(dev, local, peer, h.seq, up, step, ident, log)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_step(
        &mut self,
        dev: &mut dyn NetDevice,
        local: &Endpoint,
        peer: Endpoint,
        chunk_seq: u32,
        up: ActiveUpload,
        step: ParseStep,
        ident: &mut u16,
        log: &mut dyn Write,
    ) -> bool {
        match step {
            ParseStep::NeedMore => {
                let received = up.received;
                self.upload = Some(up);
                self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::ChunkAck, chunk_seq, self.ctx.epoch, received), ident)
            }
            ParseStep::Error(e) => {
                self.send_ack(dev, local, peer, OtaAck::new(e, up.header.seq, self.ctx.epoch, 0), ident)
            }
            ParseStep::HeaderReady(_) => {
                self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::InternalError, up.header.seq, self.ctx.epoch, 0), ident)
            }
            ParseStep::FrameComplete(head) if head.push_kind() == Some(PushKind::KernelSlotStage) => {
                let _ = writeln!(log, "[net-ota] kernel for slot {} received ({} bytes)", (b'A' + head.target_slot) as char, head.payload_len);
                let job = OtaJob::StageSlot { image: up.staging, slot: head.target_slot, tries: head.pending_tries };
                self.submit(dev, job, StoreJob { peer, local: *local, header: up.header, total_len: up.total_len, answer: None }, ident);
                true
            }
            ParseStep::FrameComplete(head) => {
                if apple_hw::dma_owners_outstanding() & (DMA_OWNER_DCP | DMA_OWNER_SERROR) != 0 {
                    let _ = writeln!(log, "[net-ota] kexec refused: DCP DMA or pending SError");
                    return self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::UnsupportedKind, head.seq, self.ctx.epoch, 0), ident);
                }
                match Prepared::new(
                    up.staging,
                    self.ctx.chip,
                    self.ctx.ram.as_slice(),
                    self.ctx.reserved.as_slice(),
                    self.ctx.fb,
                    self.ctx.smp_handoff.as_ref(),
                ) {
                    Ok(plan) => {
                        let _ = writeln!(log, "[net-ota] KernelKexec prepared ({} bytes), sending ACK", head.payload_len);
                        let ack = OtaAck::new(OtaStatus::Ok, head.seq, self.ctx.epoch, 0);
                        self.send_final_ack(dev, local, peer, ack, ident);
                        self.kexec = Some(plan);
                        true
                    }
                    Err(msg) => {
                        let _ = writeln!(log, "[net-ota] kexec refused: {msg}");
                        self.send_ack(dev, local, peer, OtaAck::new(OtaStatus::BadPayload, head.seq, self.ctx.epoch, 0), ident)
                    }
                }
            }
        }
    }
}
