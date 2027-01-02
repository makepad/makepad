//! Control of a MicroDuck that runs this kernel for good, over UDP on port [`OTA_PORT`]: how it is, its log, a
//! new kernel, a model for its eyes, a reset, and the way back to the stock system.
//!
//! Numbers are little-endian. A request is one datagram:
//!
//! ```text
//!   "MCTL" 1 op   1 Hello   2 Status   3 ReadLog, offset (u32)   4 Reboot   5 RebootToStock
//!   "MOTA" ...    a packet of `makepad_os_core::rk3566_ota`, with a kernel
//!   "MMOD" ...    the same packet with a model for `face_reflex_task`, of up to MODEL_ROOM bytes
//! ```
//!
//! Every request but Hello, which only reads, is followed by the nonce of this boot (u64) and the HMAC-SHA256
//! of the nonce and the request, in this order, under the key in [`KEY_PATH`]. Hello tells the nonce. It is new
//! in each boot, so nothing that was sent to an earlier one counts. Within one boot a request may be repeated by
//! whoever saw it. Each then gets the same answer, and the worst is another reset.
//!
//! The answer to an `MCTL` request is `"MCTL" 1 op|0x80` and then:
//!
//! ```text
//!   Hello      nonce (u64), uptime in ms (u64), permanent (u8), BOOT_A_LEFT (u8, 255 unknown), OTA ready (u8), build tag
//!   Status     lines of key=value
//!   ReadLog    bytes logged so far (u32), and up to 1024 from the offset, or from the oldest of the last 32 KiB
//!   others     "OK"
//!   refusal    0xff for the op, and why
//! ```
//!
//! Of `MOTA` chunks that come in one burst only the last is answered, as its answer counts them all; see
//! [`is_superseded`]. Every other request gets its own answer at once.
//!
//! `MOTA` requests get the receiver's replies. `Ready` comes once the image is in the slot and has been read back;
//! the board then restarts with it. Answers are not authenticated.
//!
//! `MMOD` requests get the same replies, which begin with `"MOTA"` too. `Ready` comes once the model is in use, which
//! the eyes' thread sees to in its own time. Until then `Commit` gets an `Ack` with no chunk missing, and is to be sent
//! again; another model is `Busy`. The model is only in memory: nothing is written and nothing restarts, and the next
//! boot knows nothing of it. One transfer is open at a time, of either kind.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::{fmt::{self, Write}, mem};
use makepad_os_core::rk3566_ota::{self, OtaPacket, OtaReceiver, OtaReject, OtaReply, OtaState, MAX_REPLY_BYTES, MAX_TRANSFER_BYTES};
use makepad_os_net::crypto::{constant_time_eq, hmac_sha256, Sha256};

pub const OTA_PORT: u16 = 7789;
/// 32 bytes, in this kernel's own slot.
pub const KEY_PATH: &str = "/boot/ota.key";
pub const KEY_BYTES: usize = 32;
/// Which build this is.
pub const BUILD_TAG: &str = match option_env!("MAKEPAD_OS_BUILD_TAG") { Some(tag) => tag, None => "rk3566-permanent-v1" };

/// What a packet with a model begins with, in place of [`rk3566_ota::MAGIC`].
pub const MODEL_MAGIC: [u8; 4] = *b"MMOD";
/// The largest model. The files that there are have 0.8 MB and 1.1 MB.
pub const MODEL_ROOM: usize = 2 << 20;

const MAGIC: [u8; 4] = *b"MCTL";
const VERSION: u8 = 1;
const HELLO: u8 = 1;
const STATUS: u8 = 2;
const READ_LOG: u8 = 3;
const REBOOT: u8 = 4;
const REBOOT_TO_STOCK: u8 = 5;
const ANSWER: u8 = 0x80;
const REFUSED: u8 = 0xff;
const HEAD: usize = 6;
/// The nonce and the digest behind a request.
const TRAILER: usize = 8 + 32;
/// How much of the log one answer has.
pub const LOG_BYTES: usize = 1024;
/// Room for every answer.
pub const ANSWER_BYTES: usize = HEAD + 4 + LOG_BYTES;
const _: () = assert!(ANSWER_BYTES >= MAX_REPLY_BYTES);

/// A transfer that is silent for this long is given up.
const SILENT_NS: u64 = 30_000_000_000;
/// The board stays for this long after the last request that ends it, so that one whose answer got lost can
/// be sent again.
const LINGER_NS: u64 = 500_000_000;

/// What the board says of itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub uptime_ms: u64,
    pub permanent: bool,
    pub boot_a_left: Option<u8>,
    /// There is a place for a new image.
    pub slot_ready: bool,
    pub soc_temp_mc: Option<i32>,
}

/// What the link says of itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Live {
    pub ip: [u8; 4],
    pub rx: u32,
    pub tx: u32,
    pub duck_msgs: u32,
}

/// The board behind the requests.
pub trait Board {
    fn now_ns(&mut self) -> u64;
    fn status(&mut self) -> Status;
    /// Copies the log from a byte of this boot on, and returns how many there were and how many were copied.
    fn copy_log(&mut self, offset: u64, out: &mut [u8]) -> (u64, usize);
    /// Puts the image in the slot and makes it the next boot's. False if anything went wrong.
    fn flash(&mut self, image: &[u8], sha256: &[u8; 32]) -> bool;
    /// Hands the robot's eyes this model for the rest of the boot, and does not wait for them. False if they take none.
    fn start_model_install(&mut self, _session_id: u32, _bytes: Vec<u8>) -> bool { false }
    /// What became of that session's model.
    fn poll_model_install(&mut self, _session_id: u32) -> InstallOutcome { InstallOutcome::Rejected }
    /// Makes the stock system the next boot's. False if that is not certain.
    fn stock_next(&mut self) -> bool;
}

/// What became of a model that the eyes were handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    /// They have not come to it yet.
    Pending,
    /// They look with it.
    Activated,
    /// It is not sound, or there is no memory for it.
    Rejected,
}

/// A model on its way from the port to the eyes' thread, one at a time, and what became of the last one.
pub struct ModelSlot {
    waiting: Option<Vec<u8>>,
    last: Option<(u32, InstallOutcome)>,
}

impl ModelSlot {
    pub const fn new() -> Self { Self { waiting: None, last: None } }

    /// For the port. Gives the model back while the one before is pending.
    pub fn offer(&mut self, session_id: u32, bytes: Vec<u8>) -> Result<(), Vec<u8>> {
        if matches!(self.last, Some((_, InstallOutcome::Pending))) { return Err(bytes); }
        (self.waiting, self.last) = (Some(bytes), Some((session_id, InstallOutcome::Pending)));
        Ok(())
    }

    /// For the eyes, which [`settle`](Self::settle) what they took.
    pub fn take(&mut self) -> Option<Vec<u8>> { self.waiting.take() }

    pub fn settle(&mut self, is_active: bool) {
        if let Some((_, outcome)) = &mut self.last { *outcome = if is_active { InstallOutcome::Activated } else { InstallOutcome::Rejected }; }
    }

    pub fn outcome(&self, session_id: u32) -> InstallOutcome {
        self.last.filter(|(last, _)| *last == session_id).map_or(InstallOutcome::Rejected, |(_, outcome)| outcome)
    }
}

/// How the board ends this boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Reboot,
    Stock,
}

/// A number that no other boot has: the time to the nanosecond, the ticks, the station and the boot's number
/// in the log, hashed.
pub fn boot_nonce(now_ns: u64, ticks: u64, mac: [u8; 6], boot: u32) -> u64 {
    let mut hash = Sha256::new();
    for part in [&b"MCTL boot"[..], &now_ns.to_le_bytes(), &ticks.to_le_bytes(), &mac, &boot.to_le_bytes()] { hash.update(part); }
    let [a, b, c, d, e, f, g, h, ..] = hash.finish();
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

/// Text at the front of a buffer. What has no room is cut off.
struct Text<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Text<'_> {
    fn put(&mut self, bytes: &[u8]) {
        let len = bytes.len().min(self.out.len() - self.len);
        self.out[self.len..self.len + len].copy_from_slice(&bytes[..len]);
        self.len += len;
    }
}

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.put(s.as_bytes());
        Ok(())
    }
}

/// An optional number, `unknown` without one.
struct Known<T>(Option<T>);
impl<T: fmt::Display> fmt::Display for Known<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 { Some(value) => value.fmt(f), None => f.write_str("unknown") }
    }
}

/// What a transfer brings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cargo {
    Kernel,
    Model,
}

impl Cargo {
    fn of(magic: &[u8; 4]) -> Option<Self> {
        match *magic {
            rk3566_ota::MAGIC => Some(Self::Kernel),
            MODEL_MAGIC => Some(Self::Model),
            _ => None,
        }
    }

    const fn most_bytes(self) -> usize {
        match self { Self::Kernel => MAX_TRANSFER_BYTES, Self::Model => MODEL_ROOM }
    }
}

/// An image or a model on its way in. Its memory is there only from `Begin` to the end.
enum Transfer {
    None,
    Open(Cargo, OtaReceiver<Vec<u8>>),
    /// This session of that kind failed, for a sender that missed why.
    Failed(Cargo, u32, OtaReject),
    /// This session's image is in the slot.
    Installed(u32),
    /// The eyes have this session's model and have not said yet what they make of it. With the answer until then. A
    /// kernel may begin: it does not depend on them.
    InstallingModel(u32, OtaReply),
    /// This session's model is in use. Another transfer may begin.
    InstalledModel(u32),
}

/// The port's server. Without a key it answers only Hello.
pub struct Ota {
    key: Option<[u8; KEY_BYTES]>,
    nonce: u64,
    transfer: Transfer,
    /// When the open transfer was last heard of.
    heard_ns: u64,
    exit: Option<(Exit, u64)>,
}

impl Ota {
    pub const fn new(nonce: u64) -> Self { Self { key: None, nonce, transfer: Transfer::None, heard_ns: 0, exit: None } }

    /// Takes the contents of the key's file. False unless it is a key.
    pub fn set_key(&mut self, file: &[u8]) -> bool {
        self.key = <[u8; KEY_BYTES]>::try_from(file).ok();
        self.has_key()
    }

    pub fn has_key(&self) -> bool { self.key.is_some() }

    /// Gives up a silent transfer. Tells how the board is to end, once whoever asked has had time to hear.
    pub fn poll(&mut self, now_ns: u64) -> Option<Exit> {
        if let Transfer::Open(cargo, rx) = &self.transfer {
            if now_ns.saturating_sub(self.heard_ns) >= SILENT_NS { self.transfer = Transfer::Failed(*cargo, rx.session_id(), OtaReject::Aborted); }
        }
        self.exit.filter(|&(_, at_ns)| now_ns >= at_ns).map(|(exit, _)| exit)
    }

    /// When [`Ota::poll`] ends the board's boot, if that is settled.
    pub fn exit_ns(&self) -> Option<u64> { self.exit.map(|(_, at_ns)| at_ns) }

    /// The request in an authenticated datagram.
    fn open<'a>(&self, datagram: &'a [u8]) -> Result<&'a [u8], &'static str> {
        let key = self.key.as_ref().ok_or("no key on the robot")?;
        let (request, trailer) = datagram.len().checked_sub(TRAILER).map(|at| datagram.split_at(at)).ok_or("not authenticated")?;
        let (nonce, digest) = trailer.split_at(8);
        // One answer for both, and the digest is looked at either way.
        let is_genuine = constant_time_eq(digest, &hmac_sha256(key, &[nonce, request]));
        if is_genuine && nonce == self.nonce.to_le_bytes() { Ok(request) } else { Err("wrong key or boot nonce") }
    }

    /// Answers a datagram. Returns the length of the answer in `out`, which has room for [`ANSWER_BYTES`]. What
    /// is no request at all gets none.
    pub fn on_datagram(&mut self, live: &Live, datagram: &[u8], board: &mut dyn Board, out: &mut [u8]) -> Option<usize> {
        let (magic, rest) = datagram.split_first_chunk::<4>()?;
        if let Some(cargo) = Cargo::of(magic) {
            return match self.open(datagram) {
                Ok(request) => self.receive(cargo, OtaPacket::parse_as(magic, request)?, board)?.encode(out),
                Err(why) => Some(answer(out, REFUSED, |text| text.put(why.as_bytes()))),
            };
        }
        let [VERSION, op, ..] = *rest else { return None };
        if *magic != MAGIC { return None; }
        if op == HELLO && datagram.len() == HEAD {
            let status = board.status();
            return Some(answer(out, HELLO | ANSWER, |text| {
                text.put(&self.nonce.to_le_bytes());
                text.put(&status.uptime_ms.to_le_bytes());
                text.put(&[status.permanent as u8, status.boot_a_left.unwrap_or(u8::MAX), self.is_ready(&status) as u8]);
                text.put(BUILD_TAG.as_bytes());
            }));
        }
        let done = self.open(datagram).and_then(|request| {
            let param = request.get(HEAD..).ok_or("no such request")?;
            self.control(live, op, param, board, out)
        });
        Some(done.unwrap_or_else(|why| answer(out, REFUSED, |text| text.put(why.as_bytes()))))
    }

    /// Whether a new image would be taken.
    fn is_ready(&self, status: &Status) -> bool { self.has_key() && status.permanent && status.slot_ready }

    fn control(&mut self, live: &Live, op: u8, param: &[u8], board: &mut dyn Board, out: &mut [u8]) -> Result<usize, &'static str> {
        match (op, param) {
            (STATUS, []) => {
                let status = board.status();
                let [a, b, c, d] = live.ip;
                Ok(answer(out, STATUS | ANSWER, |text| {
                    // It cuts off, and never fails.
                    let _ = write!(text, "uptime_ms={}\npermanent={}\nboot_a_left={}\nip={a}.{b}.{c}.{d}\nsoc_temp_mc={}\nrx={}\ntx={}\nduck_msgs={}\nota_ready={}\nbuild_tag={BUILD_TAG}\n",
                        status.uptime_ms, status.permanent as u8, Known(status.boot_a_left), Known(status.soc_temp_mc), live.rx, live.tx, live.duck_msgs, self.is_ready(&status) as u8);
                }))
            }
            (READ_LOG, &[a, b, c, d]) => {
                let out = out.get_mut(..ANSWER_BYTES).ok_or("no room")?;
                let (total, len) = board.copy_log(u32::from_le_bytes([a, b, c, d]).into(), &mut out[HEAD + 4..]);
                answer(&mut out[..HEAD + 4], READ_LOG | ANSWER, |text| text.put(&(total as u32).to_le_bytes()));
                Ok(HEAD + 4 + len)
            }
            (REBOOT, []) => {
                // A way back to the stock system stays one.
                let exit = self.exit.map_or(Exit::Reboot, |(exit, _)| exit);
                self.exit = Some((exit, board.now_ns() + LINGER_NS));
                Ok(answer(out, REBOOT | ANSWER, |text| text.put(b"OK")))
            }
            (REBOOT_TO_STOCK, []) => {
                let is_set = matches!(self.exit, Some((Exit::Stock, _))) || board.stock_next();
                if !is_set { return Err("BOOT_A_LEFT was not cleared, see the log"); }
                self.exit = Some((Exit::Stock, board.now_ns() + LINGER_NS));
                Ok(answer(out, REBOOT_TO_STOCK | ANSWER, |text| text.put(b"OK")))
            }
            _ => Err("no such request"),
        }
    }

    /// Hands a packet to the receiver, which exists only while something comes in, and installs what is whole.
    fn receive(&mut self, cargo: Cargo, packet: OtaPacket, board: &mut dyn Board) -> Option<OtaReply> {
        let (session_id, now_ns) = (packet.session_id(), board.now_ns());
        let reject = |code| Some(OtaReply::Reject { session_id, code });
        if let Transfer::InstallingModel(installing, _) = self.transfer {
            match board.poll_model_install(installing) {
                InstallOutcome::Pending => {}
                InstallOutcome::Activated => self.transfer = Transfer::InstalledModel(installing),
                InstallOutcome::Rejected => self.transfer = Transfer::Failed(Cargo::Model, installing, OtaReject::NotInstalled),
            }
        }
        match (&self.transfer, &packet) {
            (Transfer::Installed(installed), _) => {
                if *installed != session_id || cargo != Cargo::Kernel { return reject(OtaReject::Busy); }
                // The sender missed the answer and gets its time again.
                if matches!(packet, OtaPacket::Commit { .. }) { self.exit = self.exit.map(|(exit, _)| (exit, now_ns + LINGER_NS)); }
                return Some(OtaReply::Ready { session_id });
            }
            (Transfer::Failed(kind, failed, code), _) if *failed == session_id && *kind == cargo => return reject(*code),
            (Transfer::InstallingModel(installing, ack), _) if *installing == session_id && cargo == Cargo::Model => return Some(*ack),
            (Transfer::InstallingModel(..), OtaPacket::Begin { .. }) if cargo == Cargo::Model => return reject(OtaReject::Busy),
            (Transfer::InstalledModel(installed), _) if *installed == session_id && cargo == Cargo::Model => return Some(OtaReply::Ready { session_id }),
            (Transfer::None | Transfer::Failed(..) | Transfer::InstallingModel(..) | Transfer::InstalledModel(_), OtaPacket::Begin { total_bytes, .. }) => {
                // Nothing begins on a board that is about to end, nor an image the slot has no place for.
                if self.exit.is_some() { return reject(OtaReject::Busy); }
                if cargo == Cargo::Kernel && !self.is_ready(&board.status()) { return reject(OtaReject::NotInstalled); }
                let (total, most) = (*total_bytes as usize, cargo.most_bytes());
                let mut staging = Vec::new();
                if total > most || staging.try_reserve_exact(total).is_err() { return reject(OtaReject::BadSize); }
                staging.resize(total, 0);
                self.transfer = Transfer::Open(cargo, match cargo {
                    Cargo::Kernel => OtaReceiver::new(staging, most),
                    Cargo::Model => OtaReceiver::for_file(staging, most),
                });
            }
            (Transfer::None | Transfer::Failed(..) | Transfer::InstallingModel(..) | Transfer::InstalledModel(_), _) => return reject(OtaReject::NoSession),
            // A model is never taken for a kernel, whatever its session is called.
            (Transfer::Open(open, _), _) if *open != cargo => return reject(if matches!(packet, OtaPacket::Begin { .. }) { OtaReject::Busy } else { OtaReject::NoSession }),
            (Transfer::Open(..), _) => {}
        }
        let Transfer::Open(_, rx) = &mut self.transfer else { return None };
        let mut reply = rx.handle(packet);
        if !matches!(reply, OtaReply::Reject { code: OtaReject::Busy | OtaReject::NoSession, .. }) { self.heard_ns = now_ns; }
        match rx.state() {
            OtaState::Idle => self.transfer = Transfer::None,
            OtaState::Receiving => {}
            OtaState::Failed(code) => self.transfer = Transfer::Failed(cargo, session_id, code),
            OtaState::Verified { len, sha256 } => {
                let ack = rx.ack();
                let installed = match cargo {
                    Cargo::Kernel => rx.verified_image().is_some_and(|image| board.flash(image, &sha256)).then(|| {
                        // Writing it took its time.
                        self.exit = Some((Exit::Reboot, board.now_ns() + LINGER_NS));
                        Transfer::Installed(session_id)
                    }),
                    Cargo::Model => {
                        let Transfer::Open(_, rx) = mem::replace(&mut self.transfer, Transfer::None) else { return None };
                        rx.into_verified().is_some_and(|mut bytes| {
                            bytes.truncate(len);
                            board.start_model_install(session_id, bytes)
                        }).then(|| {
                            reply = ack;
                            Transfer::InstallingModel(session_id, ack)
                        })
                    }
                };
                self.transfer = installed.unwrap_or_else(|| {
                    reply = OtaReply::Reject { session_id, code: OtaReject::NotInstalled };
                    Transfer::Failed(cargo, session_id, OtaReject::NotInstalled)
                });
            }
        }
        Some(reply)
    }
}

/// Whether the answer to `request` may be left out, as the request behind it in the same burst gets one that says
/// all of it and more: both are chunks of one transfer that has more to come.
pub fn is_superseded<'a>(request: &[u8], answer: &[u8], next: impl FnOnce() -> Option<&'a [u8]>) -> bool {
    let chunk_of = |datagram: &[u8]| {
        let request = datagram.get(..datagram.len().checked_sub(TRAILER)?)?;
        let magic = request.first_chunk()?;
        match OtaPacket::parse_as(magic, request)? {
            OtaPacket::Chunk { session_id, .. } => Some((Cargo::of(magic)?, session_id)),
            _ => None,
        }
    };
    let Some(OtaReply::Ack { session_id, received_chunks, total_chunks, .. }) = OtaReply::parse(answer) else { return false };
    let Some(chunk) = chunk_of(request) else { return false };
    received_chunks < total_chunks && chunk.1 == session_id && next().and_then(chunk_of) == Some(chunk)
}

/// Starts an answer, and returns its length.
fn answer(out: &mut [u8], op: u8, fill: impl FnOnce(&mut Text<'_>)) -> usize {
    let mut text = Text { out, len: 0 };
    text.put(&MAGIC);
    text.put(&[VERSION, op]);
    fill(&mut text);
    text.len
}
