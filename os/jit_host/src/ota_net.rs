//! The resident's authenticated Ethernet OTA service: TCP [`wire::OTA_TCP_PORT`] on the image's
//! own address, beside the kernel's UDP rescue responder on port 9000, which it leaves alone.
//! It starts on an image provisioned with an OTA key (`/etc/ota.key`, else `/secrets/ota.key`:
//! 64 hex digits) and reads the key again for every session: without one it refuses the session
//! outright, and with one every frame is sealed under it ([`wire`]).
//!
//! - `status`: the image's revisions, the A/B kernel journal, the fleet node's leases, the
//!   store's space and what is staged.
//! - `stage <item>`: streams one payload, a [`wire::CHUNK_MAX`] at a time, into the store's
//!   staging area ([`store_update::OTA_STAGE_PREFIX`]), or a kernel image through
//!   `kernel_self_update_stage` into the inactive A/B slot. Its SHA-256 must match the request's
//!   before it is kept. Only items [`store_update::staged_target`] allows are taken: never a
//!   device key, a user file or a cache outside the code pool.
//! - `apply`: admits no new lease, waits for the running ones (or refuses, unless forced),
//!   records the staged items for `store_update::commit_staged`, and restarts into the update:
//!   a trial kexec when a kernel is staged (it commits once healthy, else the known-good slot
//!   comes back), a reboot otherwise. Once the machine takes the restart, the record stays for
//!   the next boot to commit and no lease or change is admitted until the machine goes down; a
//!   refused restart drops the record and admits leases again.
//! - `discard`: drops what is staged in the store.
//!
//! One session at a time: a second client waits for the first.

#[path = "../../tools/apple_img/src/ota_wire.rs"]
pub mod wire;

use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;
use makepad_os_core::ota::Sha256;
use makepad_os_core::store_update::{self, OtaItem, OtaRecord, OverlayEdits, OTA_APPLY_KEY, OTA_ROOT, OTA_STAGED_KEY};
use relax_compiler::inspect::json_str;
use std::io::{self, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wire::{Frame, Hello, Status, Verb, WireError, CHUNK_MAX, FLAG_DISCARD_OVERLAY, FLAG_FORCE, FLAG_KEEP_OVERLAY, KERNEL_ITEM};

/// How long a session may sit between frames, and a payload between reads.
const IDLE: Duration = Duration::from_secs(60);
/// The longest an apply waits for running leases.
const DRAIN_MAX: Duration = Duration::from_secs(600);
const DRAIN_LOOK: Duration = Duration::from_millis(100);
/// The trial's budget to boot, start the image, pass its health gate and commit, unless the
/// apply names another.
const TRIAL_DEFAULT_S: u32 = 60;

/// The fleet node's lease admission, as an update drains it.
pub trait LeaseGate: Send + Sync {
    /// Admits no new lease (each is refused as `restarting: …`) and returns how many still run.
    fn close(&self) -> usize;
    fn active(&self) -> usize;
    fn restarting(&self) -> bool;
    /// Admits leases again: the update did not go ahead.
    fn reopen(&self);
}

/// What `status` reports of the machine itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceStatus {
    pub hub_rev: String,
    pub deploy_rev: String,
    pub active_slot: Option<char>,
    pub trial_slot: Option<char>,
    /// The A/B journal: `idle`, `staging`, `trial`, `committed`, `rolled-back`, or why it is
    /// unreadable.
    pub update: String,
    pub watchdog: bool,
    /// Free and total store bytes.
    pub store: Option<(u64, u64)>,
}

/// A value on its way into the store, a chunk at a time. Dropped without [`ItemSink::keep`],
/// it leaves nothing behind.
pub trait ItemSink {
    fn write(&mut self, chunk: &[u8]) -> Result<(), String>;
    fn keep(self: Box<Self>) -> Result<(), String>;
}

/// What the service needs of the machine; the resident implements it on the PAL.
pub trait OtaDevice: Send + Sync {
    fn key(&self) -> Option<[u8; 32]>;
    /// A fresh session nonce, or None when the machine has no entropy to make one.
    fn nonce(&self) -> Option<[u8; 32]>;
    fn status(&self) -> DeviceStatus;
    fn has_build_disks(&self) -> Result<bool, String>;
    /// Writes a verified kernel image to the inactive A/B slot and returns that slot.
    fn stage_kernel(&self, image: &[u8], sha256: &[u8; 32]) -> Result<char, String>;
    /// A new value of `len` bytes at `key`, replacing any.
    fn open(&self, key: &[u8], len: u64) -> Result<Box<dyn ItemSink + '_>, String>;
    /// A small value (a record), at most [`store_update::OTA_RECORD_MAX`] bytes.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String>;
    fn put(&self, key: &[u8], value: &[u8]) -> Result<(), String>;
    fn delete(&self, key: &[u8]) -> Result<(), String>;
    fn delete_prefix(&self, prefix: &[u8]) -> Result<(), String>;
    /// Restarts into the update: a trial kexec under a `trial_s` watchdog when `kernel`, else a
    /// reboot. `Ok` when the machine took the restart, which may still be under way (an Apple
    /// Silicon reboot first flushes the store on its service core); `Err` with why it refused.
    fn restart(&self, kernel: bool, trial_s: u32) -> Result<(), String>;
}

fn kernel_staged(st: &DeviceStatus) -> bool { st.update == "staging" }

pub struct OtaService {
    device: Arc<dyn OtaDevice>,
    leases: &'static dyn LeaseGate,
    /// Why the last apply did not restart.
    last_error: Mutex<String>,
}

/// An answer, and for an apply that goes ahead, the restart that follows it.
struct Answer {
    status: Status,
    text: String,
    restart: Option<(bool, u32)>,
}

fn answer(status: Status, text: impl Into<String>) -> Answer {
    Answer { status, text: text.into(), restart: None }
}

impl OtaService {
    pub fn new(device: Arc<dyn OtaDevice>, leases: &'static dyn LeaseGate) -> Self {
        Self { device, leases, last_error: Mutex::default() }
    }

    /// Serves sessions one after another until accepting fails.
    pub fn serve(&self, listener: &TcpListener) -> io::Error {
        loop {
            match listener.accept() {
                Ok((stream, peer)) => {
                    if let Err(e) = self.session(stream) { eprintln!("[ota-net] session from {peer}: {e}"); }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return e,
            }
        }
    }

    /// One client's session, to its end.
    pub fn session(&self, mut stream: TcpStream) -> Result<(), String> {
        let failed = |e: io::Error| e.to_string();
        stream.set_read_timeout(Some(IDLE)).map_err(failed)?;
        stream.set_write_timeout(Some(IDLE)).map_err(failed)?;
        let _ = stream.set_nodelay(true);
        let (Some(key), Some(nonce)) = (self.device.key(), self.device.nonce()) else {
            Hello { nonce: [0; 32], keyed: false }.write(&mut stream).map_err(failed)?;
            return Err("no OTA key or no entropy here: every command refused".into());
        };
        Hello { nonce, keyed: true }.write(&mut stream).map_err(failed)?;
        let mut next = 1;
        let mut buf = Vec::new();
        loop {
            let request = match Frame::read_sealed(&mut stream, &key, &nonce) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(WireError::BadMac) => {
                    let probe = Frame::request(Verb::Status, 0, 0, "");
                    let _ = Frame::answer(&probe, Status::BadMac, "not sealed with this device's OTA key in this session")
                        .write_sealed(&mut stream, &key, &nonce);
                    return Err("an unauthenticated frame: session closed".into());
                }
                Err(e) => return Err(e.to_string()),
            };
            if request.response || request.seq != next {
                let _ = Frame::answer(&request, Status::BadRequest, "out of sequence").write_sealed(&mut stream, &key, &nonce);
                return Err(format!("frame {} out of sequence (expected {next}): session closed", request.seq));
            }
            next += 1;
            let done = match request.verb {
                Verb::Status => answer(Status::Ok, self.status_json(wire::TEXT_MAX)),
                Verb::Stage => self.stage(&mut stream, &key, &nonce, &request, &mut buf)?,
                Verb::Apply => self.apply(&request),
                Verb::Discard => self.discard(),
            };
            Frame::answer(&request, done.status, &done.text).write_sealed(&mut stream, &key, &nonce).map_err(failed)?;
            if let Some((kernel, trial_s)) = done.restart {
                let _ = stream.shutdown(Shutdown::Both);
                return match self.device.restart(kernel, trial_s) {
                    // The next boot commits the record. Until the machine goes down, the closed
                    // lease gate refuses every lease, stage, apply and discard.
                    Ok(()) => {
                        self.last_error.lock().unwrap().clear();
                        Ok(())
                    }
                    // Still running: the update did not go ahead, so nothing may commit it later.
                    Err(why) => {
                        let _ = self.device.delete(OTA_APPLY_KEY);
                        self.leases.reopen();
                        *self.last_error.lock().unwrap() = why.clone();
                        Err(format!("the restart into the update failed: {why}"))
                    }
                };
            }
        }
    }

    fn staged(&self) -> Result<OtaRecord, String> {
        match self.device.get(OTA_STAGED_KEY)? {
            Some(raw) => OtaRecord::parse(&raw).map_err(|e| format!("the staged record is unreadable ({e:?})")),
            None => Ok(OtaRecord::new(OverlayEdits::Refuse)),
        }
    }

    /// Writes the record of the staged items, or deletes it once none is left.
    fn record(&self, staged: &OtaRecord) -> Result<(), String> {
        if staged.items.is_empty() { self.device.delete(OTA_STAGED_KEY) } else { self.device.put(OTA_STAGED_KEY, &staged.encode()) }
    }

    /// The status as JSON of at most `max` bytes. `staged_count` counts every staged item; when
    /// listing them all would pass `max`, `staged` lists the first ones that fit and
    /// `staged_truncated` says so.
    fn status_json(&self, max: usize) -> String {
        let st = self.device.status();
        let slot = |s: Option<char>| s.map_or("null".into(), |c| json_str(&c.to_string()));
        let (staged, staged_error) = match self.staged() {
            Ok(record) => (record.items, String::new()),
            Err(e) => (Vec::new(), e),
        };
        let apply_pending = matches!(self.device.get(OTA_APPLY_KEY), Ok(Some(_)));
        let (free, total) = st.store.map_or(("null".into(), "null".into()), |(f, t)| (f.to_string(), t.to_string()));
        let last_error = self.last_error.lock().unwrap().clone();
        let mut json = format!(
            r#"{{"hub_rev":{},"deploy_rev":{},"active_slot":{},"trial_slot":{},"update":{},"watchdog":{},"leases":{},"restarting":{},"store_free":{free},"store_total":{total},"staged":["#,
            json_str(&st.hub_rev), json_str(&st.deploy_rev), slot(st.active_slot), slot(st.trial_slot), json_str(&st.update),
            st.watchdog, self.leases.active(), self.leases.restarting(),
        );
        let tail = |truncated: bool| format!(
            r#"],"staged_count":{},"staged_truncated":{truncated},"staged_error":{},"apply_pending":{apply_pending},"last_error":{}}}"#,
            staged.len(), json_str(&staged_error), json_str(&last_error),
        );
        // `false` is the longer tail.
        let room = max.saturating_sub(tail(false).len());
        let mut listed = 0;
        for i in &staged {
            let entry = format!(r#"{}{{"item":{},"len":{},"sha256":"{}"}}"#,
                if listed == 0 { "" } else { "," }, json_str(&i.item), i.len, wire::hex(&i.sha256));
            if json.len() + entry.len() > room { break; }
            json.push_str(&entry);
            listed += 1;
        }
        json.push_str(&tail(listed < staged.len()));
        json
    }

    /// `Err` ends the session: the payload's bytes no longer line up with the frames.
    fn stage(&self, stream: &mut TcpStream, key: &[u8; 32], nonce: &[u8; 32], request: &Frame, buf: &mut Vec<u8>) -> Result<Answer, String> {
        let item = request.text.as_str();
        let len = request.payload_len;
        let kernel = item == KERNEL_ITEM;
        if self.leases.restarting() { return Ok(answer(Status::Refused, "an update is being applied")); }
        if kernel && !(64..=KEXEC_MAX_BYTES as u64).contains(&len) {
            return Ok(answer(Status::TooLarge, format!("a kernel image is 64 B to {} MiB", KEXEC_MAX_BYTES >> 20)));
        }
        if !kernel && store_update::staged_target(item).is_none() {
            return Ok(answer(Status::Refused, format!("{item}: no update may write it")));
        }
        if len > u64::from(u32::MAX) { return Ok(answer(Status::TooLarge, "a store value is at most 4 GiB")); }
        let mut sink = None;
        let mut image = Vec::new();
        if kernel {
            if image.try_reserve_exact(len as usize).is_err() { return Ok(answer(Status::Failed, "no memory for the kernel image")); }
        } else {
            // A replaced item is no longer staged until its new payload is.
            let mut staged = match self.staged() { Ok(s) => s, Err(e) => return Ok(answer(Status::Failed, e)) };
            let previous = staged.items.len();
            let replacing = staged.replace_vm(item);
            if staged.items.len() != previous || staged.items.iter().any(|i| i.item == item) {
                staged.items.retain(|i| i.item != item);
                if let Err(e) = self.record(&staged) { return Ok(answer(Status::Failed, e)); }
            }
            if replacing {
                // A shorter upload need not pay for the previous attempt's
                // unused tail. Only staged guest data can be removed here.
                if let Err(e) = self.device.delete_prefix(&store_update::stage_key("disk/")) {
                    return Ok(answer(Status::Failed, e));
                }
                for name in store_update::vm::BOOT_FILES {
                    if let Err(e) = self.device.delete(&store_update::stage_key(name)) {
                        return Ok(answer(Status::Failed, e));
                    }
                }
            }
            match self.device.open(&store_update::stage_key(item), len) {
                Ok(s) => sink = Some(s),
                Err(e) => return Ok(answer(Status::Failed, e)),
            }
        }
        if buf.is_empty() {
            if buf.try_reserve_exact(CHUNK_MAX).is_err() { return Ok(answer(Status::Failed, "no memory for a payload chunk")); }
            buf.resize(CHUNK_MAX, 0);
        }
        Frame::answer(request, Status::Ready, "").write_sealed(stream, key, nonce).map_err(|e| e.to_string())?;
        let mut sha = Sha256::new();
        let mut failed = None;
        let mut left = len;
        while left > 0 {
            // Whole chunks: the store takes every chunk but the last in whole blocks.
            let n = left.min(CHUNK_MAX as u64) as usize;
            stream.read_exact(&mut buf[..n]).map_err(|e| format!("payload cut short: {e}"))?;
            sha.update(&buf[..n]);
            if failed.is_none() {
                match &mut sink {
                    Some(s) => {
                        if let Err(e) = s.write(&buf[..n]) { failed = Some(e); }
                    }
                    None => image.extend_from_slice(&buf[..n]),
                }
            }
            left -= n as u64;
        }
        let sha256 = sha.finalize();
        if sha256 != request.payload_sha256 {
            return Ok(answer(Status::BadDigest, format!("{item}: SHA-256 {} is not the one asked for", wire::hex(&sha256))));
        }
        if let Some(e) = failed { return Ok(answer(Status::Failed, e)); }
        let Some(sink) = sink else {
            return Ok(match self.device.stage_kernel(&image, &sha256) {
                Ok(slot) => answer(Status::Ok, format!("kernel staged in slot {slot}: {len} bytes")),
                Err(e) => answer(Status::Failed, e),
            });
        };
        if let Err(e) = sink.keep() { return Ok(answer(Status::Failed, e)); }
        let recorded = self.staged().and_then(|mut staged| {
            staged.upsert(OtaItem { item: item.into(), len, sha256 });
            self.record(&staged)
        });
        Ok(match recorded {
            Ok(()) => answer(Status::Ok, format!("staged {item}: {len} bytes")),
            Err(e) => answer(Status::Failed, e),
        })
    }

    fn apply(&self, request: &Frame) -> Answer {
        let overlay = match request.flags & (FLAG_KEEP_OVERLAY | FLAG_DISCARD_OVERLAY) {
            0 => OverlayEdits::Refuse,
            FLAG_KEEP_OVERLAY => OverlayEdits::Keep,
            FLAG_DISCARD_OVERLAY => OverlayEdits::Discard,
            _ => return answer(Status::BadRequest, "keep or discard the overlay edits, not both"),
        };
        if request.flags & !(FLAG_FORCE | FLAG_KEEP_OVERLAY | FLAG_DISCARD_OVERLAY) != 0 {
            return answer(Status::BadRequest, "unknown apply flags");
        }
        let (mut drain_s, mut trial_s) = (0u64, TRIAL_DEFAULT_S);
        for word in request.text.split_whitespace() {
            let parsed = match word.split_once('=') {
                Some(("drain", v)) => v.parse().map(|v| drain_s = v).is_ok(),
                Some(("trial", v)) => v.parse().map(|v| trial_s = v).is_ok_and(|()| trial_s > 0),
                _ => false,
            };
            if !parsed { return answer(Status::BadRequest, format!("apply takes drain=<s> and trial=<s>, not {word:?}")); }
        }
        let staged = match self.staged() { Ok(s) => s, Err(e) => return answer(Status::Failed, e) };
        let status = self.device.status();
        let kernel = kernel_staged(&status);
        if staged.items.is_empty() && !kernel { return answer(Status::Refused, "nothing is staged"); }
        // The commit at boot refuses a base pack without its HEAD: refuse it here, while it can be fixed.
        let has = |name: &str| staged.items.iter().any(|i| i.item == name);
        match staged.check_vm() {
            Err(_) => return answer(Status::Refused, "incomplete VM image, stage the entire verified bundle"),
            Ok(false) if staged.has_vm_boot_files() => match self.device.has_build_disks() {
                Ok(true) => return answer(Status::Refused, "installed VM boot files require a complete bundle"),
                Err(e) => return answer(Status::Failed, e),
                Ok(false) => {}
            },
            Ok(true) => {
                let Some((free, total)) = status.store else { return answer(Status::Failed, "VM store space unavailable"); };
                let Ok(needed) = staged.activation_bytes(total) else { return answer(Status::Refused, "invalid staged VM size"); };
                if free < needed {
                    return answer(Status::Refused, format!("VM activation needs at least {needed} free bytes and a contiguous run per disk, {free} bytes free"));
                }
            }
            Ok(false) => {}
        }
        if has("pack/base") && !has("git/HEAD") {
            return answer(Status::Refused, "pack/base needs the git/HEAD of its release staged beside it");
        }
        if self.leases.restarting() { return answer(Status::Refused, "an update is being applied"); }
        let mut running = self.leases.close();
        let until = Instant::now() + Duration::from_secs(drain_s).min(DRAIN_MAX);
        while running > 0 && Instant::now() < until {
            std::thread::sleep(DRAIN_LOOK);
            running = self.leases.active();
        }
        if running > 0 && request.flags & FLAG_FORCE == 0 {
            self.leases.reopen();
            return answer(Status::Busy, format!("{running} lease(s) still running: try again later, or force"));
        }
        if !staged.items.is_empty() {
            let record = OtaRecord { overlay, ..staged };
            if let Err(e) = self.device.put(OTA_APPLY_KEY, &record.encode()) {
                self.leases.reopen();
                return answer(Status::Failed, e);
            }
        }
        let how = if kernel { "a trial kexec into the staged kernel" } else { "a reboot" };
        let ended = if running > 0 { format!(", ending {running} lease(s)") } else { String::new() };
        Answer { status: Status::Ok, text: format!("applying by {how}{ended}; the staged store items commit before the image starts"), restart: Some((kernel, trial_s)) }
    }

    fn discard(&self) -> Answer {
        if self.leases.restarting() { return answer(Status::Refused, "an update is being applied"); }
        match self.device.delete_prefix(OTA_ROOT) {
            Ok(()) => answer(Status::Ok, "the staged store items are gone (a staged kernel stays until the next stage or update)"),
            Err(e) => answer(Status::Failed, e),
        }
    }
}

#[cfg(not(test))]
pub use resident::start;

#[cfg(not(test))]
mod resident {
    use super::{DeviceStatus, ItemSink, OtaDevice, OtaService};
    use crate::{std_shim, KernelPalTable};
    use makepad_os_core::abi::{
        SelfUpdateStatus, REBOOT_NORMAL, SELF_UPDATE_STATE_COMMITTED, SELF_UPDATE_STATE_IDLE, SELF_UPDATE_STATE_ROLLED_BACK,
        SELF_UPDATE_STATE_STAGING, SELF_UPDATE_STATE_TRIAL_ARMED,
    };
    use makepad_os_core::store_update::OTA_RECORD_MAX;
    use std::sync::Arc;

    const KEY_PATHS: [&[u8]; 2] = [b"/etc/ota.key", b"/secrets/ota.key"];
    const ENOENT: i64 = 2;

    struct PalDevice {
        pal: &'static KernelPalTable,
    }

    struct PalSink {
        pal: &'static KernelPalTable,
        handle: Option<u64>,
    }

    impl ItemSink for PalSink {
        fn write(&mut self, chunk: &[u8]) -> Result<(), String> {
            let handle = self.handle.ok_or("the store closed the stream")?;
            match (self.pal.store_stage_write)(handle, chunk.as_ptr(), chunk.len()) {
                0 => Ok(()),
                rc => {
                    // A failed write closes the stream.
                    self.handle = None;
                    Err(format!("the store refused a chunk (errno {})", -rc))
                }
            }
        }

        fn keep(mut self: Box<Self>) -> Result<(), String> {
            let handle = self.handle.take().ok_or("the store closed the stream")?;
            match (self.pal.store_stage_close)(handle, 1, std::ptr::null_mut()) {
                0 => Ok(()),
                rc => Err(format!("the store refused the value (errno {})", -rc)),
            }
        }
    }

    impl Drop for PalSink {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() { (self.pal.store_stage_close)(handle, 0, std::ptr::null_mut()); }
        }
    }

    fn checked(rc: i64, what: &str) -> Result<(), String> {
        if rc < 0 { Err(format!("{what} (errno {})", -rc)) } else { Ok(()) }
    }

    impl OtaDevice for PalDevice {
        fn has_build_disks(&self) -> Result<bool, String> {
            for id in makepad_os_core::store_update::vm::DISKS {
                let (mut lba, mut blocks, mut len) = (0, 0, 0);
                match (self.pal.store_find_extent)(id, &mut lba, &mut blocks, &mut len) {
                    0 => return Ok(true),
                    rc if i64::from(rc) == -ENOENT => {}
                    rc => return Err(format!("cannot inspect VM disk (errno {})", -rc)),
                }
            }
            Ok(false)
        }

        fn key(&self) -> Option<[u8; 32]> {
            KEY_PATHS.iter().find_map(|path| {
                let raw = self.get(path).ok()??;
                makepad_os_core::arm64::parse_ota_key(std::str::from_utf8(&raw).ok()?.trim())
            })
        }

        fn nonce(&self) -> Option<[u8; 32]> {
            let mut nonce = [0; 32];
            ((self.pal.getrandom)(nonce.as_mut_ptr(), nonce.len()) == nonce.len()).then_some(nonce)
        }

        fn status(&self) -> DeviceStatus {
            let mut st = SelfUpdateStatus::default();
            let rc = (self.pal.kernel_self_update_status)(&mut st);
            let slot = |s: u8| match s { 0 => Some('A'), 1 => Some('B'), _ => None };
            let update = match (rc, st.state) {
                (0, SELF_UPDATE_STATE_IDLE) => "idle".into(),
                (0, SELF_UPDATE_STATE_STAGING) => "staging".into(),
                (0, SELF_UPDATE_STATE_TRIAL_ARMED) => "trial".into(),
                (0, SELF_UPDATE_STATE_COMMITTED) => "committed".into(),
                (0, SELF_UPDATE_STATE_ROLLED_BACK) => "rolled-back".into(),
                (0, state) => format!("journal state {state}"),
                (rc, _) => format!("journal unreadable (errno {})", -rc),
            };
            DeviceStatus {
                hub_rev: env!("MAKEPAD_OS_GIT_REV").into(),
                deploy_rev: super::super::mounted_deploy_key(),
                active_slot: if rc == 0 { slot(st.active_slot) } else { None },
                trial_slot: if rc == 0 { slot(st.trial_slot) } else { None },
                update,
                watchdog: rc == 0 && st.watchdog_active != 0,
                store: std_shim::store_free_bytes(),
            }
        }

        fn stage_kernel(&self, image: &[u8], sha256: &[u8; 32]) -> Result<char, String> {
            match (self.pal.kernel_self_update_stage)(image.as_ptr(), image.len(), sha256.as_ptr(), std::ptr::null()) {
                0 => Ok('A'),
                1 => Ok('B'),
                rc => Err(format!("the kernel refused the image (errno {})", -rc)),
            }
        }

        fn open(&self, key: &[u8], len: u64) -> Result<Box<dyn ItemSink + '_>, String> {
            // The stream creates its key: a value an earlier upload left there goes first.
            self.delete(key)?;
            let mut handle = 0;
            checked(i64::from((self.pal.store_stage_open)(key.as_ptr(), key.len(), len, &mut handle)), "the store cannot take the value")?;
            Ok(Box::new(PalSink { pal: self.pal, handle: Some(handle) }))
        }

        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
            let mut out = vec![0; 4096];
            loop {
                let n = (self.pal.store_get)(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len());
                if n == -ENOENT { return Ok(None); }
                checked(n, "the store cannot read the record")?;
                let n = n as usize;
                if n <= out.len() {
                    out.truncate(n);
                    return Ok(Some(out));
                }
                if n > OTA_RECORD_MAX { return Err("the record is too large".into()); }
                out.resize(n, 0);
            }
        }

        fn put(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
            checked(i64::from((self.pal.store_put)(key.as_ptr(), key.len(), value.as_ptr(), value.len())), "the store refused the record")
        }

        fn delete(&self, key: &[u8]) -> Result<(), String> {
            match i64::from((self.pal.store_delete)(key.as_ptr(), key.len())) {
                rc if rc == -ENOENT => Ok(()),
                rc => checked(rc, "the store cannot delete the value"),
            }
        }

        fn delete_prefix(&self, prefix: &[u8]) -> Result<(), String> {
            checked((self.pal.store_delete_prefix)(prefix.as_ptr(), prefix.len()), "the store cannot drop the staged values")
        }

        /// Zero is a restart under way: Apple Silicon queues its reboot on the service core,
        /// which flushes the store first. Every other board resets inside the call, and a
        /// return there is a refusal with a negative errno.
        fn restart(&self, kernel: bool, trial_s: u32) -> Result<(), String> {
            let rc = if kernel {
                (self.pal.kernel_self_update_kexec)(trial_s.saturating_mul(1000))
            } else {
                (self.pal.reboot_mode)(REBOOT_NORMAL)
            };
            match rc {
                0 => Ok(()),
                rc => Err(format!("{} returned (errno {})", if kernel { "the trial kexec" } else { "the reboot" }, -rc)),
            }
        }
    }

    /// Serves OTA sessions on a thread of its own when the image holds an OTA key; an image
    /// without one opens no port.
    pub fn start(pal: &'static KernelPalTable) {
        let device = Arc::new(PalDevice { pal });
        if device.key().is_none() { return; }
        let spawned = std::thread::Builder::new().name("ota-net".into()).spawn(move || {
            let port = super::wire::OTA_TCP_PORT;
            let listener = match crate::host_net::start(pal) {
                Ok(true) => std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).map_err(|e| format!("TCP {port}: {e}")),
                Ok(false) => Err("no network".into()),
                Err(e) => Err(e),
            };
            let listener = match listener {
                Ok(listener) => listener,
                Err(e) => {
                    println!("[ota-net] Ethernet OTA off: {e}");
                    return;
                }
            };
            println!("[ota-net] authenticated OTA on TCP {port}");
            let service = OtaService::new(device, super::super::resident::lease_gate());
            let e = service.serve(&listener);
            println!("[ota-net] stopped: {e}");
        });
        if let Err(e) = spawned { println!("[ota-net] cannot start: {e}"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU8, Ordering};

    const KEY: [u8; 32] = [0x5a; 32];

    #[derive(Default)]
    struct Mock {
        key: Option<[u8; 32]>,
        /// Takes a restart and goes down later, as Apple Silicon does; else refuses it.
        accepts_restart: bool,
        kv: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        kernel: Mutex<Option<[u8; 32]>>,
        chunks: Mutex<Vec<usize>>,
        /// (kernel, trial_s, the apply record at the restart)
        restarts: Mutex<Vec<(bool, u32, Option<Vec<u8>>)>>,
        sessions: AtomicU8,
        installed: bool,
        free: Option<u64>,
    }

    struct MockSink<'a> {
        mock: &'a Mock,
        key: Vec<u8>,
        data: Vec<u8>,
    }

    impl ItemSink for MockSink<'_> {
        fn write(&mut self, chunk: &[u8]) -> Result<(), String> {
            self.mock.chunks.lock().unwrap().push(chunk.len());
            self.data.extend_from_slice(chunk);
            Ok(())
        }

        fn keep(self: Box<Self>) -> Result<(), String> {
            self.mock.kv.lock().unwrap().insert(self.key, self.data);
            Ok(())
        }
    }

    impl OtaDevice for Mock {
        fn has_build_disks(&self) -> Result<bool, String> { Ok(self.installed) }
        fn key(&self) -> Option<[u8; 32]> { self.key }
        fn nonce(&self) -> Option<[u8; 32]> { Some([self.sessions.fetch_add(1, Ordering::Relaxed); 32]) }
        fn status(&self) -> DeviceStatus {
            let staged = self.kernel.lock().unwrap().is_some();
            DeviceStatus {
                hub_rev: "a".repeat(40), deploy_rev: "b".repeat(40), active_slot: Some('A'), trial_slot: staged.then_some('B'),
                update: if staged { "staging" } else { "idle" }.into(), watchdog: false, store: Some((self.free.unwrap_or(1 << 30), 4 << 30)),
            }
        }
        fn stage_kernel(&self, image: &[u8], sha256: &[u8; 32]) -> Result<char, String> {
            assert_eq!(Sha256::digest(image), *sha256);
            *self.kernel.lock().unwrap() = Some(*sha256);
            Ok('B')
        }
        fn open(&self, key: &[u8], _len: u64) -> Result<Box<dyn ItemSink + '_>, String> {
            self.kv.lock().unwrap().remove(key);
            Ok(Box::new(MockSink { mock: self, key: key.into(), data: Vec::new() }))
        }
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> { Ok(self.kv.lock().unwrap().get(key).cloned()) }
        fn put(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
            self.kv.lock().unwrap().insert(key.into(), value.into());
            Ok(())
        }
        fn delete(&self, key: &[u8]) -> Result<(), String> {
            self.kv.lock().unwrap().remove(key);
            Ok(())
        }
        fn delete_prefix(&self, prefix: &[u8]) -> Result<(), String> {
            self.kv.lock().unwrap().retain(|k, _| !k.starts_with(prefix));
            Ok(())
        }
        fn restart(&self, kernel: bool, trial_s: u32) -> Result<(), String> {
            let record = self.kv.lock().unwrap().get(OTA_APPLY_KEY).cloned();
            self.restarts.lock().unwrap().push((kernel, trial_s, record));
            if self.accepts_restart { Ok(()) } else { Err("a test machine does not restart".into()) }
        }
    }

    /// Every device key, credential and user file an update must leave alone.
    const PRESERVED: [&[u8]; 12] = [
        b"/etc/bt/paired.bin", b"/etc/bt/bd_addr", b"/firmware/brcm/brcmbt4388c2.bin", b"/etc/fleet/id.key", b"/etc/hostname",
        b"/etc/desk-link.conf", b"/etc/ota.key", b"/etc/devhub.conf", b"/cache/devhub/lease.conf", b"/secrets/fleet/id.cred",
        b"/home/user/notes.txt", b"/cache/relax/index.bin",
    ];

    struct Rig {
        mock: Arc<Mock>,
        gate: &'static Mutex<super::super::ActiveLeases>,
        addr: SocketAddr,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl Rig {
        /// Until the device has served every session it was given, its restarts included.
        fn join(&mut self) { self.server.take().unwrap().join().unwrap(); }
    }

    fn rig(key: Option<[u8; 32]>, sessions: usize) -> Rig {
        rig_on(Mock { key, ..Default::default() }, sessions)
    }

    fn rig_on(mock: Mock, sessions: usize) -> Rig {
        let mock = Arc::new(mock);
        for key in PRESERVED { mock.kv.lock().unwrap().insert(key.into(), [&b"kept "[..], key].concat()); }
        let gate = Box::leak(Box::new(Mutex::new(super::super::ActiveLeases::default())));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let service = OtaService::new(mock.clone(), gate);
        let server = std::thread::spawn(move || {
            for _ in 0..sessions {
                let (stream, _) = listener.accept().unwrap();
                let _ = service.session(stream);
            }
        });
        Rig { mock, gate, addr, server: Some(server) }
    }

    struct Client {
        stream: TcpStream,
        key: [u8; 32],
        nonce: [u8; 32],
        seq: u64,
    }

    impl Client {
        fn connect(rig: &Rig, key: [u8; 32]) -> Self {
            let mut stream = TcpStream::connect(rig.addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let hello = Hello::read(&mut stream).unwrap();
            assert!(hello.keyed);
            Self { stream, key, nonce: hello.nonce, seq: 0 }
        }

        fn send(&mut self, frame: &Frame) { frame.write_sealed(&mut self.stream, &self.key, &self.nonce).unwrap(); }

        fn reply(&mut self) -> Result<Frame, WireError> {
            Frame::read_sealed(&mut self.stream, &self.key, &self.nonce).map(|f| f.expect("an answer"))
        }

        fn call(&mut self, verb: Verb, flags: u8, text: &str) -> Frame {
            self.seq += 1;
            self.send(&Frame::request(verb, self.seq, flags, text));
            self.reply().unwrap()
        }

        fn stage(&mut self, item: &str, payload: &[u8], sha256: [u8; 32]) -> Frame {
            self.seq += 1;
            self.send(&Frame::request(Verb::Stage, self.seq, 0, item).with_payload(payload.len() as u64, sha256));
            let ready = self.reply().unwrap();
            if ready.status != Status::Ready { return ready; }
            std::io::Write::write_all(&mut self.stream, payload).unwrap();
            self.reply().unwrap()
        }
    }

    fn assert_preserved(mock: &Mock) {
        let kv = mock.kv.lock().unwrap();
        for key in PRESERVED { assert_eq!(kv.get(key).map(Vec::as_slice), Some(&[&b"kept "[..], key].concat()[..])); }
        for key in kv.keys() { assert!(PRESERVED.contains(&key.as_slice()) || key.starts_with(OTA_ROOT), "{:?}", String::from_utf8_lossy(key)); }
    }

    #[test]
    fn refuses_keyless_devices_wrong_keys_and_replayed_frames() {
        let keyless = rig(None, 1);
        let mut stream = TcpStream::connect(keyless.addr).unwrap();
        assert!(!Hello::read(&mut stream).unwrap().keyed);
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0, "the session ends at its hello");

        let mut rig = rig(Some(KEY), 3);
        let mut forger = Client::connect(&rig, [0x5b; 32]);
        forger.seq = 1;
        forger.send(&Frame::request(Verb::Discard, 1, 0, ""));
        assert!(matches!(forger.reply(), Err(WireError::BadMac)), "sealed under the device key, which the forger lacks");
        assert_eq!(forger.stream.read(&mut [0; 1]).unwrap(), 0, "and the session ends");

        let mut owner = Client::connect(&rig, KEY);
        let request = Frame::request(Verb::Discard, 1, 0, "");
        let mut recorded = Vec::new();
        request.write_sealed(&mut recorded, &owner.key, &owner.nonce).unwrap();
        std::io::Write::write_all(&mut owner.stream, &recorded).unwrap();
        assert_eq!(owner.reply().unwrap().status, Status::Ok);
        std::io::Write::write_all(&mut owner.stream, &recorded).unwrap();
        assert_eq!(owner.reply().unwrap().status, Status::BadRequest, "a replay within its session");

        let mut later = Client::connect(&rig, KEY);
        std::io::Write::write_all(&mut later.stream, &recorded).unwrap();
        assert_eq!(later.reply().unwrap().status, Status::BadMac, "a replay into another session");
        rig.join();
        assert_preserved(&rig.mock);
        assert!(rig.mock.restarts.lock().unwrap().is_empty());
    }

    #[test]
    fn an_interrupted_guest_upload_cannot_drain_a_lease_or_mix_boot_sets() {
        let mut rig = rig(Some(KEY), 1);
        let mut c = Client::connect(&rig, KEY);
        let root = "disk/MKPVMRT1/0000000000000000";
        let target = "disk/MKPVMTG1/0000000000000000";
        let part = [5; 4096];
        let sha = Sha256::digest(&part);
        for item in ["git/HEAD", root, "vm/initrd", target, "vm/Image-arm64"] {
            assert_eq!(c.stage(item, &part, sha).status, Status::Ok);
        }
        assert!(rig.gate.lock().unwrap().start("busy", || {}));
        let answer = c.call(Verb::Apply, 0, "drain=0");
        assert_eq!(answer.status, Status::Refused);
        assert!(answer.text.contains("incomplete VM image"));
        assert!(!rig.gate.lock().unwrap().restarting);
        assert!(rig.mock.restarts.lock().unwrap().is_empty());
        // A shorter replacement drops the previous guest's initrd and
        // target, even when the kernel is unchanged.
        assert_eq!(c.stage(root, &part, sha).status, Status::Ok);
        for name in ["vm/initrd", target, "vm/Image-arm64"] {
            assert!(rig.mock.get(&store_update::stage_key(name)).unwrap().is_none());
        }
        let staged = || OtaRecord::parse(&rig.mock.kv.lock().unwrap()[OTA_STAGED_KEY]).unwrap();
        assert_eq!(staged().items.iter().map(|i| i.item.as_str()).collect::<Vec<_>>(), ["git/HEAD", root]);
        for item in [target, "vm/Image-arm64"] {
            assert_eq!(c.stage(item, &part, sha).status, Status::Ok);
        }
        let receipt = staged().vm_manifest().unwrap();
        assert_eq!(c.stage(store_update::vm::MANIFEST, &receipt, Sha256::digest(&receipt)).status, Status::Ok);
        assert_eq!(staged().check_vm(), Ok(true));
        assert_eq!(c.call(Verb::Apply, 0, "drain=0").status, Status::Busy);
        drop(c);
        rig.join();
        assert!(rig.mock.kv.lock().unwrap().get(OTA_APPLY_KEY).is_none());
        assert_preserved(&rig.mock);
    }

    #[test]
    fn vm_activation_checks_the_current_boot_set_and_store_space_before_drain() {
        let mock = Mock { key: Some(KEY), installed: true, free: Some(2 * 4096), ..Mock::default() };
        let mut rig = rig_on(mock, 1);
        let mut c = Client::connect(&rig, KEY);
        let part = [5; 4096];
        let sha = Sha256::digest(&part);
        assert_eq!(c.stage("vm/Image-arm64", &part, sha).status, Status::Ok);
        assert_eq!(c.call(Verb::Apply, 0, "").status, Status::Refused);
        for item in ["disk/MKPVMRT1/0000000000000000", "disk/MKPVMTG1/0000000000000000", "vm/Image-arm64"] {
            assert_eq!(c.stage(item, &part, sha).status, Status::Ok);
        }
        let staged = OtaRecord::parse(&rig.mock.kv.lock().unwrap()[OTA_STAGED_KEY]).unwrap();
        let receipt = staged.vm_manifest().unwrap();
        assert_eq!(c.stage(store_update::vm::MANIFEST, &receipt, Sha256::digest(&receipt)).status, Status::Ok);
        let answer = c.call(Verb::Apply, 0, "");
        assert_eq!(answer.status, Status::Refused);
        assert!(answer.text.contains("contiguous"));
        drop(c);
        rig.join();
        assert!(!rig.gate.lock().unwrap().restarting);
        assert!(rig.mock.restarts.lock().unwrap().is_empty());
        assert_preserved(&rig.mock);
    }

    #[test]
    fn streams_stages_and_applies_only_once_the_leases_drain() {
        let mut rig = rig(Some(KEY), 1);
        let mut c = Client::connect(&rig, KEY);
        let jit: Vec<u8> = (0..2 * CHUNK_MAX + 4097).map(|i| (i * 7) as u8).collect();
        let reply = c.stage("sys/makepad-jit.elf", &jit, Sha256::digest(&jit));
        assert_eq!((reply.status, reply.text.as_str()), (Status::Ok, format!("staged sys/makepad-jit.elf: {} bytes", jit.len()).as_str()));
        assert_eq!(*rig.mock.chunks.lock().unwrap(), [CHUNK_MAX, CHUNK_MAX, 4097], "bounded, whole chunks");
        assert_eq!(rig.mock.kv.lock().unwrap()[&store_update::stage_key("sys/makepad-jit.elf")], jit);

        let pack = vec![3; 9000];
        let wrong = c.stage("pack/base", &pack, [0; 32]);
        assert_eq!(wrong.status, Status::BadDigest);
        assert!(!rig.mock.kv.lock().unwrap().contains_key(&store_update::stage_key("pack/base")), "nothing kept");
        assert_eq!(c.stage("pack/base", &pack, Sha256::digest(&pack)).status, Status::Ok);
        let headless = c.call(Verb::Apply, 0, "");
        assert_eq!((headless.status, headless.text.as_str()), (Status::Refused, "pack/base needs the git/HEAD of its release staged beside it"));
        let head = b"ref: refs/heads/work\n";
        assert_eq!(c.stage("git/HEAD", head, Sha256::digest(head)).status, Status::Ok);
        for item in ["etc/ota.key", "etc/devhub.conf", "cache/devhub/lease.conf", "etc/bt/paired.bin", "firmware/brcm/a.bin",
            "home/user/notes.txt", "secrets/fleet/id.cred", "boot/active_slot", "git/packs/manifest.bin", "../etc/hostname"] {
            let refused = c.stage(item, b"evil", Sha256::digest(b"evil"));
            assert_eq!(refused.status, Status::Refused, "{item}");
        }
        assert_eq!(c.stage(KERNEL_ITEM, &[1; 10], Sha256::digest(&[1; 10])).status, Status::TooLarge);
        let kernel = vec![0x14; 64 << 10];
        let staged = c.stage(KERNEL_ITEM, &kernel, Sha256::digest(&kernel));
        assert_eq!((staged.status, staged.text.as_str()), (Status::Ok, "kernel staged in slot B: 65536 bytes"));

        let status = c.call(Verb::Status, 0, "");
        assert_eq!(status.status, Status::Ok);
        for field in [r#""update":"staging""#, r#""active_slot":"A","trial_slot":"B""#, r#""leases":0,"restarting":false"#,
            r#""staged":[{"item":"sys/makepad-jit.elf","len":4198401,"sha256":""#, r#"{"item":"pack/base","len":9000,"#,
            r#""apply_pending":false"#] {
            assert!(status.text.contains(field), "{field} in {}", status.text);
        }

        assert!(rig.gate.lock().unwrap().start("busy", || {}));
        let busy = c.call(Verb::Apply, FLAG_DISCARD_OVERLAY, "drain=0");
        assert_eq!((busy.status, busy.text.as_str()), (Status::Busy, "1 lease(s) still running: try again later, or force"));
        assert!(!rig.gate.lock().unwrap().restarting, "a refused apply admits leases again");
        assert!(rig.mock.kv.lock().unwrap().get(OTA_APPLY_KEY).is_none());
        assert_eq!(c.call(Verb::Apply, FLAG_KEEP_OVERLAY | FLAG_DISCARD_OVERLAY, "").status, Status::BadRequest);
        assert_eq!(c.call(Verb::Apply, 0, "drain=soon").status, Status::BadRequest);

        let gate = rig.gate;
        let ender = std::thread::spawn(move || {
            while !gate.lock().unwrap().restarting { std::thread::sleep(Duration::from_millis(5)); }
            gate.lock().unwrap().end("busy", || {});
        });
        let applied = c.call(Verb::Apply, FLAG_DISCARD_OVERLAY, "drain=30 trial=90");
        ender.join().unwrap();
        assert_eq!(applied.status, Status::Ok, "{}", applied.text);
        assert_eq!(c.stream.read(&mut [0; 1]).unwrap(), 0, "the device restarts after its answer");
        rig.join();
        let restarts = rig.mock.restarts.lock().unwrap().clone();
        let [(true, 90, Some(record))] = restarts.as_slice() else { panic!("{restarts:?}") };
        let record = OtaRecord::parse(record).unwrap();
        assert_eq!(record.overlay, OverlayEdits::Discard);
        assert_eq!(record.items.iter().map(|i| (i.item.as_str(), i.len)).collect::<Vec<_>>(),
            [("sys/makepad-jit.elf", jit.len() as u64), ("pack/base", 9000), ("git/HEAD", head.len() as u64)]);
        // This machine refused the restart: the update is not left to commit later, and leases
        // come back.
        assert!(rig.mock.kv.lock().unwrap().get(OTA_APPLY_KEY).is_none());
        assert!(!rig.gate.lock().unwrap().restarting);
        assert_preserved(&rig.mock);
    }

    #[test]
    fn forced_apply_ends_leases_and_discard_drops_only_the_staging_area() {
        let rig = rig(Some(KEY), 2);
        let mut c = Client::connect(&rig, KEY);
        assert_eq!(c.call(Verb::Apply, 0, "").status, Status::Refused, "nothing is staged");
        let vm = vec![9; 5000];
        assert_eq!(c.stage("vm/linux-arm64.img", &vm, Sha256::digest(&vm)).status, Status::Ok);
        assert_eq!(c.stage("cache/code/selector.bin", b"sel", Sha256::digest(b"sel")).status, Status::Ok);
        assert_eq!(c.call(Verb::Discard, 0, "").status, Status::Ok);
        assert!(rig.mock.kv.lock().unwrap().keys().all(|k| !k.starts_with(OTA_ROOT)));
        assert_eq!(c.stage("vm/linux-arm64.img", &vm, Sha256::digest(&vm)).status, Status::Ok);
        assert!(rig.gate.lock().unwrap().start("busy", || {}));
        let forced = c.call(Verb::Apply, FLAG_FORCE, "");
        assert_eq!((forced.status, forced.text.as_str()),
            (Status::Ok, "applying by a reboot, ending 1 lease(s); the staged store items commit before the image starts"));
        // One session at a time: this one starts once the restart above has returned.
        let mut later = Client::connect(&rig, KEY);
        let status = later.call(Verb::Status, 0, "");
        let restarts = rig.mock.restarts.lock().unwrap().clone();
        assert!(matches!(restarts.as_slice(), [(false, TRIAL_DEFAULT_S, Some(_))]), "{restarts:?}");
        assert!(status.text.contains(r#""last_error":"a test machine does not restart""#), "{}", status.text);
        assert!(status.text.contains(r#""apply_pending":false"#), "{}", status.text);
        assert_preserved(&rig.mock);
    }

    #[test]
    fn an_accepted_restart_keeps_the_record_for_the_next_boot_and_admits_nothing_meanwhile() {
        let mut rig = rig_on(Mock { key: Some(KEY), accepts_restart: true, ..Default::default() }, 2);
        let mut c = Client::connect(&rig, KEY);
        let pack = vec![7; 5000];
        assert_eq!(c.stage("cache/code/packs/a.pack", &pack, Sha256::digest(&pack)).status, Status::Ok);
        let applied = c.call(Verb::Apply, 0, "");
        assert_eq!(applied.status, Status::Ok, "{}", applied.text);
        assert_eq!(c.stream.read(&mut [0; 1]).unwrap(), 0, "the device restarts after its answer");
        // A client that reaches the machine before it goes down.
        let mut late = Client::connect(&rig, KEY);
        let status = late.call(Verb::Status, 0, "");
        for field in [r#""restarting":true"#, r#""apply_pending":true"#, r#""last_error":"""#] {
            assert!(status.text.contains(field), "{field} in {}", status.text);
        }
        let refused = late.stage("cache/code/packs/b.pack", b"b", Sha256::digest(b"b"));
        assert_eq!((refused.status, refused.text.as_str()), (Status::Refused, "an update is being applied"));
        for verb in [Verb::Apply, Verb::Discard] {
            let refused = late.call(verb, FLAG_FORCE, "");
            assert_eq!((refused.status, refused.text.as_str()), (Status::Refused, "an update is being applied"), "{verb:?}");
        }
        drop(late);
        rig.join();
        let restarts = rig.mock.restarts.lock().unwrap().clone();
        assert!(matches!(restarts.as_slice(), [(false, TRIAL_DEFAULT_S, Some(_))]), "{restarts:?}");
        let kv = rig.mock.kv.lock().unwrap().clone();
        let record = OtaRecord::parse(kv.get(OTA_APPLY_KEY).expect("the record waits for the next boot")).unwrap();
        assert_eq!(record.items.iter().map(|i| (i.item.as_str(), i.len)).collect::<Vec<_>>(), [("cache/code/packs/a.pack", 5000)]);
        assert_eq!(kv[&store_update::stage_key("cache/code/packs/a.pack")], pack);
        assert!(!kv.contains_key(&store_update::stage_key("cache/code/packs/b.pack")));
        assert!(rig.gate.lock().unwrap().restarting, "no lease starts before the machine goes down");
        assert_preserved(&rig.mock);
    }

    #[test]
    fn status_lists_a_whole_pool_and_never_outgrows_a_frame() {
        let mut rig = rig(Some(KEY), 1);
        let seal = "ab".repeat(32);
        let mut record = OtaRecord::new(OverlayEdits::Refuse);
        record.items = (0..1500u64).map(|n| OtaItem { item: format!("cache/codedb/{seal}/{n:05}.meta"), len: n, sha256: [n as u8; 32] }).collect();
        rig.mock.kv.lock().unwrap().insert(OTA_STAGED_KEY.to_vec(), record.encode());
        let mut c = Client::connect(&rig, KEY);
        let status = c.call(Verb::Status, 0, "");
        assert_eq!(status.status, Status::Ok);
        assert!(status.text.len() > 64 << 10, "{} bytes", status.text.len());
        assert_eq!(status.text.matches(r#"{"item":"#).count(), 1500);
        assert!(status.text.contains(r#""staged_count":1500,"staged_truncated":false,"staged_error":"""#), "{}", &status.text[status.text.len() - 200..]);
        drop(c);
        rig.join();
        // A listing longer than the frame lists the first items that fit, and says so.
        let service = OtaService::new(rig.mock.clone(), rig.gate);
        for max in [64 << 10, 4096, 600] {
            let json = service.status_json(max);
            assert!(json.len() <= max, "{} > {max}", json.len());
            let listed = json.matches(r#"{"item":"#).count();
            assert!(listed < 1500 && (max < 4096 || listed > 0), "{listed} listed in {max}");
            assert!(json.contains(&format!(r#""staged":[{}"#, if listed == 0 { "]" } else { r#"{"item":"cache/codedb/"# })), "{json}");
            assert!(json.ends_with(r#""staged_count":1500,"staged_truncated":true,"staged_error":"","apply_pending":false,"last_error":""}"#), "{json}");
        }
    }
}
