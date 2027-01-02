#![forbid(unsafe_code)]

use core::fmt;
use core::sync::atomic::{fence, AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering::*};

pub const CONSOLE_RING_SLOTS: usize = 256;
pub const CONSOLE_SLOT_BYTES: usize = 256;
pub const CONSOLE_RING_CAP: usize = CONSOLE_RING_SLOTS * CONSOLE_SLOT_BYTES;
pub const CHUNK_ALL_SINKS: u8 = 0;
pub const CHUNK_RING_ONLY: u8 = 1;
const SLOT_WORDS: usize = CONSOLE_SLOT_BYTES / 8;
const MAX_RESERVE_RETRIES: usize = 64;
/// The longest `settle` tries.
pub const SETTLE_NS: u64 = 20_000_000;

#[repr(align(64))]
struct ConsoleSlot {
    /// 256 for each finished lap, and one more while the slot holds a chunk. Counted without the
    /// slot's index, so a new ring is all zeros: a static one is in `.bss`, not in the kernel's file.
    seq: AtomicU64,
    len: AtomicU16,
    flags: AtomicU8,
    data: [AtomicU64; SLOT_WORDS],
}

pub struct LockFreeConsoleRing {
    slots: [ConsoleSlot; CONSOLE_RING_SLOTS],
    write_seq: AtomicU64,
    read_seq: AtomicU64,
    read_offset: AtomicU16,
    draining: AtomicBool,
    written_bytes: AtomicU64,
    dropped_chunks: AtomicU64,
    dropped_bytes: AtomicU64,
}

struct DrainGuard<'a>(&'a AtomicBool);
impl Drop for DrainGuard<'_> {
    fn drop(&mut self) { self.0.store(false, Release); }
}

impl LockFreeConsoleRing {
    pub const fn new() -> Self {
        Self {
            slots: [const { ConsoleSlot {
                seq: AtomicU64::new(0), len: AtomicU16::new(0), flags: AtomicU8::new(0),
                data: [const { AtomicU64::new(0) }; SLOT_WORDS],
            } }; CONSOLE_RING_SLOTS],
            write_seq: AtomicU64::new(0), read_seq: AtomicU64::new(0),
            read_offset: AtomicU16::new(0), draining: AtomicBool::new(false),
            written_bytes: AtomicU64::new(0), dropped_chunks: AtomicU64::new(0), dropped_bytes: AtomicU64::new(0),
        }
    }

    /// The slot of chunk `pos`, and its `seq` while it is free for that chunk.
    fn slot(&self, pos: u64) -> (&ConsoleSlot, u64) {
        let index = pos as usize % CONSOLE_RING_SLOTS;
        (&self.slots[index], pos - index as u64)
    }

    pub fn push_chunk(&self, bytes: &[u8]) -> bool { self.push_chunk_with_flags(bytes, CHUNK_ALL_SINKS) }

    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "each pass consumes a non-empty chunk of the finite message"))]
    pub fn push_chunk_with_flags(&self, mut bytes: &[u8], flags: u8) -> bool {
        while !bytes.is_empty() {
            let len = bytes.len().min(CONSOLE_SLOT_BYTES);
            if !self.push_one(&bytes[..len], flags) {
                self.dropped_bytes.fetch_add(bytes.len() as u64, Relaxed);
                self.dropped_chunks.fetch_add(bytes.len().div_ceil(CONSOLE_SLOT_BYTES) as u64, Relaxed);
                return false;
            }
            bytes = &bytes[len..];
        }
        true
    }

    fn push_one(&self, bytes: &[u8], flags: u8) -> bool {
        let mut pos = self.write_seq.load(Relaxed);
        for _ in 0..MAX_RESERVE_RETRIES {
            let (slot, free) = self.slot(pos);
            let diff = slot.seq.load(Acquire).wrapping_sub(free) as i64;
            if diff < 0 { return false; }
            if diff > 0 {
                pos = self.write_seq.load(Relaxed);
                continue;
            }
            let next = pos.wrapping_add(1);
            if let Err(actual) = self.write_seq.compare_exchange_weak(pos, next, Relaxed, Relaxed) {
                pos = actual;
                continue;
            }
            for (word, part) in slot.data.iter().zip(bytes.chunks(8)) {
                let mut packed = [0; 8];
                packed[..part.len()].copy_from_slice(part);
                word.store(u64::from_le_bytes(packed), Relaxed);
            }
            slot.len.store(bytes.len() as u16, Relaxed);
            slot.flags.store(flags, Relaxed);
            self.written_bytes.fetch_add(bytes.len() as u64, Relaxed);
            slot.seq.store(free + 1, Release);
            return true;
        }
        false
    }

    fn consumer(&self) -> Option<DrainGuard<'_>> {
        self.draining.compare_exchange(false, true, Acquire, Relaxed).ok()?;
        Some(DrainGuard(&self.draining))
    }

    /// Copies at most one slot's remaining bytes while the caller owns the drain guard.
    fn peek(&self, out: &mut [u8]) -> Option<(u64, usize, usize, u8)> {
        let r = self.read_seq.load(Relaxed);
        let (slot, free) = self.slot(r);
        if slot.seq.load(Acquire) != free + 1 { return None; }
        let len = slot.len.load(Relaxed) as usize;
        let off = self.read_offset.load(Relaxed) as usize;
        let n = out.len().min(len - off);
        let mut copied = 0;
        while copied < n {
            let at = off + copied;
            let word = slot.data[at / 8].load(Relaxed).to_le_bytes();
            let take = (8 - at % 8).min(n - copied);
            out[copied..copied + take].copy_from_slice(&word[at % 8..at % 8 + take]);
            copied += take;
        }
        Some((r, len, n, slot.flags.load(Relaxed)))
    }

    fn consume(&self, r: u64, len: usize, n: usize) {
        let off = self.read_offset.load(Relaxed) as usize + n;
        if off == len {
            self.read_offset.store(0, Relaxed);
            self.read_seq.store(r.wrapping_add(1), Release);
            let (slot, free) = self.slot(r);
            slot.seq.store(free.wrapping_add(CONSOLE_RING_SLOTS as u64), Release);
        } else {
            self.read_offset.store(off as u16, Relaxed);
        }
    }

    pub fn try_pop_chunk(&self, out: &mut [u8; CONSOLE_SLOT_BYTES]) -> Option<(usize, u8)> {
        let _guard = self.consumer()?;
        let (r, len, n, flags) = self.peek(out)?;
        self.consume(r, len, n);
        Some((n, flags))
    }

    pub fn try_drain(&self, max_bytes: usize, mut try_tx: impl FnMut(&[u8]) -> usize) -> usize {
        let Some(_guard) = self.consumer() else { return 0 };
        let mut buf = [0; CONSOLE_SLOT_BYTES];
        let mut emitted = 0;
        while emitted < max_bytes {
            let cap = (max_bytes - emitted).min(CONSOLE_SLOT_BYTES);
            let Some((r, len, n, _)) = self.peek(&mut buf[..cap]) else { break };
            let sent = try_tx(&buf[..n]).min(n);
            self.consume(r, len, sent);
            emitted += sent;
            if sent < n { break; }
        }
        emitted
    }

    /// Drains into `log` until no text waits, also none that another consumer has taken: a chunk
    /// leaves the ring only after its consumer has passed it on. A single drain that finds the ring in
    /// other hands says nothing about the text in it.
    ///
    /// `log` takes a whole chunk or, if it would have to wait, none of it: then the text stays here
    /// for a later drain. False if text still waits after `SETTLE_NS`, or once `stop` says so. Both
    /// are looked at again after each slot's worth of text.
    pub fn settle(&self, mut log: impl FnMut(&[u8]) -> bool, mut now_ns: impl FnMut() -> u64, mut stop: impl FnMut() -> bool) -> bool {
        let end = now_ns().saturating_add(SETTLE_NS);
        loop {
            // A writer that found the drain in this core's hands has left its text to it.
            fence(SeqCst);
            if self.is_empty() { return true; }
            if stop() || now_ns() >= end { return false; }
            if self.try_drain(CONSOLE_SLOT_BYTES, |chunk| if log(chunk) { chunk.len() } else { 0 }) == 0 { core::hint::spin_loop(); }
        }
    }

    pub fn is_empty(&self) -> bool { self.read_seq.load(Acquire) == self.write_seq.load(Acquire) }
    pub fn written_bytes(&self) -> u64 { self.written_bytes.load(Relaxed) }
    pub fn dropped_chunks(&self) -> u64 { self.dropped_chunks.load(Relaxed) }
    pub fn dropped_bytes(&self) -> u64 { self.dropped_bytes.load(Relaxed) }
    pub fn is_draining(&self) -> bool { self.draining.load(Acquire) }
    #[cfg(test)]
    pub fn force_wedge_draining(&self) { self.draining.store(true, Release); }

    pub fn print(&self, args: fmt::Arguments<'_>) {
        let mut writer = ChunkWriter { ring: self, buf: [0; CONSOLE_SLOT_BYTES], len: 0 };
        let _ = fmt::write(&mut writer, args);
        self.push_chunk(&writer.buf[..writer.len]);
    }
}

impl Default for LockFreeConsoleRing {
    fn default() -> Self { Self::new() }
}

/// Atomics shared between normal console writers and the terminal crash handler.
/// A successful lease lasts until reset, so the owner can access the RAM ring.
pub struct FatalConsoleState<'a> {
    pub active: &'a AtomicBool,
    pub owner: &'a core::sync::atomic::AtomicU32,
    pub has_console: &'a AtomicBool,
    pub screen_ready: &'a AtomicBool,
    pub writing: &'a AtomicBool,
}

impl FatalConsoleState<'_> {
    pub fn begin(&self, caller: impl FnOnce() -> u32, acquire: impl FnOnce() -> bool, prepare_screen: impl FnOnce() -> bool) {
        self.active.store(true, Release);
        if self.owner.compare_exchange(u32::MAX, caller(), AcqRel, Acquire).is_err() {
            return;
        }
        if acquire() {
            self.has_console.store(true, Release);
        }
        if prepare_screen() {
            self.screen_ready.store(true, Release);
        }
    }

    pub fn write(&self, caller: impl FnOnce() -> u32, on_screen: bool,
                 live: impl FnOnce(), ring: impl FnOnce(), screen: impl FnOnce()) {
        if !self.active.load(Acquire) {
            live();
            return;
        }
        if self.owner.load(Acquire) != caller() || self.writing.swap(true, AcqRel) {
            return;
        }
        let _guard = DrainGuard(self.writing);
        if self.has_console.load(Acquire) {
            ring();
        }
        if on_screen && self.screen_ready.load(Acquire) {
            screen();
        }
    }
}

/// Try once even during early boot. A self-held rank can never become available
/// to the interrupted caller. Other holders get a bounded opportunity to finish.
pub fn acquire_fatal_sink(mut try_lease: impl FnMut() -> bool, self_held: impl FnOnce() -> bool,
                          mut retry: impl FnMut() -> bool) -> bool {
    if try_lease() {
        return true;
    }
    if self_held() {
        return false;
    }
    while retry() {
        if try_lease() {
            return true;
        }
    }
    false
}

struct ChunkWriter<'a> {
    ring: &'a LockFreeConsoleRing,
    buf: [u8; CONSOLE_SLOT_BYTES],
    len: usize,
}

impl fmt::Write for ChunkWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut bytes = s.as_bytes();
        while !bytes.is_empty() {
            let n = bytes.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
            self.len += n;
            if self.len == self.buf.len() {
                self.ring.push_chunk(&self.buf);
                self.len = 0;
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

/// Nonblocking CR/LF translation. The single consumer leaves a partially sent
/// newline in its input ring until the LF reaches the FIFO.
pub fn try_tx_text(bytes: &[u8], pending_lf: &AtomicBool, mut put: impl FnMut(u8) -> bool) -> usize {
    let mut i = 0;
    if pending_lf.load(Relaxed) {
        if !put(b'\n') { return 0; }
        pending_lf.store(false, Relaxed);
        i = usize::from(bytes.first() == Some(&b'\n'));
    }
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if !put(b'\r') { break; }
            if !put(b'\n') {
                pending_lf.store(true, Relaxed);
                break;
            }
        } else if !put(bytes[i]) { break; }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use core::sync::atomic::{AtomicU32, AtomicUsize};
    use std::{sync::Mutex, thread, vec::Vec};

    #[test]
    fn test_console_ring_chunk_flags_roundtrip() {
        let ring = LockFreeConsoleRing::new();
        assert!(ring.slots.iter().all(|slot| slot.seq.load(Relaxed) == 0), "a static ring stays out of the kernel's file");
        let data = [0x81; CONSOLE_SLOT_BYTES + 3];
        assert!(ring.push_chunk_with_flags(&data, CHUNK_RING_ONLY));
        assert!(ring.push_chunk(b"\nX"));
        let mut scratch = [0; CONSOLE_SLOT_BYTES];
        assert_eq!(ring.try_drain(17, |b| { assert_eq!(b, &data[..17]); 9 }), 9);
        let len = CONSOLE_SLOT_BYTES - 9;
        assert_eq!(ring.try_pop_chunk(&mut scratch), Some((len, CHUNK_RING_ONLY)));
        assert_eq!(&scratch[..len], &data[9..CONSOLE_SLOT_BYTES]);
        assert_eq!(ring.try_pop_chunk(&mut scratch), Some((3, CHUNK_RING_ONLY)));
        let pending = AtomicBool::new(false);
        let mut wire = Vec::new();
        let mut drain = |mut room: usize| ring.try_drain(16, |bytes| try_tx_text(bytes, &pending, |b| {
            if room == 0 { return false; }
            room -= 1;
            wire.push(b);
            true
        }));
        assert_eq!(drain(1), 0);
        assert!(pending.load(Relaxed) && !ring.is_empty());
        assert_eq!(drain(0), 0);
        assert_eq!(drain(1), 1);
        assert_eq!(drain(1), 1);
        assert_eq!(wire, b"\r\nX");
        assert!(ring.is_empty());
        assert_eq!(ring.written_bytes(), (data.len() + 2) as u64);
    }

    #[test]
    fn a_log_is_settled_only_when_another_consumer_has_passed_its_text_on() {
        let (ring, log) = (LockFreeConsoleRing::new(), Mutex::new(Vec::new()));
        let take = |b: &[u8]| { log.lock().unwrap().extend_from_slice(b); true };
        // The clock moves on by a millisecond at each look.
        let now = Cell::new(5);
        let clock = || now.replace(now.get() + 1_000_000);
        ring.push_chunk(b"old ");
        // Another core is in the middle of a chunk while this one prints and wants its text logged.
        ring.try_drain(4, |b| {
            ring.push_chunk(b"new");
            assert_eq!((ring.try_drain(CONSOLE_RING_CAP, |_| unreachable!()), log.lock().unwrap().len()), (0, 0), "one drain returns with nothing logged");
            assert!(!ring.settle(take, clock, || false), "the wait is bounded");
            assert_eq!((now.get(), log.lock().unwrap().len()), (5 + SETTLE_NS + 1_000_000, 0));
            log.lock().unwrap().extend_from_slice(b);
            b.len()
        });
        assert!(ring.settle(take, clock, || false));
        assert_eq!(*log.lock().unwrap(), b"old new");
    }

    #[test]
    fn settling_never_waits_for_a_busy_log_or_a_talkative_core() {
        let ring = LockFreeConsoleRing::new();
        let now = Cell::new(0);
        let clock = || now.replace(now.get() + 1_000_000);
        ring.push_chunk(b"kept");
        let mut tries = 0;
        assert!(!ring.settle(|_| { tries += 1; false }, clock, || false));
        assert!(tries > 1 && now.get() == SETTLE_NS + 1_000_000, "{tries} {}", now.get());
        assert!(!ring.settle(|_| unreachable!(), clock, || true), "a failing kernel logs nothing more");
        // More text comes for each chunk that leaves.
        now.set(0);
        let mut text = Vec::new();
        assert!(!ring.settle(|b| { text.extend_from_slice(b); ring.push_chunk(&[b'x'; CONSOLE_SLOT_BYTES]) }, clock, || false));
        assert_eq!((now.get(), &text[..5]), (SETTLE_NS + 1_000_000, &b"keptx"[..]));
        assert!(ring.settle(|_| true, || u64::MAX - 1, || false), "a clock near its end");
    }

    #[test]
    fn test_console_ring_mpsc_concurrent_stress() {
        const WRITERS: usize = 8;
        const LINES: usize = 100_000 / WRITERS;
        let ring = LockFreeConsoleRing::new();
        for _ in 0..CONSOLE_RING_SLOTS { assert!(ring.push_chunk(b"x")); }
        assert!(!ring.push_chunk(&[0; CONSOLE_SLOT_BYTES + 1]));
        assert_eq!((ring.dropped_chunks(), ring.dropped_bytes()), (2, 257));
        assert_eq!(ring.try_drain(CONSOLE_RING_CAP, |b| b.len()), CONSOLE_RING_SLOTS);

        let remaining = AtomicUsize::new(WRITERS);
        let output = Mutex::new(Vec::with_capacity(WRITERS * LINES * 8));
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let mut rate = 1;
                    while remaining.load(Acquire) != 0 || !ring.is_empty() {
                        if ring.try_drain(64, |b| {
                            let n = rate.min(b.len());
                            output.lock().unwrap().extend_from_slice(&b[..n]);
                            rate = rate % 7 + 1;
                            n
                        }) == 0 { thread::yield_now(); }
                    }
                });
            }
            for producer in 0..WRITERS {
                let (ring, remaining) = (&ring, &remaining);
                scope.spawn(move || {
                    for seq in 0..LINES {
                        let tag = ((producer as u32) << 24) | seq as u32;
                        let mut line = [0; 8];
                        line[..4].copy_from_slice(&tag.to_le_bytes());
                        line[4..].copy_from_slice(&(!tag).to_le_bytes());
                        while !ring.push_chunk(&line) { thread::yield_now(); }
                    }
                    remaining.fetch_sub(1, AcqRel);
                });
            }
        });
        let output = output.into_inner().unwrap();
        assert_eq!(output.len(), WRITERS * LINES * 8);
        let mut next = [0; WRITERS];
        for line in output.chunks_exact(8) {
            let tag = u32::from_le_bytes(line[..4].try_into().unwrap());
            assert_eq!(line[4..], (!tag).to_le_bytes(), "torn line");
            let id = (tag >> 24) as usize;
            assert_eq!(tag & 0x00ff_ffff, next[id], "producer order");
            next[id] += 1;
        }
        assert_eq!(next, [LINES as u32; WRITERS]);
    }

    #[derive(Default)]
    struct FatalFixture {
        active: AtomicBool,
        has_console: AtomicBool,
        ready: AtomicBool,
        writing: AtomicBool,
    }

    impl FatalFixture {
        fn state<'a>(&'a self, owner: &'a AtomicU32) -> FatalConsoleState<'a> {
            FatalConsoleState { active: &self.active, owner, has_console: &self.has_console,
                               screen_ready: &self.ready, writing: &self.writing }
        }
    }

    #[test]
    fn test_fatal_dump_preempts_console_ring_drain() {
        let ring = LockFreeConsoleRing::new();
        assert!(ring.push_chunk(b"pending"));
        ring.force_wedge_draining();
        assert_eq!(ring.try_drain(256, |_| unreachable!()), 0);
        let owner = AtomicU32::new(u32::MAX);
        let fixture = FatalFixture::default();
        let fatal = fixture.state(&owner);
        let mut direct = Vec::new();
        fatal.begin(|| 0, || false, || true);
        fatal.write(|| 0, true, || unreachable!(), || unreachable!(),
                    || direct.extend_from_slice(b"[PANIC] fatal header\n"));
        assert_eq!(direct, b"[PANIC] fatal header\n");
        assert!(ring.is_draining() && !ring.is_empty());
    }

    #[test]
    fn test_fatal_console_takeover() {
        assert!(acquire_fatal_sink(|| true, || unreachable!(), || unreachable!()));
        assert!(!acquire_fatal_sink(|| false, || true, || unreachable!()));
        let mut retries = 0;
        assert!(!acquire_fatal_sink(|| false, || false, || { retries += 1; retries < 3 }));
        assert_eq!(retries, 3);

        let owner = AtomicU32::new(u32::MAX);
        let fixture = FatalFixture::default();
        let fatal = fixture.state(&owner);
        fatal.write(|| unreachable!(), false, || {}, || unreachable!(), || unreachable!());
        assert!(!fixture.active.load(Acquire));
        let held = AtomicBool::new(true);
        let retrying = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                while !retrying.load(Acquire) { thread::yield_now(); }
                fatal.begin(|| 1, || unreachable!(), || unreachable!());
                fatal.write(|| 1, true, || unreachable!(), || unreachable!(), || unreachable!());
                held.store(false, Release);
            });
            fatal.begin(|| 0, || acquire_fatal_sink(
                || held.compare_exchange(false, true, Acquire, Relaxed).is_ok(), || false,
                || { retrying.store(true, Release); thread::yield_now(); true }
            ), || true);
        });
        let recorded = Cell::new(0);
        fatal.write(|| 0, false, || unreachable!(), || {
            recorded.set(recorded.get() + 1);
            fatal.begin(|| 0, || unreachable!(), || unreachable!());
            fatal.write(|| 0, true, || unreachable!(), || unreachable!(), || unreachable!());
        }, || unreachable!());
        fatal.write(|| 0, true, || unreachable!(), || recorded.set(recorded.get() + 1),
                    || recorded.set(recorded.get() + 1));
        assert_eq!(recorded.get(), 3);
    }
}
