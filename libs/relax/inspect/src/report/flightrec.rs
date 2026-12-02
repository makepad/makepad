//! Flight recordings (`.mkpf`) and `rec`: the encoding of the recorder's rings (relax_compiler::inspect::flightrec fills them).

use relax_compiler::inspect::flightrec::*;
use makepad_prof_stream as ps;
use relax_session::sync::Mutex;
use std::sync::atomic::Ordering::{Relaxed, Release};

/// automatic recordings kept in the folder (older `auto-` files are removed)
pub(crate) const AUTO_KEEP: usize = 12;

pub(crate) static DUMPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Per-reader positions in the rings (a live viewer keeps one; a recording starts from 0).
pub(crate) struct Cursors {
    ev: u64,
    app_ev: u64,
    input: u64,
    jit: u64,
    /// the JIT installs ring's head at the attach: only those before it are sent (a backfill's
    /// history). From the attach on each install reaches the stream once, as the viewer's own
    /// record (pstream::jit_install, with its source line): sent from the ring too, every
    /// install of a live recording counted twice, half of them as replacing the other half.
    jit_end: u64,
    frames: u64,
    samples: u64,
    counters: u64,
    /// the last FRAME written: (frame number, its t0 on the stream clock)
    prev_frame: Option<(u64, u64)>,
    /// the run's start (args, cwd, environment) was sent
    run_sent: bool,
}

impl Cursors {
    /// From the rings' start (`backfill`), else from now on.
    pub fn new(backfill: bool) -> Cursors {
        if backfill {
            return Cursors { ev: 0, app_ev: 0, input: 0, jit: 0, jit_end: jits().fill().0, frames: 0, samples: 0, counters: 0, prev_frame: None, run_sent: false };
        }
        Cursors {
            ev: events().fill().0,
            app_ev: app_events().fill().0,
            input: inputs().fill().0,
            jit: jits().fill().0,
            jit_end: jits().fill().0,
            frames: frames().fill().0,
            samples: u64::MAX,
            counters: u64::MAX,
            prev_frame: None,
            run_sent: false,
        }
    }
}

/// The recorder's records from `cur` on (and at or after `min_t`, the rings' clock): FRAME,
/// JIT, EVENT, INPUT, SAMPLES, COUNTERS and DROP records appended to `body`.
pub(crate) fn encode(cur: &mut Cursors, enc: &mut crate::report::pstream::StreamEnc, min_t: u64, body: &mut Vec<u8>) {
    if !on() {
        return;
    }
    let mut out = Vec::new();
    let mut lost_total = 0;
    // frames
    let mut fr: Vec<(u64, Fr)> = Vec::new();
    let (c, lost) = frames().read(cur.frames, &mut |n, f| {
        if f.t0 >= min_t {
            fr.push((n, f));
        }
    });
    cur.frames = c;
    lost_total += lost;
    for (n, f) in fr {
        let t0 = enc.map(f.t0);
        let mut e = ps::Enc::default();
        let (pn, pt) = cur.prev_frame.unwrap_or((0, 0));
        // frame numbers count from the run's first frame (frame n is F<n+1>)
        e.u(n + 1 - pn.min(n + 1)).d(t0, pt).u(f.t1.saturating_sub(f.t0)).u(0).u(0).u(0);
        e.u(f.idle).u(f.compile_ns).u(f.compiles as u64).u(f.wait_ns).u(f.owner_ns).u(f.waits as u64).u(f.cwait_ns).u(f.cowner_ns);
        cur.prev_frame = Some((n + 1, t0));
        ps::record(&mut out, ps::kind::FRAME, &e.0);
    }
    // JIT installs (names from the code tables, read now)
    let mut jit = Vec::new();
    let end = cur.jit_end;
    if cur.jit < end {
        let (c, lost) = jits().read(cur.jit, &mut |n, j| {
            if n < end && j.t >= min_t {
                jit.push(j);
            }
        });
        cur.jit = c;
        lost_total += lost;
    }
    let mut jrecs = Vec::with_capacity(jit.len());
    for j in jit {
        let tid = enc.known_tid(j.os_id).unwrap_or(0);
        let name = crate::jit::slot_name(j.id).unwrap_or_else(|| format!("slot {}", j.id));
        jrecs.push(ps::JitRec { t: enc.map(j.t), tid, ev: ps::jit::INSTALL, name: enc.strings.id(&name), tier: j.tier, origin: j.origin, a: j.len as u64, b: j.id as u64, src: 0 });
    }
    // events
    let mut evs: Vec<Ev> = Vec::new();
    let (c, lost) = events().read(cur.ev, &mut |_, e| {
        if e.t >= min_t {
            evs.push(e);
        }
    });
    cur.ev = c;
    lost_total += lost;
    let (c, lost) = app_events().read(cur.app_ev, &mut |_, e| {
        if e.t >= min_t {
            evs.push(e);
        }
    });
    cur.app_ev = c;
    lost_total += lost;
    // how the run started (whole strings, separated by U+001F): a replay starts it the same way
    let mut run_evs: Vec<(&'static str, String)> = Vec::new();
    if !cur.run_sent {
        cur.run_sent = true;
        if let Some((args, cwd, env)) = RUN.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            run_evs = vec![("run.args", args), ("run.cwd", cwd), ("run.env", env), ("run.home", crate::gitstore::relax_home().display().to_string())];
            // where the session's code came from, as of this recording (warm-cache outcomes)
            run_evs.push(("jit.cache", crate::cache::warm_summary()));
        }
    }
    let mut ev_payload = None;
    if !evs.is_empty() || !run_evs.is_empty() {
        evs.sort_by_key(|e| e.t);
        let mut e = ps::Enc::default();
        let base = enc.map(evs.first().map_or(crate::clock::wall_ns(), |x| x.t));
        e.u((evs.len() + run_evs.len()) as u64).u(base);
        let mut prev = base;
        for (cat, text) in &run_evs {
            let cat = enc.strings.id(cat);
            e.d(base, prev).u(0).u(cat as u64).u(0).u(0).s(text);
            prev = base;
        }
        for x in &evs {
            let t = enc.map(x.t);
            let tid = enc.tid(x.os_id, 0);
            let cat = enc.strings.id(text_of(&x.cat, x.cat_len));
            e.d(t, prev).u(tid as u64).u(cat as u64).u(x.a).u(x.b).s(text_of(&x.text, x.len));
            prev = t;
        }
        ev_payload = Some(e.0);
    }
    // input
    let mut ins: Vec<In> = Vec::new();
    let (c, lost) = inputs().read(cur.input, &mut |_, i| {
        if i.t >= min_t {
            ins.push(i);
        }
    });
    cur.input = c;
    lost_total += lost;
    let mut in_payload = None;
    if !ins.is_empty() {
        let mut e = ps::Enc::default();
        let base = enc.map(ins[0].t);
        e.u(ins.len() as u64).u(base);
        let mut prev = base;
        for x in &ins {
            let t = enc.map(x.t);
            e.d(t, prev).u(x.frame).u(x.flags as u64).s(text_of(&x.text, x.len as u16));
            prev = t;
        }
        in_payload = Some(e.0);
    }
    // stall samples (a live viewer's start: none of the earlier ones)
    let raw: Vec<RawSample> = {
        let log = SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
        if cur.samples == u64::MAX {
            cur.samples = log.base + log.v.len() as u64;
        }
        log.read(&mut cur.samples).into_iter().filter(|s| s.t >= min_t).collect()
    };
    let mut samples = Vec::new();
    if !raw.is_empty() {
        let run = crate::sample::Run {
            samples: raw.into_iter().map(|s| crate::sample::Sample { os_id: s.os_id, frames: s.pcs, weight: s.w, t: s.t, on_cpu: true }).collect(),
            threads: Vec::new(),
            secs: 0.0,
            hz: 200,
            lost: 0,
            notes: Vec::new(),
            ev: crate::sample::Ev::Cpu,
        };
        let mut partial = Vec::new();
        let mut per: Vec<(u32, Vec<ps::SampleRec>)> = Vec::new();
        for (os_id, t, fr, w) in crate::sample::expand(&run, &mut partial) {
            let tid = enc.tid(os_id, 0);
            let rec = ps::SampleRec { t: enc.map(t), weight: w * 5_000_000, frames: fr.iter().map(|f| (enc.strings.id(&f.name), crate::report::pstream::tier_code(&f.tier))).collect() };
            match per.iter_mut().find(|x| x.0 == tid) {
                Some(x) => x.1.push(rec),
                None => per.push((tid, vec![rec])),
            }
        }
        for (tid, mut v) in per {
            v.sort_by_key(|r| r.t);
            samples.push(ps::samples_payload(tid, 0, &v));
        }
    }
    // memory counters
    let cs: Vec<(u64, &'static str, i64)> = {
        let log = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        if cur.counters == u64::MAX {
            cur.counters = log.base + log.v.len() as u64;
        }
        let mut c = cur.counters;
        let v = log.read(&mut c).into_iter().filter(|x| x.0 >= min_t).collect();
        cur.counters = c;
        v
    };
    let crecs: Vec<ps::CounterRec> = cs.iter().map(|(t, n, v)| ps::CounterRec { t: enc.map(*t), tid: 0, counter: enc.strings.id(n), value: *v }).collect();
    // tables first, then the records that name them
    enc.flush_tables(body);
    body.extend_from_slice(&out);
    if !jrecs.is_empty() {
        ps::record(body, ps::kind::JIT, &ps::jit_payload(&jrecs));
    }
    if let Some(p) = ev_payload {
        ps::record(body, ps::kind::EVENT, &p);
    }
    if let Some(p) = in_payload {
        ps::record(body, ps::kind::INPUT, &p);
    }
    for p in &samples {
        ps::record(body, ps::kind::SAMPLES, p);
    }
    if !crecs.is_empty() {
        ps::record(body, ps::kind::COUNTERS, &ps::counters_payload(&crecs));
    }
    if lost_total > 0 && min_t == 0 && cur.prev_frame.is_some() {
        ps::record(body, ps::kind::DROP, &ps::drop_payload(0, lost_total));
    }
}

/// The recording of the last `last_ns` (0: everything the rings hold) as `.mkpf` bytes.
/// `name_samples`: name the stall samples' JIT frames (asks the owner; not in a fault).
pub(crate) fn snapshot(last_ns: u64, name_samples: bool) -> Vec<u8> {
    let _k = crate::zone_alloc::kept();
    let mut body = ps::prelude().to_vec();
    crate::report::pstream::hello(&mut body);
    let now = crate::clock::wall_ns();
    let min_t = if last_ns == 0 { 0 } else { now.saturating_sub(last_ns) };
    let mut enc = crate::report::pstream::StreamEnc::new();
    let mut cursors: Vec<_> = crate::pstream::rings().into_iter().map(|r| (r, 0u64)).collect();
    enc.rings(&mut cursors, min_t.max(1), &mut body);
    let mut cur = Cursors::new(true);
    if !name_samples {
        cur.samples = u64::MAX - 1; // past every sample
    }
    encode(&mut cur, &mut enc, min_t.max(1), &mut body);
    body
}

/// The folder recordings go to: <makepad run home>/flightrec.
pub(crate) fn folder() -> std::path::PathBuf {
    crate::gitstore::relax_home().join("flightrec")
}

/// Writes a recording of the last `last_ns` to `path` (default: the folder, named by app, pid,
/// time and why). Returns the path and its size.
pub(crate) fn save(last_ns: u64, why: Why, path: Option<&str>, name_samples: bool) -> Result<(std::path::PathBuf, usize), String> {
    let bytes = snapshot(last_ns, name_samples);
    let auto = why != Why::Asked;
    let path = match path {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let dir = folder();
            std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
            let app = crate::APP.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let app: String = app.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let name = format!("{}{}-{}-{}-{}.mkpf", if auto { "auto-" } else { "" }, app, std::process::id(), stamp(secs), if auto { why.name() } else { "saved" });
            if auto {
                prune(&dir);
            }
            dir.join(name)
        }
    };
    std::fs::write(&path, &bytes).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    let _k = crate::zone_alloc::kept();
    DUMPS.lock().unwrap_or_else(|e| e.into_inner()).push(path.display().to_string());
    Ok((path, bytes.len()))
}

/// Keeps the newest AUTO_KEEP - 1 automatic recordings of the folder (before a new one).
pub(crate) fn prune(dir: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut autos: Vec<(std::time::SystemTime, std::path::PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("auto-") && e.file_name().to_string_lossy().ends_with(".mkpf"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if autos.len() < AUTO_KEEP {
        return;
    }
    autos.sort_unstable();
    let extra = autos.len() + 1 - AUTO_KEEP;
    for (_, p) in autos.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

/// `YYYYMMDD-HHMMSS` (UTC) of unix seconds.
pub(crate) fn stamp(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // civil from days (proleptic Gregorian)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `last=60s|5m|500ms|all` -> ns (0: all).
pub(crate) fn parse_last(v: &str) -> Result<u64, String> {
    if v == "all" {
        return Ok(0);
    }
    let (num, mul) = if let Some(n) = v.strip_suffix("ms") {
        (n, 1e6)
    } else if let Some(n) = v.strip_suffix('s') {
        (n, 1e9)
    } else if let Some(n) = v.strip_suffix('m') {
        (n, 60e9)
    } else {
        (v, 1e9)
    };
    num.parse::<f64>().map(|x| (x * mul) as u64).map_err(|_| format!("last={v}: a time like 60s, 5m, 500ms or all"))
}

pub(crate) fn mb(b: usize) -> String {
    format!("{:.1}", b as f64 / (1 << 20) as f64)
}

/// `rec [status] | save [last=60s] [path=<file>] | mark <text> | on | off`.
pub(crate) fn cmd(req: &crate::Req, out: &mut crate::Out) {
    match req.pos.first().map(String::as_str).unwrap_or("status") {
        "status" => status(out),
        "save" => {
            if !on() {
                return out.err("the flight recorder is off (RELAX_FLIGHTREC=0, or `rec on`)");
            }
            let last = match req.get("last").map(parse_last).unwrap_or(Ok(DUMP_LAST_NS)) {
                Ok(v) => v,
                Err(e) => return out.err(&e),
            };
            match save(last, Why::Asked, req.get("path"), true) {
                Ok((path, n)) => {
                    let p = path.display().to_string();
                    let span = if last == 0 { "everything the recorder holds".to_string() } else { format!("the last {:.0} s", last as f64 / 1e9) };
                    out.line(&format!("recorded {}: {} ({} MB)", span, p, mb(n)));
                    out.line(&format!("more: {tool} inspect file={p} pf brief  {tool} inspect file={p} pf hitches  {tool} inspect file={p} pf events  {tool} inspect file={p} rec replay", tool = crate::tool_name()));
                }
                Err(e) => out.err(&e),
            }
        }
        "mark" => {
            let text = req.pos[1..].join(" ");
            event("mark", &text, 0, 0);
            out.line(&format!("marked: {text}"));
        }
        "on" => {
            if !on() {
                ON.store(true, Release);
                if THREAD.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                    init();
                }
                crate::timeline::flag_update();
            }
            status(out);
        }
        "off" => {
            ON.store(false, Release);
            crate::timeline::flag_update();
            out.line("the flight recorder is off (its rings keep what they hold; `rec on` resumes)");
        }
        "replay" => out.err(&format!("rec replay is run by the client: {tool} inspect file=<x.mkpf> rec replay [until=<s>]", tool = crate::tool_name())),
        w => out.err(&format!("rec {w}? rec [status] | save [last=60s|5m|all] [path=<file>] | mark <text> | on | off")),
    }
}

pub(crate) fn status(out: &mut crate::Out) {
    let (ring_bytes, rings) = crate::pstream::ring_stats();
    let fixed = events().bytes() + app_events().bytes() + inputs().bytes() + jits().bytes() + frames().bytes();
    let now = crate::clock::wall_ns();
    // how far back the UI thread's and the owner's lanes reach
    let mut reach: Vec<(String, f64, u64)> = Vec::new();
    for r in crate::pstream::rings() {
        let mut oldest = u64::MAX;
        let mut n = 0u64;
        let mut who = (0u64, 0u64);
        crate::pstream::read_ring(r, 0, &mut |os, h, x| {
            oldest = oldest.min(x.t());
            n += 1;
            who = (os, h);
        });
        if n == 0 {
            continue;
        }
        let name = if who.1 != 0 && who.1 == crate::jit::MAIN_TID.load(Relaxed) {
            "main".to_string()
        } else if who.1 != 0 && who.1 == crate::owner::owner_tid() {
            "owner".to_string()
        } else {
            continue;
        };
        reach.push((name, now.saturating_sub(oldest) as f64 / 1e9, n));
    }
    let fill = |f: (u64, u64)| format!("{}/{}", f.0.min(f.1), f.1);
    out.line(&format!(
        "flight recorder {}: {} MB in {} thread rings + {} MB fixed; {} automatic recording(s) this run",
        if on() { "on" } else { "off" },
        mb(ring_bytes),
        rings,
        mb(fixed),
        DUMPS.lock().unwrap_or_else(|e| e.into_inner()).len()
    ));
    out.line("| ring | reaches back s | records |");
    out.line("|---|---|---|");
    for (n, s, c) in &reach {
        out.line(&format!("| {} | {:.0} | {} |", n, s, c));
    }
    // how far back a fixed ring reaches: its oldest entry kept
    fn oldest<T: Copy>(s: &Slots<T>, t: impl Fn(&T) -> u64) -> u64 {
        let mut o = u64::MAX;
        let (head, len) = s.fill();
        let _ = s.read(head.saturating_sub(len), &mut |_, x| o = o.min(t(&x)));
        o
    }
    let back = |o: u64| if o == u64::MAX { String::new() } else { format!("{:.0}", now.saturating_sub(o) as f64 / 1e9) };
    out.line(&format!("| events | {} | {} |", back(oldest(events(), |e| e.t)), fill(events().fill())));
    out.line(&format!("| app marks | {} | {} |", back(oldest(app_events(), |e| e.t)), fill(app_events().fill())));
    out.line(&format!("| input | {} | {} |", back(oldest(inputs(), |e| e.t)), fill(inputs().fill())));
    out.line(&format!("| JIT installs | {} | {} |", back(oldest(jits(), |e| e.t)), fill(jits().fill())));
    out.line(&format!("| frames | {} | {} |", back(oldest(frames(), |e| e.t0)), fill(frames().fill())));
    let elided: u64 = crate::pstream::rings().iter().map(|r| r.elided.load(Relaxed)).sum();
    if elided > 0 {
        out.line(&format!("note: {} spans under {} µs with nothing inside were not kept (RELAX_FLIGHTREC_ELIDE_US)", elided, crate::pstream::elide_us()));
    }
    let no_ring = crate::pstream::NO_RING.load(Relaxed);
    if no_ring > 0 {
        out.line(&format!("note: {} threads found no ring (the {} MB cap)", no_ring, crate::pstream::RINGS_MAX_BYTES >> 20));
    }
    out.line(&format!("note: automatic recordings on a hitch over {} ms, a panic and a fatal fault go to {}", DUMP_MS.load(Relaxed), folder().display()));
    for d in DUMPS.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take(5) {
        out.line(&format!("recorded: {d}"));
    }
    out.line("more: rec save last=60s  rec save last=all");
}
