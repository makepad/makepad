//! Framing and CPU-owned staging for the USB bulk OUT endpoint.
use crate::{arch, chainload::{Boot, Handoff, Origin}};
use makepad_os_core::{
    dtb::DtbMemRegion,
    ota::{OtaAck, OtaHeader, OtaStatus, OtaStreamParser, ParseStep, PushKind, OTA_FLAG_EXPECT_ACK},
};

pub const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
pub const PING_CAP_REPORTED: u32 = 1 << 4;
pub const PING_CAP_AP_WDT_OK: u32 = 1 << 5;

pub(crate) enum After {
    Idle,
    Adt,
    Jump(Handoff),
    Reboot,
}
pub(crate) enum Tx {
    Idle,
    Console,
    Ack(After),
    Adt(usize),
}
pub(crate) struct Reply {
    pub ack: OtaAck,
    pub after: After,
}

/// What a frame may use: `boot` is absent in telemetry-only mode (no kexec, no ADT read).
pub(crate) struct Ctx<'b> {
    pub boot: Option<&'b Boot<'b>>,
    pub chip: u32,
    pub ap_wdt_ok: bool,
    pub has_wdt: bool,
    pub epoch: u32,
}

pub(crate) struct Receiver {
    parser: OtaStreamParser,
    seq: u32,
    scratch: Option<DtbMemRegion>,
    discard: usize,
    rejection: OtaStatus,
}
impl Receiver {
    pub fn new() -> Self {
        Self {
            parser: OtaStreamParser::new(u32::MAX as usize),
            seq: 0,
            scratch: None,
            discard: 0,
            rejection: OtaStatus::BadPayload,
        }
    }
    pub fn in_flight(&self) -> bool { self.scratch.is_some() || self.discard != 0 }
    pub fn payload_remaining(&self) -> usize {
        if self.scratch.is_some() { self.parser.payload_remaining() } else { self.discard }
    }
    fn header(&mut self, h: OtaHeader, boot: Option<&Boot>, notice: &mut Option<&'static str>) {
        self.seq = h.seq;
        let failure = if h.flags & !OTA_FLAG_EXPECT_ACK != 0 {
            OtaStatus::BadPayload
        } else if h.push_kind() == Some(PushKind::KernelKexec) {
            match boot.ok_or("telemetry-only: kexec refused").and_then(|b| b.staging(h.payload_len as usize)) {
                Ok(r) => {
                    self.scratch = Some(r);
                    return;
                }
                Err(e) => {
                    *notice = Some(e);
                    OtaStatus::BadPayload
                }
            }
        } else {
            OtaStatus::BadPayload
        };
        self.parser.reset();
        self.rejection = failure;
        self.discard = h.payload_len as usize;
    }
    fn finish(
        &mut self,
        h: OtaHeader,
        ctx: &Ctx,
        notice: &mut Option<&'static str>,
    ) -> (OtaStatus, u32, After) {
        let (boot, has_wdt) = (ctx.boot, ctx.has_wdt);
        self.seq = h.seq;
        if h.flags & !OTA_FLAG_EXPECT_ACK != 0 {
            return (OtaStatus::BadPayload, 0, After::Idle);
        }
        match (h.push_kind(), h.payload_len) {
            (Some(PushKind::Ping), 0) => {
                let mut detail = ctx.chip << 16 | PING_CAP_REPORTED | u32::from(arch::mmu_on()) << 2 | arch::current_el() as u32;
                if boot.is_some_and(|b| b.refusal().is_none()) { detail |= PING_CAP_HOTLOAD_OK; }
                if ctx.ap_wdt_ok { detail |= PING_CAP_AP_WDT_OK; }
                (OtaStatus::Ok, detail, After::Idle)
            }
            (Some(PushKind::ReadPstore), 0) if boot.is_some() => {
                (OtaStatus::Ok, boot.map_or(0, |b| b.args.device_tree_len), After::Adt)
            }
            (Some(PushKind::Reboot), 0) if has_wdt => (OtaStatus::Ok, 0, After::Reboot),
            (Some(PushKind::KernelKexec), _) => {
                if let (Some(s), Some(boot)) = (self.scratch.take(), boot) {
                    let bytes = unsafe { core::slice::from_raw_parts(s.base as *const u8, s.size as usize) };
                    match boot.prepare(bytes, s, Origin::UsbHotload) {
                        Ok(handoff) => return (OtaStatus::Ok, 0, After::Jump(handoff)),
                        Err(e) => *notice = Some(e),
                    }
                }
                (OtaStatus::BadPayload, 0, After::Idle)
            }
            _ => (OtaStatus::UnsupportedKind, 0, After::Idle),
        }
    }
    pub fn receive(
        &mut self,
        bytes: &[u8],
        ctx: &Ctx,
        notice: &mut Option<&'static str>,
    ) -> (usize, Option<Reply>) {
        let mut used = 0;
        while used < bytes.len() {
            let step = if self.discard != 0 {
                // Refused frame bodies remain opaque, even if they contain another MKPO header.
                let n = self.discard.min(bytes.len() - used);
                used += n;
                self.discard -= n;
                if self.discard != 0 {
                    continue;
                }
                ParseStep::Error(self.rejection)
            } else if let Some(s) = self.scratch {
                let n = self.parser.payload_remaining().min(bytes.len() - used);
                let dst = unsafe { core::slice::from_raw_parts_mut(s.base as *mut u8, s.size as usize) };
                let step = self.parser.push_payload_chunk(&bytes[used..used + n], dst);
                used += n;
                step
            } else {
                used += 1;
                self.parser.push_header_byte(bytes[used - 1])
            };
            let (status, detail, after) = match step {
                ParseStep::NeedMore => continue,
                ParseStep::HeaderReady(h) => {
                    self.header(h, ctx.boot, notice);
                    continue;
                }
                ParseStep::Error(e) => (e, 0, After::Idle),
                ParseStep::FrameComplete(h) => self.finish(h, ctx, notice),
            };
            let ack = OtaAck::new(status, self.seq, ctx.epoch, detail);
            *self = Self::new();
            return (used, Some(Reply { ack, after }));
        }
        (used, None)
    }
}
