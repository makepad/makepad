//! The resident's authenticated Ethernet OTA service: TCP [`wire::OTA_TCP_PORT`] on the image's
//! own address, beside the kernel's UDP rescue responder on port 9000, which it leaves alone.
//! It starts once the image holds an OTA key (`/etc/ota.key`, else `/secrets/ota.key`: six
//! words or 64 hex digits) and reads the key again for every session: without one it refuses
//! the session outright, and with one every frame is sealed under it ([`wire`]). An on-device
//! app shows and replaces the key (`ota_key_host`); no session can.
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
//!   An update that would start a resident on a kernel of another PAL version is refused.
//! - `discard`: drops what is staged in the store, and with it the kernel staged here: its slot
//!   keeps the image, but no later apply starts it.
//!
//! One session at a time: a second client waits for the first. Only a client that has proven it
//! holds the key counts. Until its first sealed frame a connection has [`PRE_AUTH`] in all, and
//! up to [`GREETERS`] of them are heard side by side, so none can hold the service up.

#[path = "../../tools/apple_img/src/ota_wire.rs"]
pub mod wire;

use makepad_os_core::abi::{
    SelfUpdateStatus, SELF_UPDATE_STATE_COMMITTED, SELF_UPDATE_STATE_IDLE, SELF_UPDATE_STATE_ROLLED_BACK, SELF_UPDATE_STATE_STAGING,
    SELF_UPDATE_STATE_TRIAL_ARMED,
};
use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;
use makepad_os_core::arm64::image_pal;
use makepad_os_core::ota::Sha256;
use makepad_os_core::resident_pal::resident_pal;
use makepad_os_core::store_update::{self, OtaItem, OtaRecord, OverlayEdits, OTA_APPLY_KEY, OTA_RESULT_KEY, OTA_ROOT, OTA_STAGED_KEY, RESIDENT_ITEM, RUNNING_KERNEL_KEY};
use relax_compiler::inspect::json_str;
use std::io::{self, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wire::{Frame, Hello, Status, Verb, WireError, CHUNK_MAX, FLAG_DISCARD_OVERLAY, FLAG_FORCE, FLAG_KEEP_OVERLAY, KERNEL_ITEM};

/// How long a session may sit between frames, and a payload between reads.
const IDLE: Duration = Duration::from_secs(60);
/// How long a connection has to authenticate, however it spreads its bytes.
const PRE_AUTH: Duration = Duration::from_secs(10);
/// The connections heard at a time.
const GREETERS: usize = 4;
/// The pause after a failed accept or start, doubled up to the second.
const RETRY: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(30));
/// The longest an apply waits for running leases.
const DRAIN_MAX: Duration = Duration::from_secs(600);
const DRAIN_LOOK: Duration = Duration::from_millis(100);
/// The trial's budget to boot, start the image, pass its health gate and commit, unless the
/// apply names another.
const TRIAL_DEFAULT_S: u32 = 60;

/// The [`StagedKernel`] this service staged. It lies in the staging area, so a discard drops it.
const KERNEL_KEY: &[u8] = b"/cache/ota/kernel";

/// The kernel image an apply may start. The journal alone cannot tell it from one that was
/// staged and discarded since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StagedKernel {
    sha256: [u8; 32],
    /// `None` for an image from before its header named it.
    pal: Option<u32>,
}

impl StagedKernel {
    fn encode(&self) -> [u8; 36] {
        let mut out = [0; 36];
        out[..32].copy_from_slice(&self.sha256);
        out[32..].copy_from_slice(&self.pal.unwrap_or(0).to_le_bytes());
        out
    }

    fn decode(raw: &[u8]) -> Option<Self> {
        let raw: &[u8; 36] = raw.try_into().ok()?;
        let pal = u32::from_le_bytes(raw[32..].try_into().unwrap());
        Some(Self { sha256: raw[..32].try_into().unwrap(), pal: (pal != 0).then_some(pal) })
    }
}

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
    /// The A/B journal: `idle`, `staging`, `trial`, `committed`, `rolled-back`, why it is
    /// unreadable, or `no update authority` on a board that keeps none.
    pub update: String,
    /// SHA-256 of the image the journal has pending; zero when it has none.
    pub staged_digest: [u8; 32],
    pub watchdog: bool,
    /// Free and total store bytes.
    pub store: Option<(u64, u64)>,
}

/// The kernel's refusal of a journal call on a board without an update key.
const EPERM: i32 = 1;

/// The slots as `kernel_self_update_status` answered (`rc`, `st`). A board without an update
/// authority keeps no journal: its boot goes by the store's slot keys, which `get` reads.
fn slot_status(rc: i32, st: &SelfUpdateStatus, get: impl Fn(&[u8]) -> Result<Option<Vec<u8>>, String>) -> DeviceStatus {
    if rc == -EPERM {
        let mut update = String::from("no update authority");
        let mut slot = |key: &[u8]| {
            let read = get(key).and_then(|raw| raw.map(|raw| {
                store_update::parse_slot_byte(&raw).map(char::from).ok_or_else(|| "it names no slot".to_string())
            }).transpose());
            read.unwrap_or_else(|e| {
                update += &format!("; {} is unreadable: {e}", String::from_utf8_lossy(key));
                None
            })
        };
        let (active_slot, trial_slot) = (slot(store_update::AB_ACTIVE_KEY), slot(store_update::AB_PENDING_KEY));
        return DeviceStatus { active_slot, trial_slot, update, ..Default::default() };
    }
    if rc != 0 { return DeviceStatus { update: format!("journal unreadable (errno {})", -rc), ..Default::default() }; }
    let slot = |s: u8| match s { 0 => Some('A'), 1 => Some('B'), _ => None };
    let update = match st.state {
        SELF_UPDATE_STATE_IDLE => "idle".into(),
        SELF_UPDATE_STATE_STAGING => "staging".into(),
        SELF_UPDATE_STATE_TRIAL_ARMED => "trial".into(),
        SELF_UPDATE_STATE_COMMITTED => "committed".into(),
        SELF_UPDATE_STATE_ROLLED_BACK => "rolled-back".into(),
        state => format!("journal state {state}"),
    };
    DeviceStatus { active_slot: slot(st.active_slot), trial_slot: slot(st.trial_slot), update, staged_digest: st.staged_digest,
        watchdog: st.watchdog_active != 0, ..Default::default() }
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
    /// The PAL version the running kernel provides, and so the one the stored resident needs.
    fn pal_version(&self) -> u32;
    fn has_build_disks(&self) -> Result<bool, String>;
    /// Writes a verified kernel image to the inactive A/B slot and returns that slot.
    fn stage_kernel(&self, image: &[u8], sha256: &[u8; 32]) -> Result<char, String>;
    /// A new value of `len` bytes at `key`, replacing any.
    fn open(&self, key: &[u8], len: u64) -> Result<Box<dyn ItemSink + '_>, String>;
    /// The PAL version the resident image stored at `key` needs, `None` if it names none.
    fn resident_pal(&self, key: &[u8]) -> Result<Option<u32>, String>;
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

pub struct OtaService {
    device: Arc<dyn OtaDevice>,
    leases: &'static dyn LeaseGate,
    /// Why the last apply did not restart.
    last_error: Mutex<String>,
    /// Held by the one session that may act.
    turn: Mutex<()>,
    pre_auth: Duration,
}

/// A session that panicked leaves nothing half done under these locks.
fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> { lock.lock().unwrap_or_else(|e| e.into_inner()) }

/// Reads until `until`, whatever the pace of the bytes.
struct Before<'s> {
    stream: &'s mut TcpStream,
    until: Instant,
}

impl Read for Before<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err(io::ErrorKind::TimedOut.into()); }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

/// Doubles `pause` within [`RETRY`] and waits for it.
fn back_off(pause: &mut Duration) {
    std::thread::sleep(*pause);
    *pause = (*pause * 2).min(RETRY.1);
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
        Self { device, leases, last_error: Mutex::default(), turn: Mutex::default(), pre_auth: PRE_AUTH }
    }

    /// Serves sessions for as long as the machine runs.
    pub fn serve(&self, listener: &TcpListener) {
        std::thread::scope(|greeters| {
            for _ in 1..GREETERS {
                if let Err(e) = std::thread::Builder::new().name("ota-net".into()).spawn_scoped(greeters, || self.greet(listener)) {
                    eprintln!("[ota-net] fewer connections at a time: {e}");
                }
            }
            self.greet(listener)
        })
    }

    fn greet(&self, listener: &TcpListener) {
        let mut pause = RETRY.0;
        loop {
            match listener.accept() {
                Ok((stream, peer)) => {
                    pause = RETRY.0;
                    match catch_unwind(AssertUnwindSafe(|| self.session(stream))) {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => eprintln!("[ota-net] session from {peer}: {e}"),
                        Err(_) => eprintln!("[ota-net] session from {peer} panicked: closed"),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    eprintln!("[ota-net] cannot accept ({e}): trying again");
                    back_off(&mut pause);
                }
            }
        }
    }

    /// One client's session, to its end.
    pub fn session(&self, mut stream: TcpStream) -> Result<(), String> {
        let failed = |e: io::Error| e.to_string();
        let until = Instant::now() + self.pre_auth;
        stream.set_write_timeout(Some(self.pre_auth)).map_err(failed)?;
        let _ = stream.set_nodelay(true);
        let (Some(key), Some(nonce)) = (self.device.key(), self.device.nonce()) else {
            Hello { nonce: [0; 32], keyed: false }.write(&mut stream).map_err(failed)?;
            return Err("no OTA key or no entropy here: every command refused".into());
        };
        Hello { nonce, keyed: true }.write(&mut stream).map_err(failed)?;
        let mut next = 1;
        let mut buf = Vec::new();
        let mut turn = None;
        loop {
            let request = match turn {
                Some(_) => Frame::read_sealed(&mut stream, &key, &nonce),
                None => Frame::read_sealed(&mut Before { stream: &mut stream, until }, &key, &nonce),
            };
            let request = match request {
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
            if turn.is_none() {
                stream.set_read_timeout(Some(IDLE)).map_err(failed)?;
                stream.set_write_timeout(Some(IDLE)).map_err(failed)?;
                turn = Some(hold(&self.turn));
            }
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
                        hold(&self.last_error).clear();
                        Ok(())
                    }
                    // Still running: the update did not go ahead, so nothing may commit it later.
                    Err(why) => {
                        let _ = self.device.delete(OTA_APPLY_KEY);
                        self.leases.reopen();
                        *hold(&self.last_error) = why.clone();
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

    /// The kernel this service staged, while the journal still has that very image pending.
    fn staged_kernel(&self, st: &DeviceStatus) -> Result<Option<StagedKernel>, String> {
        if st.update != "staging" { return Ok(None); }
        let marker = self.device.get(KERNEL_KEY)?.and_then(|raw| StagedKernel::decode(&raw));
        Ok(marker.filter(|k| k.sha256 == st.staged_digest))
    }

    /// Refuses an update whose resident would find a kernel of another PAL version: it would exit
    /// at entry, and without a kernel on trial nothing would bring the old one back.
    fn check_pal(&self, resident: bool, kernel: Option<StagedKernel>) -> Result<(), String> {
        let running = self.device.pal_version();
        let needed = if resident {
            match self.device.resident_pal(&store_update::stage_key(RESIDENT_ITEM)) {
                Ok(Some(pal)) => pal,
                Ok(None) => return Err(format!("the staged {RESIDENT_ITEM} names no PAL version")),
                Err(e) => return Err(format!("the staged {RESIDENT_ITEM} is unreadable: {e}")),
            }
        } else { running };
        match kernel {
            None if needed != running => Err(format!(
                "the staged {RESIDENT_ITEM} needs PAL v{needed}, the running kernel provides v{running} and no kernel is staged: \
                 a refresh without its kernel (--no-kernel) cannot cross a PAL version, stage both"
            )),
            Some(StagedKernel { pal: Some(pal), .. }) if pal != needed => Err(format!(
                "the staged kernel provides PAL v{pal}, the {} {RESIDENT_ITEM} needs v{needed}: stage a matching pair",
                if resident { "staged" } else { "stored" }
            )),
            _ => Ok(()),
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
        let mut last_error = hold(&self.last_error).clone();
        if last_error.is_empty() {
            // What the last boot made of an update.
            if let Ok(Some(why)) = self.device.get(OTA_RESULT_KEY) { last_error = String::from_utf8_lossy(&why).into_owned(); }
        }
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
            let marker = StagedKernel { sha256, pal: image_pal(&image) };
            let staged = self.device.stage_kernel(&image, &sha256)
                .and_then(|slot| self.device.put(KERNEL_KEY, &marker.encode()).map(|()| slot));
            return Ok(match staged {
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
        let staged_kernel = match self.staged_kernel(&status) { Ok(k) => k, Err(e) => return answer(Status::Failed, e) };
        let kernel = staged_kernel.is_some();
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
        if let Err(e) = self.check_pal(has(RESIDENT_ITEM), staged_kernel) { return answer(Status::Refused, e); }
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
            // The items are for the kernel the restart starts: another one must not commit them.
            let recorded = match staged_kernel {
                Some(k) => Ok(Some(k.sha256)),
                None => self.device.get(RUNNING_KERNEL_KEY).map(|raw| raw.and_then(|raw| raw.try_into().ok())),
            }.and_then(|kernel| self.device.put(OTA_APPLY_KEY, &OtaRecord { overlay, kernel, ..staged }.encode()));
            if let Err(e) = recorded {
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
            Ok(()) => answer(Status::Ok, "the staged store items are gone, and a kernel staged before will not start"),
            Err(e) => answer(Status::Failed, e),
        }
    }
}

#[cfg(not(test))]
pub use resident::start;

#[cfg(not(test))]
mod resident {
    use super::{back_off, resident_pal, slot_status, DeviceStatus, ItemSink, OtaDevice, OtaService, RETRY};
    use crate::{std_shim, KernelPalTable};
    use makepad_os_core::abi::{SelfUpdateStatus, StoreKvSnap, REBOOT_NORMAL};
    use makepad_os_core::store_update::{OTA_RECORD_MAX, PREVIOUS_RESIDENT_KEY, RESIDENT_TRIAL_KEY};
    use makepad_os_core::ota_phrase::OtaKeyText;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    const ENOENT: i64 = 2;

    struct PalDevice {
        pal: &'static KernelPalTable,
        /// The last key derived: a connection attempt costs a file read, not a derivation.
        derived: Mutex<Option<(OtaKeyText, [u8; 32])>>,
    }

    fn stored(pal: &KernelPalTable, key: &[u8]) -> Option<Vec<u8>> { get(pal, key).ok()? }

    fn get(pal: &KernelPalTable, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let mut out = vec![0; 4096];
        loop {
            let n = (pal.store_get)(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len());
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
        fn pal_version(&self) -> u32 { self.pal.version }

        fn resident_pal(&self, key: &[u8]) -> Result<Option<u32>, String> {
            let mut snap = StoreKvSnap::default();
            checked(i64::from((self.pal.store_kv_open)(key.as_ptr(), key.len(), &mut snap)), "the store cannot open it")?;
            let pal = resident_pal(snap.byte_len as usize, &mut |off, out| {
                (self.pal.store_read_kv_range)(snap.handle, off as u64, out.as_mut_ptr(), out.len()) == out.len() as i64
            });
            (self.pal.store_kv_close)(snap.handle);
            pal.map_err(Into::into)
        }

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
            let text = crate::ota_key_host::held(|path| stored(self.pal, path))?;
            let mut derived = self.derived.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((held, key)) = *derived {
                if held == text { return Some(key); }
            }
            let key = text.key();
            *derived = Some((text, key));
            Some(key)
        }

        fn nonce(&self) -> Option<[u8; 32]> {
            let mut nonce = [0; 32];
            ((self.pal.getrandom)(nonce.as_mut_ptr(), nonce.len()) == nonce.len()).then_some(nonce)
        }

        fn status(&self) -> DeviceStatus {
            let mut st = SelfUpdateStatus::default();
            let rc = (self.pal.kernel_self_update_status)(&mut st);
            DeviceStatus {
                hub_rev: env!("MAKEPAD_OS_GIT_REV").into(),
                deploy_rev: super::super::mounted_deploy_key(),
                store: std_shim::store_free_bytes(),
                ..slot_status(rc, &st, |key| self.get(key))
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
            get(self.pal, key)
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
            // The update is committed already, so a file that cannot be written does not stop it.
            if let Err(e) = std_shim::flush_persistent_cache() {
                println!("[ota] not everything was written before the restart (errno {e})");
            }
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

    /// The service's thread, asleep on an image without a key until an app makes one.
    static SERVICE: OnceLock<std::thread::Thread> = OnceLock::new();

    fn key_changed() {
        if let Some(service) = SERVICE.get() { service.unpark(); }
    }

    /// How long an updated resident stays up before the one it replaced goes.
    const SOAK: Duration = Duration::from_secs(30);

    /// Ends the trial of an updated resident: it stayed up, on a kernel that is not on trial
    /// itself. Until then every boot counts against it (`store_update::apply_pending`).
    fn confirm_resident(device: &PalDevice) {
        if !matches!(device.get(RESIDENT_TRIAL_KEY), Ok(Some(_))) { return; }
        loop {
            std::thread::sleep(SOAK);
            let st = device.status();
            let kernel_on_trial = st.update == "trial" || (st.update.starts_with("no update authority") && st.trial_slot.is_some());
            if !kernel_on_trial { break; }
        }
        // The trial first: without it the previous resident is only space to reclaim.
        match device.delete(RESIDENT_TRIAL_KEY).and_then(|()| device.delete(PREVIOUS_RESIDENT_KEY)) {
            Ok(()) => println!("[ota-net] the updated resident stays"),
            Err(e) => println!("[ota-net] the updated resident is still on trial: {e}"),
        }
    }

    /// Serves OTA sessions on a thread of its own, which opens no port before the image holds
    /// an OTA key.
    pub fn start(pal: &'static KernelPalTable) {
        crate::ota_key_host::init(pal, stored, key_changed);
        let confirm = std::thread::Builder::new().name("ota-confirm".into())
            .spawn(move || confirm_resident(&PalDevice { pal, derived: Mutex::default() }));
        if let Err(e) = confirm { println!("[ota-net] an updated resident stays on trial: {e}"); }
        let spawned = std::thread::Builder::new().name("ota-net".into()).spawn(move || {
            let _ = SERVICE.set(std::thread::current());
            let device = Arc::new(PalDevice { pal, derived: Mutex::default() });
            while device.key().is_none() { std::thread::park(); }
            let port = super::wire::OTA_TCP_PORT;
            // The stack's first start decides for the whole boot.
            match crate::host_net::start(pal) {
                Ok(true) => {}
                Ok(false) => return println!("[ota-net] Ethernet OTA off: no network"),
                Err(e) => return println!("[ota-net] Ethernet OTA off: {e}"),
            }
            let mut pause = RETRY.0;
            let listener = loop {
                match std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)) {
                    Ok(listener) => break listener,
                    Err(e) => println!("[ota-net] TCP {port}: {e}: trying again"),
                }
                back_off(&mut pause);
            };
            println!("[ota-net] authenticated OTA on TCP {port}");
            let service = OtaService::new(device, super::super::resident::lease_gate());
            service.serve(&listener);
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
    /// What the mock's running kernel provides.
    const PAL: u32 = 26;

    /// An ELF of `len` bytes or more whose descriptor names PAL `pal`.
    fn resident(pal: u32, len: usize) -> Vec<u8> {
        use makepad_os_core::jit_identity::{MKP_JIT_ID_MAGIC, MKP_JIT_ID_VERSION};
        let names = b"\0.shstrtab\0mkp_jit_id\0";
        let (desc_at, names_at, table_at) = (64, 128, 192);
        let mut image: Vec<u8> = (0..len.max(table_at + 3 * 64)).map(|i| (i * 7) as u8).collect();
        image[..table_at + 3 * 64].fill(0);
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[40..48].copy_from_slice(&(table_at as u64).to_le_bytes());
        for (at, value) in [(58, 64u16), (60, 3), (62, 1)] { image[at..at + 2].copy_from_slice(&value.to_le_bytes()); }
        image[desc_at..desc_at + 8].copy_from_slice(&MKP_JIT_ID_MAGIC);
        image[desc_at + 8..desc_at + 12].copy_from_slice(&MKP_JIT_ID_VERSION.to_le_bytes());
        image[desc_at + 12..desc_at + 16].copy_from_slice(&pal.to_le_bytes());
        image[names_at..names_at + names.len()].copy_from_slice(names);
        for (section, name, at, len) in [(1, 1u32, names_at, names.len()), (2, 11, desc_at, 16)] {
            let header = &mut image[table_at + section * 64..][..64];
            header[..4].copy_from_slice(&name.to_le_bytes());
            header[24..32].copy_from_slice(&(at as u64).to_le_bytes());
            header[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        }
        image
    }

    /// A kernel image whose header names PAL `pal`, if any.
    fn kernel(pal: Option<u32>) -> Vec<u8> {
        use makepad_os_core::arm64::{image_pal_word, IMAGE_PAL_OFFSET};
        let mut image = vec![0x14; 4096];
        if let Some(pal) = pal { image[IMAGE_PAL_OFFSET..IMAGE_PAL_OFFSET + 8].copy_from_slice(&image_pal_word(pal).to_le_bytes()); }
        image
    }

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
        fn pal_version(&self) -> u32 { PAL }
        fn resident_pal(&self, key: &[u8]) -> Result<Option<u32>, String> {
            let kv = self.kv.lock().unwrap();
            let raw = kv.get(key).ok_or("not staged")?;
            resident_pal(raw.len(), &mut |off, out| raw.get(off..off + out.len()).map(|b| out.copy_from_slice(b)).is_some()).map_err(Into::into)
        }
        fn has_build_disks(&self) -> Result<bool, String> { Ok(self.installed) }
        fn key(&self) -> Option<[u8; 32]> { self.key }
        fn nonce(&self) -> Option<[u8; 32]> { Some([self.sessions.fetch_add(1, Ordering::Relaxed); 32]) }
        fn status(&self) -> DeviceStatus {
            let kernel = *self.kernel.lock().unwrap();
            let staged = kernel.is_some();
            DeviceStatus {
                hub_rev: "a".repeat(40), deploy_rev: "b".repeat(40), active_slot: Some('A'), trial_slot: staged.then_some('B'),
                update: if staged { "staging" } else { "idle" }.into(), staged_digest: kernel.unwrap_or_default(), watchdog: false, store: Some((self.free.unwrap_or(1 << 30), 4 << 30)),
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
    fn a_silent_or_slow_client_neither_stays_nor_holds_up_the_owner() {
        let mock = Arc::new(Mock { key: Some(KEY), ..Default::default() });
        mock.put(OTA_RESULT_KEY, b"the update was dropped").unwrap();
        let gate = Box::leak(Box::new(Mutex::new(super::super::ActiveLeases::default())));
        let service = OtaService { pre_auth: Duration::from_millis(300), ..OtaService::new(mock.clone(), gate) };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let rig = Rig { mock, gate, addr: listener.local_addr().unwrap(), server: None };
        // Serves until the process ends.
        std::thread::spawn(move || service.serve(&listener));
        let started = Instant::now();
        let mut idle = Client::connect(&rig, KEY);
        let mut slow = Client::connect(&rig, KEY);
        let trickle = {
            let mut stream = slow.stream.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut frame = Vec::new();
                Frame::request(Verb::Status, 1, 0, "").write_sealed(&mut frame, &KEY, &[9; 32]).unwrap();
                for byte in frame {
                    if std::io::Write::write_all(&mut stream, &[byte]).is_err() { break; }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };
        let mut owner = Client::connect(&rig, KEY);
        let status = owner.call(Verb::Status, 0, "");
        assert!(status.text.contains(r#""last_error":"the update was dropped""#), "{}", status.text);
        assert!(started.elapsed() < Duration::from_millis(300), "the owner did not wait for the others");
        for client in [&mut idle, &mut slow] { assert!(!matches!(client.stream.read(&mut [0; 1]), Ok(1..))); }
        assert!(started.elapsed() < Duration::from_secs(2), "each byte of a frame does not buy more time");
        trickle.join().unwrap();
        // An authenticated session is past that deadline, and a second one waits for it.
        assert_eq!(owner.call(Verb::Discard, 0, "").status, Status::Ok);
        let mut second = Client::connect(&rig, KEY);
        second.send(&Frame::request(Verb::Status, 1, 0, ""));
        second.stream.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        assert!(second.reply().is_err(), "one session at a time");
        drop(owner);
        second.stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(second.reply().unwrap().status, Status::Ok);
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
        let jit = resident(PAL, 2 * CHUNK_MAX + 4097);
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
    fn an_update_never_pairs_a_resident_with_a_kernel_of_another_pal() {
        const NEXT: u32 = PAL + 1;
        let no_kernel = "and no kernel is staged";
        // (staged resident, staged kernel, why it is refused)
        for (jit, image, refused) in [
            (Some(resident(NEXT, 0)), None, Some(no_kernel)),
            (Some(resident(PAL - 1, 0)), None, Some(no_kernel)),
            (Some(vec![7; 500]), None, Some("is unreadable")),
            (Some(resident(PAL, 0)), None, None),
            (Some(resident(NEXT, 0)), Some(kernel(Some(NEXT))), None),
            (Some(resident(NEXT, 0)), Some(kernel(None)), None),
            (Some(resident(NEXT, 0)), Some(kernel(Some(PAL))), Some("stage a matching pair")),
            (None, Some(kernel(Some(NEXT))), Some("the stored sys/makepad-jit.elf needs v26")),
            (None, Some(kernel(Some(PAL))), None),
        ] {
            let mut rig = rig(Some(KEY), 1);
            let mut c = Client::connect(&rig, KEY);
            if let Some(jit) = &jit { assert_eq!(c.stage(RESIDENT_ITEM, jit, Sha256::digest(jit)).status, Status::Ok); }
            if let Some(image) = &image { assert_eq!(c.stage(KERNEL_ITEM, image, Sha256::digest(image)).status, Status::Ok); }
            let answer = c.call(Verb::Apply, FLAG_FORCE, "");
            drop(c);
            rig.join();
            let restarts = rig.mock.restarts.lock().unwrap();
            match refused {
                Some(why) => {
                    assert_eq!(answer.status, Status::Refused, "{}", answer.text);
                    assert!(answer.text.contains(why), "{}", answer.text);
                    assert!(restarts.is_empty() && !rig.gate.lock().unwrap().restarting);
                }
                None => {
                    assert_eq!(answer.status, Status::Ok, "{}", answer.text);
                    assert_eq!(restarts.iter().map(|r| r.0).collect::<Vec<_>>(), [image.is_some()]);
                }
            }
            assert_preserved(&rig.mock);
        }
    }

    #[test]
    fn a_board_without_an_update_authority_reports_the_stores_slots() {
        let journal = SelfUpdateStatus { active_slot: 1, trial_slot: 0, state: SELF_UPDATE_STATE_TRIAL_ARMED, watchdog_active: 1,
            staged_digest: [7; 32], ..Default::default() };
        let status = |rc, active: Result<Option<&[u8]>, &str>, pending: Result<Option<&[u8]>, &str>| {
            let st = slot_status(rc, &journal, |key| {
                let value = if key == store_update::AB_ACTIVE_KEY { active } else { assert_eq!(key, store_update::AB_PENDING_KEY); pending };
                value.map(|v| v.map(<[u8]>::to_vec)).map_err(String::from)
            });
            (st.active_slot, st.trial_slot, st.update, st.watchdog, st.staged_digest)
        };
        let none = [0; 32];
        assert_eq!(status(-EPERM, Ok(Some(b"A")), Ok(None)), (Some('A'), None, "no update authority".into(), false, none));
        assert_eq!(status(-EPERM, Ok(Some(b"A\n")), Ok(Some(b"B"))), (Some('A'), Some('B'), "no update authority".into(), false, none));
        assert_eq!(status(-EPERM, Ok(None), Ok(None)), (None, None, "no update authority".into(), false, none));
        assert_eq!(status(-EPERM, Ok(Some(b"?")), Err("errno 5")),
            (None, None, "no update authority; /boot/active_slot is unreadable: it names no slot; /boot/pending_slot is unreadable: errno 5".into(), false, none));
        // A board with a journal goes by it alone.
        assert_eq!(status(-5, Ok(Some(b"A")), Ok(None)), (None, None, "journal unreadable (errno 5)".into(), false, none));
        assert_eq!(status(0, Err("unread"), Err("unread")), (Some('B'), Some('A'), "trial".into(), true, [7; 32]));
    }

    #[test]
    fn a_discarded_kernel_never_starts_with_a_later_update() {
        let mut rig = rig(Some(KEY), 1);
        let mut c = Client::connect(&rig, KEY);
        let old = kernel(Some(PAL + 1));
        assert_eq!(c.stage(KERNEL_ITEM, &old, Sha256::digest(&old)).status, Status::Ok);
        assert_eq!(c.call(Verb::Discard, 0, "").status, Status::Ok);
        assert_eq!(rig.mock.status().update, "staging", "the journal still has it");
        assert_eq!(c.call(Verb::Apply, 0, "").status, Status::Refused, "nothing is staged");
        let jit = resident(PAL, 0);
        assert_eq!(c.stage(RESIDENT_ITEM, &jit, Sha256::digest(&jit)).status, Status::Ok);
        assert_eq!(c.call(Verb::Apply, 0, "").status, Status::Ok);
        drop(c);
        rig.join();
        assert!(matches!(rig.mock.restarts.lock().unwrap()[..], [(false, ..)]), "a plain reboot, no trial");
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
