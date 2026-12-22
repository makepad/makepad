//! The source-patch queues between a board's maintenance responder and the resident image's
//! patch service (`KernelPalTable::ota_patch_*`). The responder owns the network card: it
//! queues the patches it authenticated and sends the answers the image leaves here, so no
//! image thread touches the card. The queues get their memory when the image first asks for
//! patches; until then the responder refuses them.

use super::sched_arm64::{self, KMutex};
use super::vectors::uaccess::{guest_range_ok, try_copy_from_guest, try_copy_to_guest};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::abi::OTA_PATCH_REPLY_TEXT_MAX;
use makepad_os_core::lockdep::rank;
use makepad_os_core::ota::OtaPatchMeta;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
use makepad_os_core::ota::OtaStatus;
use makepad_os_core::ota_patch::answer_head;
use makepad_os_core::sync::SpscByteRing;

const PATCH_RING_LEN: usize = 1 << 20;
const ANSWER_RING_LEN: usize = 256 << 10;

const EFAULT: i32 = 14;
const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;
const EPERM: i32 = 1;

/// Patches: the responder produces, one image thread at a time takes.
static PATCHES: SpscByteRing = SpscByteRing::new();
/// Answers: image threads produce one at a time, the responder takes.
static ANSWERS: SpscByteRing = SpscByteRing::new();
/// Counts queued patches; the service sleeps on it.
static PATCH_SEQ: AtomicU32 = AtomicU32::new(0);
static INSTALL: KMutex<(), { rank::KMUTEX_LIFECYCLE }> = KMutex::new(());
static READER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());
static WRITER: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());

/// Makes the image the patch consumer: from now on the responder queues patches.
fn attach() -> Result<(), i32> {
    if PATCHES.is_attached() { return Ok(()); }
    let _install = INSTALL.lock();
    if PATCHES.is_attached() { return Ok(()); }
    let ring = |len: usize| -> Result<&'static mut [u8], i32> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| -ENOMEM)?;
        buf.resize(len, 0);
        Ok(buf.leak())
    };
    let (patches, answers) = (ring(PATCH_RING_LEN)?, ring(ANSWER_RING_LEN)?);
    // SAFETY: each ring gets its own leaked power-of-two buffer once, under INSTALL; the answer
    // ring is attached first, so a producer finds it before the responder queues a patch.
    unsafe {
        ANSWERS.attach(answers.as_mut_ptr(), answers.len());
        PATCHES.attach(patches.as_mut_ptr(), patches.len());
    }
    Ok(())
}

// --- the responder's side ------------------------------------------------------------------------

/// The longest patch payload the queue takes.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) const MAX_PATCH: usize = PATCH_RING_LEN - size_of::<u32>() - OtaPatchMeta::LEN;

/// Queues an authenticated patch (`PatchDesk::receive`'s queue).
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn queue(meta: &[u8; OtaPatchMeta::LEN], payload: &[u8]) -> Result<(), OtaStatus> {
    if !PATCHES.is_attached() { return Err(OtaStatus::UnsupportedKind); } // no patch service
    if payload.len() > MAX_PATCH { return Err(OtaStatus::PayloadTooLarge); }
    // A full queue: the service is behind, and the sender repeats the patch.
    if !PATCHES.push(&[meta, payload]) { return Err(OtaStatus::OutOfMemory); }
    PATCH_SEQ.fetch_add(1, Ordering::AcqRel);
    sched_arm64::futex_wake(PATCH_SEQ.as_ptr(), 1);
    Ok(())
}

/// The next answer's record length, for a buffer to `take_answer` it into.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn next_answer_len() -> Option<usize> {
    ANSWERS.peek_len()
}

#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub(super) fn take_answer(out: &mut [u8]) -> Option<usize> {
    ANSWERS.pop(out)
}

// --- the image's side, through the PAL --------------------------------------------------------------

/// The next patch, as `ota_patch_poll` hands it out: its meta, then the path, a NUL and the
/// source (the wire's `u16` path length becomes the NUL).
pub(super) fn poll(out_meta: *mut OtaPatchMeta, out_buf: *mut u8, cap: usize) -> i64 {
    if sched_arm64::thread_is_rt() != 0 { return -i64::from(EPERM); }
    if let Err(e) = attach() { return i64::from(e); }
    // Copies to the image may fault: the reader lock covers the ring alone.
    let mut record = Vec::new();
    let total = loop {
        let Some(total) = ({ let _reader = READER.lock(); PATCHES.peek_len() }) else { return 0 };
        let Some(payload_len) = total.checked_sub(OtaPatchMeta::LEN + 1) else { return -i64::from(EIO) };
        if payload_len > cap { return payload_len as i64; }
        if !guest_range_ok(out_buf as usize, payload_len) { return -i64::from(EFAULT); }
        record.clear();
        if record.try_reserve_exact(total).is_err() { return -i64::from(ENOMEM); }
        record.resize(total, 0);
        // Another reader may have taken it meanwhile: look again.
        let popped = { let _reader = READER.lock(); (PATCHES.peek_len() == Some(total)).then(|| PATCHES.pop(&mut record)).flatten() };
        if popped == Some(total) { break total; }
    };
    let meta = OtaPatchMeta::from_bytes(record.first_chunk().expect("a record leads with its meta"));
    let payload = &mut record[OtaPatchMeta::LEN..];
    let Some(path_len) = makepad_os_core::ota::split_patch_payload(payload).map(|(path, _)| path.len()) else {
        return -i64::from(EIO);
    };
    payload.copy_within(2..2 + path_len, 1);
    payload[1 + path_len] = 0;
    if !out_meta.is_null() {
        if let Err(e) = unsafe { try_copy_to_guest(out_meta as usize, &meta.to_bytes()) } { return i64::from(e); }
    }
    if let Err(e) = unsafe { try_copy_to_guest(out_buf as usize, &payload[1..]) } { return i64::from(e); }
    (total - OtaPatchMeta::LEN - 1) as i64
}

/// Waits for the patch sequence to move on from `last_seq` (see `KernelPalTable::ota_patch_wait`).
pub(super) fn wait(last_seq: u32, timeout_ns: i64) -> u32 {
    if sched_arm64::thread_is_rt() != 0 || attach().is_err() { return last_seq; }
    let queued = { let _reader = READER.lock(); PATCHES.peek_len().is_some() };
    if timeout_ns != 0 && !queued && PATCH_SEQ.load(Ordering::Acquire) == last_seq {
        sched_arm64::futex_wait(PATCH_SEQ.as_ptr(), last_seq, timeout_ns);
    }
    PATCH_SEQ.load(Ordering::Acquire)
}

/// Leaves an answer for the responder: an ack of `status` with `detail`, then `text`
/// (`text_len` guest bytes) if any.
pub(super) fn answer(meta: *const OtaPatchMeta, status: u16, detail: u32, text: *const u8, text_len: usize) -> i32 {
    if sched_arm64::thread_is_rt() != 0 { return -EPERM; }
    if meta.is_null() || text_len > OTA_PATCH_REPLY_TEXT_MAX || (text_len != 0 && !guest_range_ok(text as usize, text_len)) {
        return -EINVAL;
    }
    let mut raw = [0u8; OtaPatchMeta::LEN];
    if let Err(e) = unsafe { try_copy_from_guest(&mut raw, meta as usize) } { return e; }
    let mut copy = Vec::new();
    if copy.try_reserve_exact(text_len).is_err() { return -ENOMEM; }
    copy.resize(text_len, 0);
    if let Err(e) = unsafe { try_copy_from_guest(&mut copy, text as usize) } { return e; }
    if let Err(e) = attach() { return e; }
    let head = answer_head(&OtaPatchMeta::from_bytes(&raw), status, detail);
    let _writer = WRITER.lock();
    if ANSWERS.push(&[&head, &copy]) { 0 } else { -EAGAIN }
}
