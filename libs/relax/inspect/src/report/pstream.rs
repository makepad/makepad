//! The `prof` service: the live stream a viewer opens (relax_compiler::inspect::pstream holds the rings it reads).

use relax_compiler::inspect::pstream::*;
use makepad_prof_stream as ps;
use relax_session::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed};

/// Registers the `prof` service on the inspect endpoint.
pub(crate) fn register(endpoint: &makepad_remote::Endpoint) {
    endpoint.register(
        "prof",
        1,
        std::sync::Arc::new(|conn: &makepad_remote::Conn, open: makepad_remote::conn::Open| {
            let hooks = conn.hooks();
            let args = open.args.clone();
            let ch = open.channel;
            let _k = crate::zone_alloc::kept();
            crate::run_threads::spawn("run-inspect-prof", move || {
                    (hooks.enter)();
                    VIEWERS.fetch_add(1, Relaxed);
                    crate::timeline::flag_update();
                    serve(&ch, &args);
                    VIEWERS.fetch_sub(1, Relaxed);
                    crate::timeline::flag_update();
                    (hooks.exit)();
                })
            .map(|_| ())
            .map_err(|e| (makepad_remote::conn::CLOSE_REFUSED, format!("cannot start the prof thread: {e}")))
        }),
    );
}

pub(crate) fn role_of(handle: u64, name: &str) -> u8 {
    if handle != 0 && handle == crate::jit::MAIN_TID.load(Relaxed) {
        return ps::role::MAIN;
    }
    if handle != 0 && handle == crate::owner::owner_tid() {
        return ps::role::OWNER;
    }
    const COMPILERS: [&str; 3] = ["run-jit-", "run-complete", "run-seed"];
    if COMPILERS.iter().any(|p| name.starts_with(p)) {
        return ps::role::COMPILER;
    }
    if name.starts_with("run-inspect") || name.starts_with("makepad-remote") {
        return ps::role::INSPECT;
    }
    if name.starts_with("run-") {
        return ps::role::OTHER;
    }
    ps::role::PROGRAM
}

/// The stream's CPU stack sampler (open args `hz=N [ev=cpu|cycles|instructions|...]`): one thread
/// per viewer samples every program thread in 250 ms windows (inspect prof) and hands the
/// expanded stacks (JIT inline levels as frames, tier per frame) to the viewer's thread.
pub(crate) struct Sampler {
    queue: std::sync::Arc<Mutex<Vec<(u64, u64, Vec<crate::sample::XFrame>, u64)>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ev: u8,
    /// ns of CPU one CPU-time sample stands for
    ns_per: u64,
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

pub(crate) fn start_sampler(args: &str) -> Option<Sampler> {
    let get = |k: &str| args.split_whitespace().find_map(|a| a.strip_prefix(k)).map(str::to_string);
    let hz = get("hz=").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(4000);
    if hz == 0 {
        return None;
    }
    let ev = crate::sample::Ev::parse(&get("ev=").unwrap_or_else(|| "cpu".into())).unwrap_or(crate::sample::Ev::Cpu);
    let queue = std::sync::Arc::new(Mutex::new(Vec::new()));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (q, st) = (queue.clone(), stop.clone());
    let _k = crate::zone_alloc::kept();
    crate::run_threads::spawn("run-inspect-psamp", move || {
            crate::heap::exclude_this_thread();
            while !st.load(Relaxed) && !crate::run_threads::ending() {
                let run = crate::sample::collect_ev(0.25, hz, ev, &|_| true, &|| st.load(Relaxed) || crate::run_threads::ending());
                let mut partial = Vec::new();
                let v = crate::sample::expand(&run, &mut partial);
                let mut g = q.lock().unwrap_or_else(|e| e.into_inner());
                // a viewer that stopped reading: keep the newest 64k samples
                if g.len() > 1 << 16 {
                    let n = g.len() - (1 << 16);
                    g.drain(..n);
                }
                g.extend(v);
            }
        })
        .ok()?;
    let ev_code = match ev {
        crate::sample::Ev::Cpu => 0,
        crate::sample::Ev::Cycles => 1,
        crate::sample::Ev::Instructions => 2,
        crate::sample::Ev::BranchMisses => 3,
        crate::sample::Ev::CacheMisses => 4,
    };
    Some(Sampler { queue, stop, ev: ev_code, ns_per: 1_000_000_000 / hz.max(1) })
}

pub(crate) fn tier_code(t: &str) -> u8 {
    match t {
        "native" => ps::tier::NATIVE,
        "baseline" => ps::tier::BASELINE,
        "O1" | "counted" => ps::tier::O1,
        "O2" => ps::tier::O2,
        "inl" => ps::tier::INLINED,
        t if t.starts_with("O3") => ps::tier::O3,
        _ => ps::tier::OTHER,
    }
}

/// Turns ring records into stream records: one string table, one stream tid per thread (lanes
/// are threads, found by os id: a reused ring holds several), names interned once per (label,
/// detail). Shared by the live stream and the flight recorder's dumps.
pub(crate) struct StreamEnc {
    pub strings: ps::Interner,
    by_key: std::collections::HashMap<(u64, u64, u64), u32>,
    /// (os id, stream tid)
    lanes: Vec<(u64, u32)>,
    next_tid: u32,
    /// the rings' clock (clock::wall_ns) -> the stream's (raw monotonic)
    off: i128,
    /// THREAD payloads of lanes announced since the last take
    pub new_threads: Vec<Vec<u8>>,
}

impl StreamEnc {
    pub fn new() -> StreamEnc {
        let mut strings = ps::Interner::default();
        let _ = strings.id(""); // id 0: no name
        StreamEnc { strings, by_key: Default::default(), lanes: Vec::new(), next_tid: 1, off: ps::mono_ns() as i128 - crate::clock::wall_ns() as i128, new_threads: Vec::new() }
    }

    /// A ring time on the stream's clock.
    pub fn map(&self, t: u64) -> u64 {
        (t as i128 + self.off).max(0) as u64
    }

    /// The stream tid of a thread (announced with a THREAD record the first time).
    pub fn tid(&mut self, os_id: u64, handle: u64) -> u32 {
        if let Some(x) = self.lanes.iter().find(|x| x.0 == os_id) {
            return x.1;
        }
        let tid = self.next_tid;
        self.next_tid += 1;
        let mut name = name_of(os_id, handle);
        if name.is_empty() {
            name = crate::threads::list().iter().find(|t| t.os_id == os_id).map(|t| t.name.clone()).unwrap_or_default();
        }
        let sid = self.strings.id(&name);
        self.new_threads.push(ps::thread_payload(tid, os_id, handle, role_of(handle, &name), sid));
        self.lanes.push((os_id, tid));
        tid
    }

    /// The tid of a thread already announced, by os id.
    pub fn known_tid(&self, os_id: u64) -> Option<u32> {
        self.lanes.iter().find(|x| x.0 == os_id).map(|x| x.1)
    }

    /// The string id of a record's name: its label; a wait's with its detail; an owner
    /// service's with its requester and the request's call site.
    fn name(&mut self, r: &Rec) -> u32 {
        let kind = r.kind();
        let site = kind == 1 && r.b & SITE != 0;
        let key = (r.label, if kind == 3 || site { r.b } else { 0 }, if site { r.a } else { 0 });
        if let Some(&id) = self.by_key.get(&key) {
            return id;
        }
        let l = unpack_str(r.label);
        let s = if kind == 3 {
            let d = unpack_str(r.b);
            if d.is_empty() { l.to_string() } else { format!("{} {}", l, d) }
        } else if site {
            // SAFETY: only `&'static Location`s are stored with SITE
            let loc: &'static std::panic::Location<'static> = unsafe { &*((r.b & !SITE) as *const std::panic::Location<'static>) };
            let file = loc.file();
            let file = file.rsplit_once("/src/").map_or(file, |x| x.1);
            let who = name_of(0, r.a);
            let who = if r.a != 0 && r.a == crate::jit::MAIN_TID.load(Relaxed) { "main".to_string() } else if who.is_empty() { format!("{:#x}", r.a) } else { who };
            format!("{} for {} at {}:{}", l, who, file, loc.line())
        } else {
            l.to_string()
        };
        let id = self.strings.id(&s);
        self.by_key.insert(key, id);
        id
    }

    /// Ring records from each cursor on (and at or after `min_t`, ring clock) as THREAD / SPANS
    /// / DROP records appended to `body`; advances the cursors.
    pub fn rings(&mut self, cursors: &mut Vec<(&'static Ring, u64)>, min_t: u64, body: &mut Vec<u8>) {
        let labels = LABELS.read().unwrap_or_else(|e| e.into_inner());
        if !*labels {
            return;
        }
        let mut per: Vec<(u32, Vec<ps::SpanRec>)> = Vec::new();
        let mut drops: Vec<(u32, u64)> = Vec::new();
        for (ring, cursor) in cursors.iter_mut() {
            let mut got: Vec<(u64, u64, Rec)> = Vec::new();
            let (head, lost) = read_ring(ring, *cursor, &mut |os, h, r| {
                if r.t() >= min_t {
                    got.push((os, h, *r));
                }
            });
            *cursor = head;
            let mut last_tid = 0;
            for (os, h, r) in got {
                let tid = self.tid(os, h);
                last_tid = tid;
                let name = self.name(&r);
                let rec = ps::SpanRec { kind: r.kind(), t: self.map(r.t()), name, a: r.a };
                match per.iter_mut().find(|x| x.0 == tid) {
                    Some(x) => x.1.push(rec),
                    None => per.push((tid, vec![rec])),
                }
            }
            if lost > 0 && min_t == 0 {
                drops.push((last_tid, lost));
            }
        }
        if let Some(st) = self.strings.take_new() {
            ps::record(body, ps::kind::STRINGS, &st);
        }
        for t in self.new_threads.drain(..) {
            ps::record(body, ps::kind::THREAD, &t);
        }
        for (tid, v) in &per {
            ps::record(body, ps::kind::SPANS, &ps::spans_payload(*tid, v));
        }
        for (lane, lost) in drops {
            ps::record(body, ps::kind::DROP, &ps::drop_payload(lane, lost));
        }
    }

    /// Strings and lanes added since the last records (callers that intern after `rings`).
    pub fn flush_tables(&mut self, body: &mut Vec<u8>) {
        if let Some(st) = self.strings.take_new() {
            ps::record(body, ps::kind::STRINGS, &st);
        }
        for t in self.new_threads.drain(..) {
            ps::record(body, ps::kind::THREAD, &t);
        }
    }
}

/// The HELLO and CLOCK records a stream or recording starts with.
pub(crate) fn hello(body: &mut Vec<u8>) {
    let app = crate::APP.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let hello = ps::Hello { app, host: String::new(), pid: std::process::id() as u64, build: crate::jit::PROVENANCE.to_string(), device: String::new(), refresh_mhz: 0, flags: 1, start_mono: (ps::mono_ns() as i128 - crate::clock::wall_ns() as i128).max(0) as u64 };
    ps::record(body, ps::kind::HELLO, &hello.payload());
    clock(body);
}

pub(crate) fn clock(body: &mut Vec<u8>) {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    ps::record(body, ps::kind::CLOCK, &ps::clock_payload(ps::mono_ns(), now_ms));
}

pub(crate) fn serve(ch: &makepad_remote::Channel, args: &str) {
    let gpu_on = !args.split_whitespace().any(|a| a == "gpu=0");
    // backfill=1: the flight recorder's history first (default: from the attach on)
    let backfill = args.split_whitespace().any(|a| a == "backfill=1");
    let sampler = start_sampler(args);
    let mut enc = StreamEnc::new();
    let gpu_tid = 0xFFFFu32;
    let mut gpu_announced = false;
    let mut cursors: Vec<(&'static Ring, u64)> = rings().into_iter().map(|r| (r, if backfill { 0 } else { r.head.load(Acquire) })).collect();
    let mut jit_cursor = JIT.lock().unwrap_or_else(|e| e.into_inner()).end();
    let mut gpu_cursor = GPU.lock().unwrap_or_else(|e| e.into_inner()).end();
    let mut msg: Vec<u8> = ps::prelude().to_vec();
    hello(&mut msg);
    let mut fcur = crate::report::flightrec::Cursors::new(backfill);
    let mut last_clock = std::time::Instant::now();
    loop {
        // the run ended (the viewer connects to the next one), or the viewer closed the channel
        if crate::run_threads::ending() {
            return;
        }
        match ch.try_recv() {
            Err(false) | Ok(makepad_remote::Event::Closed(..)) => return,
            _ => {}
        }
        let mut body: Vec<u8> = Vec::new();
        // rings made since the last batch hold only records from then on
        let all = rings();
        for r in all.iter().skip(cursors.len()) {
            cursors.push((r, 0));
        }
        enc.rings(&mut cursors, 0, &mut body);
        // JIT installs
        let (jev, jlost) = JIT.lock().unwrap_or_else(|e| e.into_inner()).read(&mut jit_cursor);
        let mut jit = Vec::new();
        for e in jev {
            let tid = enc.known_tid(e.os_id).unwrap_or(0);
            let src = if e.src.is_empty() { 0 } else { enc.strings.id(&e.src) };
            jit.push(ps::JitRec { t: enc.map(e.t), tid, ev: e.ev, name: enc.strings.id(&e.name), tier: e.tier, origin: e.origin, a: e.a, b: e.b, src });
        }
        jit.sort_by_key(|e| e.t);
        let mut drops = Vec::new();
        if jlost > 0 {
            drops.push((0, jlost));
        }
        // GPU pass spans (raw clock already)
        let mut gpu = Vec::new();
        let labels = LABELS.read().unwrap_or_else(|e| e.into_inner());
        if gpu_on && *labels {
            let (gev, glost) = GPU.lock().unwrap_or_else(|e| e.into_inner()).read(&mut gpu_cursor);
            if glost > 0 {
                drops.push((gpu_tid, glost));
            }
            let mut g: Vec<(u64, u64, &'static str)> = gev;
            g.sort_by_key(|x| x.0);
            for (b, e, n) in g {
                let name = enc.strings.id(n);
                gpu.push(ps::SpanRec { kind: ps::span::BEGIN, t: b, name, a: 0 });
                gpu.push(ps::SpanRec { kind: ps::span::END, t: e.max(b), name, a: 0 });
            }
            if !gpu.is_empty() && !gpu_announced {
                gpu_announced = true;
                let sid = enc.strings.id("GPU");
                enc.new_threads.push(ps::thread_payload(gpu_tid, 0, 0, ps::role::GPU, sid));
            }
        }
        drop(labels);
        // CPU stack samples (hz=): per thread one SAMPLES batch; a thread without a lane gets one
        let mut samples: Vec<Vec<u8>> = Vec::new();
        if let Some(sm) = &sampler {
            let got: Vec<(u64, u64, Vec<crate::sample::XFrame>, u64)> = std::mem::take(&mut *sm.queue.lock().unwrap_or_else(|e| e.into_inner()));
            let mut per: Vec<(u32, Vec<ps::SampleRec>)> = Vec::new();
            for (os_id, t, frames, w) in got {
                let tid = enc.tid(os_id, 0);
                let rec = ps::SampleRec { t: enc.map(t), weight: if sm.ev == 0 { w * sm.ns_per } else { w }, frames: frames.iter().map(|f| (enc.strings.id(&f.name), tier_code(&f.tier))).collect() };
                match per.iter_mut().find(|x| x.0 == tid) {
                    Some(x) => x.1.push(rec),
                    None => per.push((tid, vec![rec])),
                }
            }
            for (tid, mut v) in per {
                v.sort_by_key(|r| r.t);
                samples.push(ps::samples_payload(tid, sm.ev, &v));
            }
        }
        // strings and lanes first (every id below refers to them), then data
        enc.flush_tables(&mut body);
        if !gpu.is_empty() {
            // GPU passes may overlap: a pass's begin / end pairs are written as nested-free
            // sequences (each pass closes before the next begins in the batch order)
            ps::record(&mut body, ps::kind::SPANS, &ps::spans_payload(gpu_tid, &gpu));
        }
        if !jit.is_empty() {
            ps::record(&mut body, ps::kind::JIT, &ps::jit_payload(&jit));
        }
        for p in &samples {
            ps::record(&mut body, ps::kind::SAMPLES, p);
        }
        for (lane, lost) in drops {
            ps::record(&mut body, ps::kind::DROP, &ps::drop_payload(lane, lost));
        }
        crate::report::flightrec::encode(&mut fcur, &mut enc, 0, &mut body);
        if last_clock.elapsed().as_secs() >= 10 {
            last_clock = std::time::Instant::now();
            clock(&mut body);
        }
        msg.extend_from_slice(&body);
        if !msg.is_empty() {
            if ch.send(std::mem::take(&mut msg)).is_err() {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
}
