//! Opt-in Stage-2 timing counters and the bounded CDC ProbeRpc reply.
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use makepad_os_core::ota::{OtaAck, OtaStatus, OTA_ACK_LEN};

mod gpu;
pub use gpu::{GpuRow, GpuSink};

pub const REQUEST_MAX: usize = b"mktrace1 status".len();
pub const FRAME_MAX: usize = OTA_ACK_LEN + 1984;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command { On, Off, Status, Dump, Gpu(u64) }

impl Command {
    pub fn parse(bytes: &[u8]) -> Result<Self, OtaStatus> {
        match bytes {
            b"mktrace1 on" => Ok(Self::On),
            b"mktrace1 off" => Ok(Self::Off),
            b"mktrace1 status" => Ok(Self::Status),
            b"mktrace1 dump" => Ok(Self::Dump),
            _ if bytes.len() == 14 && bytes.starts_with(b"mkgpu1") =>
                Ok(Self::Gpu(u64::from_le_bytes(bytes[6..].try_into().unwrap()))),
            _ if bytes.len() > REQUEST_MAX => Err(OtaStatus::PayloadTooLarge),
            _ if bytes.is_empty() || bytes.starts_with(b"mktrace1") => Err(OtaStatus::BadPayload),
            _ => Err(OtaStatus::UnsupportedKind),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Event { Service, Input, Poll, Consumed, Scanout, Display, Displayed, Scaler, Encode, Console, Dcp, Devices, Sleep }

const EVENTS: [(&str, Event); 13] = [
    ("service", Event::Service), ("input", Event::Input), ("poll", Event::Poll),
    ("consumed", Event::Consumed), ("scanout", Event::Scanout), ("display", Event::Display),
    ("displayed", Event::Displayed),
    ("scaler", Event::Scaler), ("encode", Event::Encode),
    ("console", Event::Console), ("dcp", Event::Dcp), ("devices", Event::Devices), ("sleep", Event::Sleep),
];

// Upper bounds in microseconds. Preserve the difference between bursts,
// a 120 Hz period, a 60 Hz period and missed display opportunities.
const GAP_US: [u64; 7] = [3_000, 9_000, 15_000, 18_000, 25_000, 36_000, 50_000];

// Each counter has a single producer (service loop, renderer, encoder or local CPU).
// USB snapshots are best effort while running. The producer lazily replaces its
// own row at the first event of a new capture, so reset never races a row clear.
struct Counter<const BINS: usize = 0> {
    start_ns: AtomicU64,
    n: AtomicU64,
    last: AtomicU64,
    gap: AtomicU64,
    gap_at: AtomicU64,
    peak: AtomicU64,
    peak_at: AtomicU64,
    bins: [AtomicU64; BINS],
}

impl<const BINS: usize> Counter<BINS> {
    const fn new() -> Self {
        Self {
            start_ns: AtomicU64::new(0), n: AtomicU64::new(0), last: AtomicU64::new(0),
            gap: AtomicU64::new(0), gap_at: AtomicU64::new(0),
            peak: AtomicU64::new(0), peak_at: AtomicU64::new(0),
            bins: [const { AtomicU64::new(0) }; BINS],
        }
    }

    fn record(&self, start_ns: u64, now_ns: u64, count: u64, duration_us: u64) {
        let Some(elapsed) = now_ns.checked_sub(start_ns) else { return };
        let at = elapsed / 1000;
        if self.start_ns.load(Relaxed) != start_ns {
            self.n.store(count, Relaxed);
            self.last.store(at, Relaxed);
            self.gap.store(0, Relaxed);
            self.gap_at.store(0, Relaxed);
            self.peak.store(duration_us, Relaxed);
            self.peak_at.store(if duration_us == 0 { 0 } else { at }, Relaxed);
            for bin in &self.bins { bin.store(0, Relaxed); }
            self.start_ns.store(start_ns, Release);
            return;
        }
        let gap = at.saturating_sub(self.last.load(Relaxed));
        if BINS != 0 {
            let bin = &self.bins[GAP_US.partition_point(|&limit| gap > limit)];
            bin.store(bin.load(Relaxed) + 1, Relaxed);
        }
        if gap > self.gap.load(Relaxed) {
            self.gap.store(gap, Relaxed);
            self.gap_at.store(at, Relaxed);
        }
        if duration_us > self.peak.load(Relaxed) {
            self.peak.store(duration_us, Relaxed);
            self.peak_at.store(at, Relaxed);
        }
        self.last.store(at, Relaxed);
        self.n.store(self.n.load(Relaxed) + count, Release);
    }

    fn snapshot(&self, start_ns: u64) -> [u64; 6] {
        if self.start_ns.load(Acquire) != start_ns { return [0; 6]; }
        [self.n.load(Acquire), self.gap.load(Relaxed), self.gap_at.load(Relaxed),
            self.last.load(Relaxed), self.peak.load(Relaxed), self.peak_at.load(Relaxed)]
    }
}

#[repr(align(128))]
struct Cpu { tick: Counter, dispatch: Counter }

pub struct Trace<const N: usize, const GPU_ROWS: usize = 0> {
    running_ns: AtomicU64,
    start_ns: AtomicU64,
    stop_ns: AtomicU64,
    events: [Counter<{ GAP_US.len() + 1 }>; EVENTS.len()],
    cpus: [Cpu; N],
    gpu: gpu::Ring<GPU_ROWS>,
}

impl<const N: usize, const GPU_ROWS: usize> Trace<N, GPU_ROWS> {
    pub const fn new() -> Self {
        Self {
            running_ns: AtomicU64::new(0), start_ns: AtomicU64::new(0), stop_ns: AtomicU64::new(0),
            events: [const { Counter::new() }; EVENTS.len()],
            cpus: [const { Cpu { tick: Counter::new(), dispatch: Counter::new() } }; N],
            gpu: gpu::Ring::new(),
        }
    }

    /// Capture 0 queries the active epoch. The AGX submission owner is the only writer.
    pub fn gpu_row(&self, capture: u64, row: &GpuRow) -> u64 {
        let current = self.running_ns.load(Acquire);
        if capture != 0 && current == capture {
            self.gpu.push(&self.running_ns, capture, row);
        }
        current
    }

    #[inline]
    pub fn active(&self) -> bool {
        self.running_ns.load(Acquire) != 0
    }

    #[inline]
    pub fn event(&self, event: Event, clock: impl FnOnce() -> u64, count: u64, duration_us: u64) {
        let start = self.running_ns.load(Acquire);
        if start == 0 { return; }
        let now = clock();
        if self.running_ns.load(Acquire) == start {
            self.events[event as usize].record(start, now, count, duration_us);
        }
    }

    #[inline]
    pub fn tick(&self, cpu: usize, now_ns: u64) {
        let start = self.running_ns.load(Acquire);
        if start != 0 && cpu < N {
            self.cpus[cpu].tick.record(start, now_ns, 1, 0);
        }
    }

    #[inline]
    pub fn dispatch(&self, cpu: usize, now_ns: u64) {
        let start = self.running_ns.load(Acquire);
        if start != 0 && cpu < N {
            self.cpus[cpu].dispatch.record(start, now_ns, 1, 0);
        }
    }

    fn report(&self, cmd: Command, now_ns: u64, w: &mut Text<'_>) -> fmt::Result {
        if cmd == Command::On {
            let start = now_ns.max(self.start_ns.load(Relaxed).saturating_add(1));
            self.start_ns.store(start, Relaxed);
            self.running_ns.store(start, Release);
        } else if cmd == Command::Off && self.running_ns.swap(0, core::sync::atomic::Ordering::SeqCst) != 0 {
            self.stop_ns.store(now_ns, Relaxed);
        }
        let start = self.start_ns.load(Relaxed);
        let (state, end) = if self.running_ns.load(Relaxed) != 0 {
            ("active", now_ns)
        } else {
            ("off", self.stop_ns.load(Relaxed))
        };
        writeln!(w, "mktrace1 {state} elapsed_us={}", end.saturating_sub(start) / 1000)?;
        if cmd != Command::Dump { return Ok(()); }
        writeln!(w, "event n gap_us gap_at_us last_us peak_us peak_at_us")?;
        for (name, event) in EVENTS {
            let [n, gap, at, last, peak, peak_at] = self.events[event as usize].snapshot(start);
            writeln!(w, "{name} {n} {gap} {at} {last} {peak} {peak_at}")?;
        }
        // A batch contributes one interval, regardless of its event count.
        // Keep enough room for the CPU header and truncation marker.
        let before = w.len;
        if self.write_intervals(w, start).is_err() || w.buf.len() - w.len < 128 {
            w.len = before;
            writeln!(w, "intervals omitted")?;
        }
        writeln!(w, "cpu tick_n gap_us gap_at_us last_us dispatch_n gap_us gap_at_us last_us")?;
        let mut omitted = 0usize;
        for (i, cpu) in self.cpus.iter().enumerate() {
            let [t, tg, ta, tl, ..] = cpu.tick.snapshot(start);
            let [d, dg, da, dl, ..] = cpu.dispatch.snapshot(start);
            if t == 0 && d == 0 { continue; }
            let before = w.len;
            // Keep each CPU row whole and leave space to report any omissions.
            if omitted != 0 || writeln!(w, "{i} {t} {tg} {ta} {tl} {d} {dg} {da} {dl}").is_err()
                || w.buf.len() - w.len < 32
            {
                w.len = before;
                omitted += 1;
            }
        }
        if omitted != 0 { writeln!(w, "omitted={omitted}")?; }
        Ok(())
    }

    fn write_intervals(&self, w: &mut Text<'_>, start: u64) -> fmt::Result {
        write!(w, "interval_us upper")?;
        for limit in GAP_US { write!(w, " {limit}")?; }
        writeln!(w, " over")?;
        for (name, event) in EVENTS {
            let counter = &self.events[event as usize];
            if counter.start_ns.load(Acquire) != start || counter.n.load(Acquire) == 0 { continue; }
            write!(w, "interval_us {name}")?;
            for bin in &counter.bins { write!(w, " {}", bin.load(Relaxed))?; }
            writeln!(w)?;
        }
        Ok(())
    }

    /// Only the USB owner invokes controls. Send the ACK and UTF-8 report in a
    /// single transfer terminated by a short packet, even at full speed.
    pub fn reply(&self, cmd: Command, now_ns: u64, ack: OtaAck, mps: usize, out: &mut [u8; FRAME_MAX]) -> usize {
        if let Command::Gpu(sequence) = cmd {
            let start = self.start_ns.load(Relaxed);
            let running = self.running_ns.load(Acquire) != 0;
            let end = if running { now_ns } else { self.stop_ns.load(Relaxed) };
            let len = self.gpu.page(sequence, start, end.saturating_sub(start), running, &mut out[OTA_ACK_LEN..]);
            let status = if len == 0 { OtaStatus::BadPayload } else { OtaStatus::Ok };
            out[..OTA_ACK_LEN].copy_from_slice(&OtaAck::new(status, ack.seq, ack.boot_epoch, len as u32).to_bytes());
            // Header + ACK is 72 bytes. Every row is 160 bytes, so neither
            // high nor full speed needs a terminating pad byte.
            debug_assert_ne!((OTA_ACK_LEN + len) % mps, 0);
            return OTA_ACK_LEN + len;
        }
        let mut w = Text { buf: &mut out[OTA_ACK_LEN..FRAME_MAX - 1], len: 0 };
        let (status, len) = if self.report(cmd, now_ns, &mut w).is_ok() {
            let mut end = OTA_ACK_LEN + w.len;
            if end % mps == 0 {
                out[end] = b'\n';
                end += 1;
            }
            (OtaStatus::Ok, end)
        } else {
            (OtaStatus::InternalError, OTA_ACK_LEN)
        };
        let ack = OtaAck::new(status, ack.seq, ack.boot_epoch, (len - OTA_ACK_LEN) as u32);
        out[..OTA_ACK_LEN].copy_from_slice(&ack.to_bytes());
        len
    }
}

struct Text<'a> { buf: &'a mut [u8], len: usize }

impl Write for Text<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        self.buf.get_mut(self.len..end).ok_or(fmt::Error)?.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn reply<const N: usize>(trace: &Trace<N>, cmd: Command, us: u64, mps: usize) -> String {
        let ack = OtaAck::new(OtaStatus::Ok, 17, 81, 0);
        let mut frame = [0; FRAME_MAX];
        let len = trace.reply(cmd, us * 1000, ack, mps, &mut frame);
        assert_ne!(len % mps, 0);
        let got = OtaAck::from_bytes(frame[..OTA_ACK_LEN].try_into().unwrap()).unwrap();
        assert_eq!(got, OtaAck::new(OtaStatus::Ok, 17, 81, (len - OTA_ACK_LEN) as u32));
        let text = core::str::from_utf8(&frame[OTA_ACK_LEN..len]).unwrap();
        assert!(text.starts_with("mktrace1 ") && text.ends_with('\n') && !text.contains('\0'));
        String::from(text)
    }

    #[test]
    fn exact_commands_only() {
        assert_eq!(Command::parse(b"mktrace1 on"), Ok(Command::On));
        assert_eq!(Command::parse(b"mktrace1 off"), Ok(Command::Off));
        assert_eq!(Command::parse(b"mktrace1 status"), Ok(Command::Status));
        assert_eq!(Command::parse(b"mktrace1 dump"), Ok(Command::Dump));
        assert_eq!(Command::parse(b"mktrace1 on\n"), Err(OtaStatus::BadPayload));
        assert_eq!(Command::parse(b"mktrace1 off\0"), Err(OtaStatus::BadPayload));
        assert_eq!(Command::parse(b""), Err(OtaStatus::BadPayload));
        assert_eq!(Command::parse(b"mktrace1 status "), Err(OtaStatus::PayloadTooLarge));
        assert_eq!(Command::parse(b"something else"), Err(OtaStatus::UnsupportedKind));
    }

    #[test]
    fn capture_preserves_peaks_until_restarted() {
        let trace = Trace::<2>::new();
        trace.event(Event::Service, || panic!("disabled clock"), 1, 0);
        assert_eq!(reply(&trace, Command::Status, 1, 512), "mktrace1 off elapsed_us=0\n");
        assert_eq!(reply(&trace, Command::On, 10, 512), "mktrace1 active elapsed_us=0\n");
        trace.event(Event::Input, || 23_000, 4, 0);
        trace.event(Event::Consumed, || 24_000, 3, 0);
        trace.event(Event::Display, || 25_000, 2, 0);
        trace.event(Event::Displayed, || 26_000, 1, 0);
        trace.event(Event::Encode, || 15_000, 1, 2);
        trace.event(Event::Encode, || 30_000, 1, 3);
        trace.event(Event::Encode, || 38_000, 1, 6);
        trace.tick(1, 12_000);
        trace.tick(1, 17_000);
        trace.dispatch(1, 15_000);
        let frozen = reply(&trace, Command::Off, 40, 512);
        assert_eq!(frozen, "mktrace1 off elapsed_us=30\n");
        trace.tick(1, 45_000);
        trace.event(Event::Input, || panic!("stopped clock"), 7, 0);
        assert_eq!(reply(&trace, Command::Off, 50, 512), frozen);
        let dump = reply(&trace, Command::Dump, 60, 512);
        assert!(dump.contains("input 4 0 0 13 0 0\n"));
        assert!(dump.contains("consumed 3 0 0 14 0 0\n"));
        assert!(dump.contains("display 2 0 0 15 0 0\n"));
        assert!(dump.contains("displayed 1 0 0 16 0 0\n"));
        assert!(dump.contains("encode 3 15 20 28 6 28\n"));
        assert!(dump.contains("\n1 2 5 7 7 1 0 0 5\n"));
        reply(&trace, Command::On, 70, 512);
        trace.dispatch(1, 69_000);
        trace.event(Event::Input, || 75_000, 2, 0);
        let dump = reply(&trace, Command::Dump, 90, 512);
        assert!(dump.contains("input 2 0 0 5 0 0\n"));
        assert!(dump.contains("encode 0 0 0 0 0 0\n"));
        assert!(!dump.contains("\n1 "));
    }

    #[test]
    fn intervals_count_batches_once_and_reset_per_capture() {
        let trace = Trace::<1>::new();
        reply(&trace, Command::On, 1, 64);
        let mut now = 1u64;
        for us in [0, 3_000, 3_001, 8_333, 16_666, 33_333, 50_001] {
            now += us;
            trace.event(Event::Input, || now * 1000, 3, 0);
        }
        let dump = reply(&trace, Command::Dump, now, 64);
        assert!(dump.contains("interval_us input 1 2 0 1 0 1 0 1\n"));
        reply(&trace, Command::On, now + 1, 64);
        assert!(!reply(&trace, Command::Dump, now + 2, 64).contains("interval_us input"));
        trace.event(Event::Input, || (now + 3) * 1000, 1, 0);
        assert!(reply(&trace, Command::Dump, now + 4, 64).contains("interval_us input 0 0 0 0 0 0 0 0\n"));
    }

    #[test]
    fn usb_padding_and_bounded_rows() {
        let trace = Trace::<64>::new();
        reply(&trace, Command::On, 1, 64);
        let status = reply(&trace, Command::Status, 123_456_789_013, 64);
        assert_eq!(status, "mktrace1 active elapsed_us=123456789012\n\n");
        for i in 0..64 {
            for now in [1_000, u64::MAX - 1] {
                trace.tick(i, now);
                trace.dispatch(i, now);
            }
        }
        let dump = reply(&trace, Command::Dump, u64::MAX / 1000, 512);
        assert!(dump.lines().last().unwrap().starts_with("omitted="));
        assert!(dump.len() <= 1984);
    }
}
