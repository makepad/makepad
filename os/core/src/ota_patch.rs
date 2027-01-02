//! Source patches between a maintenance responder and the resident image's patch service.
//!
//! The responder authenticates a `JitSourcePatch` that arrived whole and queues it for the
//! service; the service answers it through the PAL (`ota_patch_ack`, `ota_patch_reply`) and the
//! responder sends the answer. The sender repeats the patch while the service works on it, so
//! the responder keeps the last patch and, once it came, its answer: a repeat is answered
//! again and never queued twice.

use crate::abi::OTA_PATCH_REPLY_TEXT_MAX;
use crate::net_proto::Endpoint;
use crate::ota::{split_patch_payload, OtaHeader, OtaPatchMeta, OtaStatus, PushKind};
use crate::store::STORE_MAX_KEY_LEN;
use alloc::vec::Vec;

/// Where the store keeps an edit of `/src/<rel>`.
pub const EDITS_PREFIX: &str = "/overlay/src/";

/// The file a source patch may edit: `/src/<rel>`, a `.rs` or `.splash` file whose every
/// component is a plain name, and whose edit fits a store key. Returns `rel`.
pub fn edit_path(path: &str) -> Result<&str, &'static str> {
    let rel = path.strip_prefix("/src/").ok_or("an edit is a file under /src/")?;
    if rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") || rel.contains(['\\', '\0']) {
        return Err("an edit's path names plain folders and a file");
    }
    if !(rel.ends_with(".rs") || rel.ends_with(".splash")) {
        return Err("an edit is a .rs or .splash file");
    }
    if EDITS_PREFIX.len() + rel.len() > STORE_MAX_KEY_LEN {
        return Err("the path is too long for the store");
    }
    Ok(rel)
}

/// What a `PushKind::AppControl` asks of the edited app. It travels as a patch does, under a name
/// no source file can have (`edit_path`), so the service tells the two apart by the name alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppControl {
    /// Which generation of the app runs, and how it came up.
    Status,
    /// Ends the running app and launches it again in place, without a reboot.
    Restart {
        /// Launch the image's own app: the saved edits stay in the store and do not run.
        pristine: bool,
        /// Remove the saved edits first.
        clear_overlay: bool,
    },
}

impl AppControl {
    const PREFIX: &'static str = "app/";
    const STATUS: &'static str = "app/status";
    const RESTART: &'static str = "app/restart";
    const PRISTINE: u8 = 1;
    const CLEAR_OVERLAY: u8 = 2;

    /// The payload that asks for it, as `split_patch_payload` splits it.
    pub fn payload(self) -> Vec<u8> {
        let (name, args) = match self {
            AppControl::Status => (Self::STATUS, None),
            AppControl::Restart { pristine, clear_overlay } =>
                (Self::RESTART, Some(u8::from(pristine) * Self::PRISTINE | u8::from(clear_overlay) * Self::CLEAR_OVERLAY)),
        };
        let mut payload = Vec::from((name.len() as u16).to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.extend(args);
        payload
    }

    /// The control `name` asks for with `args`; `None` when `name` is a file's.
    pub fn decode(name: &str, args: &[u8]) -> Option<Result<Self, &'static str>> {
        if !name.starts_with(Self::PREFIX) { return None; }
        Some(match (name, args) {
            (Self::STATUS, []) => Ok(AppControl::Status),
            (Self::RESTART, &[flags]) if flags & !(Self::PRISTINE | Self::CLEAR_OVERLAY) == 0 => Ok(AppControl::Restart {
                pristine: flags & Self::PRISTINE != 0,
                clear_overlay: flags & Self::CLEAR_OVERLAY != 0,
            }),
            _ => Err("this image does not know that app control"),
        })
    }
}

/// Whether the patch service answers `kind`, with text after the ack.
pub fn served(kind: Option<PushKind>) -> bool {
    matches!(kind, Some(PushKind::JitSourcePatch | PushKind::AppControl))
}

/// An answer record: the patch's `OtaPatchMeta`, the status (`u16` LE), the ack's detail
/// (`u32` LE), then the text that follows the ack.
pub const ANSWER_HEAD_LEN: usize = OtaPatchMeta::LEN + 6;
/// The longest answer record.
pub const ANSWER_MAX_LEN: usize = ANSWER_HEAD_LEN + OTA_PATCH_REPLY_TEXT_MAX;

pub fn answer_head(meta: &OtaPatchMeta, status: u16, detail: u32) -> [u8; ANSWER_HEAD_LEN] {
    let mut head = [0; ANSWER_HEAD_LEN];
    head[..OtaPatchMeta::LEN].copy_from_slice(&meta.to_bytes());
    head[OtaPatchMeta::LEN..OtaPatchMeta::LEN + 2].copy_from_slice(&status.to_le_bytes());
    head[OtaPatchMeta::LEN + 2..].copy_from_slice(&detail.to_le_bytes());
    head
}

/// The service's answer to one patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer<'a> {
    pub meta: OtaPatchMeta,
    pub status: OtaStatus,
    pub detail: u32,
    pub text: &'a [u8],
}

impl<'a> Answer<'a> {
    pub fn decode(record: &'a [u8]) -> Option<Self> {
        let (head, text) = record.split_first_chunk::<ANSWER_HEAD_LEN>()?;
        let (meta, rest) = head.split_first_chunk::<{ OtaPatchMeta::LEN }>()?;
        let (status, detail) = rest.split_first_chunk::<2>()?;
        Some(Self {
            meta: OtaPatchMeta::from_bytes(meta),
            status: OtaStatus::from_u16(u16::from_le_bytes(*status)),
            detail: u32::from_le_bytes(detail.try_into().ok()?),
            text,
        })
    }

    pub fn peer(&self) -> Endpoint {
        Endpoint::new(self.meta.peer_mac, self.meta.peer_ip, self.meta.peer_port)
    }
}

/// What became of a patch that arrived whole.
#[derive(Debug, PartialEq, Eq)]
pub enum Received<'a> {
    /// New: handed to the queue.
    Queued,
    /// A repeat of the patch in hand, which the service has not answered yet: nothing to send.
    Pending,
    /// A repeat of the answered patch: its answer, to send again.
    Answered { status: OtaStatus, detail: u32, text: &'a [u8] },
}

struct Receipt {
    peer: Endpoint,
    header: OtaHeader,
    answer: Option<(OtaStatus, u32, Vec<u8>)>,
}

/// The responder's record of the last patch it queued.
#[derive(Default)]
pub struct PatchDesk {
    last: Option<Receipt>,
}

impl PatchDesk {
    /// An authenticated patch from `peer`. A repeat of the last one is answered from the record;
    /// a new one with a well-formed payload goes to `queue` with the meta record that leads it
    /// there, and its refusal is the patch's verdict.
    pub fn receive(
        &mut self, peer: Endpoint, header: &OtaHeader, payload: &[u8],
        queue: impl FnOnce(&[u8; OtaPatchMeta::LEN], &[u8]) -> Result<(), OtaStatus>,
    ) -> Result<Received<'_>, OtaStatus> {
        if self.repeat(peer, header).is_some() {
            return Ok(self.repeat(peer, header).expect("the patch in hand"));
        }
        let (name, _) = split_patch_payload(payload).ok_or(OtaStatus::BadPayload)?;
        // The queue carries no kind: the name must say the same as the header.
        if name.starts_with(AppControl::PREFIX.as_bytes()) != (header.push_kind() == Some(PushKind::AppControl)) {
            return Err(OtaStatus::BadPayload);
        }
        let meta = OtaPatchMeta { seq: header.seq, peer_ip: peer.ip, peer_mac: peer.mac, peer_port: peer.port };
        queue(&meta.to_bytes(), payload)?;
        self.last = Some(Receipt { peer, header: *header, answer: None });
        Ok(Received::Queued)
    }

    /// `header` from `peer` is the patch in hand: what a repeat of it gets.
    pub fn repeat(&self, peer: Endpoint, header: &OtaHeader) -> Option<Received<'_>> {
        let last = self.last.as_ref().filter(|last| last.peer == peer && last.header == *header)?;
        Some(match &last.answer {
            Some((status, detail, text)) => Received::Answered { status: *status, detail: *detail, text },
            None => Received::Pending,
        })
    }

    /// Keeps `answer` for repeats when it answers the patch in hand, and says whether it did.
    /// Without room for its text a repeat gets the ack alone.
    pub fn answered(&mut self, answer: &Answer<'_>) -> bool {
        let peer = answer.peer();
        let Some(last) = self.last.as_mut().filter(|last| last.peer == peer && last.header.seq == answer.meta.seq) else {
            return false;
        };
        let mut text = Vec::new();
        if text.try_reserve_exact(answer.text.len()).is_ok() {
            text.extend_from_slice(answer.text);
        }
        last.answer = Some((answer.status, answer.detail, text));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(seq: u32) -> OtaHeader {
        OtaHeader::for_payload(PushKind::JitSourcePatch, 0, seq, b"")
    }

    fn payload(path: &[u8], source: &[u8]) -> Vec<u8> {
        let mut p = Vec::from((path.len() as u16).to_le_bytes());
        p.extend_from_slice(path);
        p.extend_from_slice(source);
        p
    }

    const PEER: Endpoint = Endpoint { mac: [2, 0, 0, 0, 0, 1], ip: [192, 0, 2, 10], port: 40000 };

    #[test]
    fn edits_are_plain_source_files_under_src() {
        assert_eq!(edit_path("/src/apps/dso/src/app.rs"), Ok("apps/dso/src/app.rs"));
        assert_eq!(edit_path("/src/ui/theme.splash"), Ok("ui/theme.splash"));
        for bad in [
            "/std/core/lib.rs", "src/a.rs", "/src/", "/src/a.toml", "/src/Cargo.toml", "/src/../etc/ota.key.rs",
            "/src/a/../b.rs", "/src/./a.rs", "/src//a.rs", "/src/a\\b.rs", "/src/a\0.rs", "/drivers/x.rs", "/src/dir/",
        ] {
            assert!(edit_path(bad).is_err(), "{bad}");
        }
        let longest = "a".repeat(STORE_MAX_KEY_LEN - EDITS_PREFIX.len() - 3);
        assert!(edit_path(&alloc::format!("/src/{longest}.rs")).is_ok());
        assert!(edit_path(&alloc::format!("/src/{longest}x.rs")).is_err());
    }

    #[test]
    fn answers_round_trip_with_their_text() {
        let meta = OtaPatchMeta { seq: 7, peer_ip: PEER.ip, peer_mac: PEER.mac, peer_port: PEER.port };
        let mut record = Vec::from(answer_head(&meta, OtaStatus::BadPayload as u16, 5));
        record.extend_from_slice(b"error");
        let answer = Answer::decode(&record).unwrap();
        assert_eq!((answer.meta, answer.status, answer.detail, answer.text), (meta, OtaStatus::BadPayload, 5, &b"error"[..]));
        assert_eq!(answer.peer(), PEER);
        assert_eq!(Answer::decode(&record[..ANSWER_HEAD_LEN - 1]), None);
        assert_eq!(Answer::decode(&record[..ANSWER_HEAD_LEN]).unwrap().text, b"");
    }

    #[test]
    fn a_patch_is_queued_once_and_its_repeats_get_the_answer() {
        let mut desk = PatchDesk::default();
        let queued = core::cell::RefCell::new(Vec::new());
        let body = payload(b"/src/a.rs", b"fn a() {}");
        let queue = |meta: &[u8; OtaPatchMeta::LEN], p: &[u8]| -> Result<(), OtaStatus> {
            queued.borrow_mut().push((OtaPatchMeta::from_bytes(meta), p.to_vec()));
            Ok(())
        };
        assert_eq!(desk.receive(PEER, &header(1), &body, &queue), Ok(Received::Queued));
        assert_eq!(desk.receive(PEER, &header(1), &body, &queue), Ok(Received::Pending));
        let meta = {
            let queued = queued.borrow();
            assert_eq!(queued.len(), 1);
            assert_eq!((queued[0].0.seq, queued[0].0.peer_port, &queued[0].1), (1, PEER.port, &body));
            queued[0].0
        };
        // An answer to another patch is sent but not kept.
        let other = Answer { meta: OtaPatchMeta { seq: 9, ..meta }, status: OtaStatus::Ok, detail: 0, text: b"" };
        assert!(!desk.answered(&other));
        assert!(desk.answered(&Answer { meta, status: OtaStatus::BadPayload, detail: 4, text: b"oops" }));
        assert_eq!(desk.receive(PEER, &header(1), &body, |_, _| unreachable!()),
            Ok(Received::Answered { status: OtaStatus::BadPayload, detail: 4, text: b"oops" }));
        assert_eq!(desk.repeat(PEER, &header(1)), Some(Received::Answered { status: OtaStatus::BadPayload, detail: 4, text: b"oops" }));
        assert_eq!(desk.repeat(PEER, &header(2)), None);

        // Another sender, or the next patch, is new.
        let elsewhere = Endpoint { port: 40001, ..PEER };
        assert_eq!(desk.receive(elsewhere, &header(1), &body, &queue), Ok(Received::Queued));
        assert_eq!(desk.receive(PEER, &header(2), &body, &queue), Ok(Received::Queued));
        assert_eq!(queued.borrow().len(), 3);
    }

    #[test]
    fn app_controls_round_trip_under_their_own_kind() {
        let restart = |pristine, clear_overlay| AppControl::Restart { pristine, clear_overlay };
        for control in [AppControl::Status, restart(false, false), restart(true, false), restart(false, true), restart(true, true)] {
            let body = control.payload();
            let (name, args) = split_patch_payload(&body).unwrap();
            let name = core::str::from_utf8(name).unwrap();
            assert_eq!(AppControl::decode(name, args), Some(Ok(control)));
            assert!(edit_path(name).is_err());
            let asked = OtaHeader::for_payload(PushKind::AppControl, 0, 1, b"");
            assert_eq!(PatchDesk::default().receive(PEER, &asked, &body, |_, _| Ok(())), Ok(Received::Queued));
            // Neither kind passes for the other.
            assert_eq!(PatchDesk::default().receive(PEER, &header(1), &body, |_, _| unreachable!()), Err(OtaStatus::BadPayload));
            let file = payload(b"/src/a.rs", b"x");
            assert_eq!(PatchDesk::default().receive(PEER, &asked, &file, |_, _| unreachable!()), Err(OtaStatus::BadPayload));
        }
        assert_eq!(AppControl::decode("/src/a.rs", b"x"), None);
        for (name, args) in [("app/status", &b"x"[..]), ("app/restart", b""), ("app/restart", &[4]), ("app/restart", &[0, 0]), ("app/stop", b"")] {
            assert!(matches!(AppControl::decode(name, args), Some(Err(_))), "{name} {args:?}");
        }
    }

    #[test]
    fn refusals_queue_nothing_and_leave_no_record() {
        let mut desk = PatchDesk::default();
        for bad in [Vec::new(), Vec::from(0u16.to_le_bytes()), payload(b"/src/a.rs", b"")[..5].to_vec()] {
            assert_eq!(desk.receive(PEER, &header(1), &bad, |_, _| unreachable!()), Err(OtaStatus::BadPayload));
        }
        let body = payload(b"/src/a.rs", b"x");
        assert_eq!(desk.receive(PEER, &header(1), &body, |_, _| Err(OtaStatus::OutOfMemory)), Err(OtaStatus::OutOfMemory));
        // The sender's retry after a full queue is a new attempt.
        assert_eq!(desk.receive(PEER, &header(1), &body, |_, _| Ok(())), Ok(Received::Queued));
    }
}
