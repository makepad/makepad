//! Streamed edits: file and module text applied as it arrives.

use super::*;

/// The restart entries by name (jit::loader_symbol).
pub fn restart_symbol(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"__relax_restart_supported" => __relax_restart_supported as *const () as usize,
        b"__relax_on_patch" => __relax_on_patch as *const () as usize,
        b"__relax_patched_files" => __relax_patched_files as *const () as usize,
        b"__relax_live_edit_enabled" => __relax_live_edit_enabled as *const () as usize,
        b"__relax_restart_requested" => __relax_restart_requested as *const () as usize,
        b"__relax_restart_reason" => __relax_restart_reason as *const () as usize,
        b"__relax_restored_state" => __relax_restored_state as *const () as usize,
        b"__relax_restart_saved_ms" => __relax_restart_saved_ms as *const () as usize,
        b"__relax_restart_now" => __relax_restart_now as *const () as usize,
        b"__relax_hot_load_failed" => __relax_hot_load_failed as *const () as usize,
        b"__relax_live_stream" => __relax_live_stream as *const () as usize,
        b"__relax_live_log" => __relax_live_log as *const () as usize,
        _ => return crate::inspect::engine_req::symbol(name),
    })
}

// Per-file stream state is serialized with feeds, including the watcher draining a pending
// prefix. Only the newest prefix is retained; no queue grows at token-stream frequency.
#[derive(Default)]
pub(super) struct StreamFile {
    pub(super) last: Option<Instant>,
    pub(super) pending: Option<Vec<u8>>,
    pub(super) text: Vec<u8>,
    pub(super) changed: Option<Instant>,
    pub(super) reported: bool,
    /// held by the program (std::relax Module::hold_stream): its feeds only keep the newest text
    /// pending, and the watcher neither feeds nor reports it until it is released
    pub(super) held: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum StreamTarget {
    Path(String),
    Module(u64),
}

pub(super) static STREAMS: relax_session::sync::Mutex<Vec<(usize, StreamTarget, StreamFile)>> = relax_session::sync::Mutex::new(Vec::new());

/// Told (under STREAMS) when the watcher's work on a stream may have ended: a drain, a stream's
/// end, the watcher's end ([`module_stream_settled`]).
pub(super) static STREAMS_SETTLED: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

impl StreamFile {
    /// The watcher has nothing left of it: its newest prefix fed, its stall reported.
    pub(super) fn settled(&self) -> bool {
        self.pending.is_none() && (self.reported || self.changed.is_none())
    }
}

pub(super) fn idle_outcome(file: Option<u32>, line: &str) -> Outcome {
    Outcome { failure: None, kept: 0, pending: false, rung: Rung::Patch, files: file.into_iter().collect(), lines: vec![line.to_string()], names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() }
}

pub(super) unsafe fn stream_file(up: *mut Unit, path: &str) -> Option<u32> {
    crate::owner::call(crate::owner::Class::Program, || {
        let prog = &(&*up).prog;
        prog.current_source_files(|p| p == path).get(path).copied()
    })
}

pub(super) unsafe fn target_file(up: *mut Unit, target: &StreamTarget) -> Option<(u32, String)> {
    match target {
        StreamTarget::Path(path) => stream_file(up, path).map(|f| (f, path.clone())),
        StreamTarget::Module(h) => crate::modules::stream_target(*h),
    }
}

pub(super) unsafe fn record_stream(up: *mut Unit, target: &StreamTarget, o: &Outcome) {
    if o.rung != Rung::Patch { return; }
    match target {
        StreamTarget::Module(h) => if let Some(&file) = o.files.first() { crate::modules::stream_applied(*h, file); },
        // (a streamed edit of a program file: the program hears of it as of a save)
        StreamTarget::Path(path) => if o.changed > 0 { patch_landed(std::iter::once(path.clone()), changed_items(up, o)); },
    }
}

/// The shared feed core takes a file index. Runtime modules never resolve a path via mods.
pub(super) unsafe fn feed_stream(up: *mut Unit, target: &StreamTarget, file: u32, path: &str, state: &mut StreamFile, text: Vec<u8>) -> Outcome {
    let seen = Instant::now();
    let mut o = apply_mode(up, vec![Edit { file, path: path.to_string(), src: text }], &[],
        2, matches!(target, StreamTarget::Module(_)));
    record_stream(up, target, &o);
    state.last = Some(Instant::now());
    if o.rung == Rung::Refuse {
        o.lines = vec!["incomplete: no item applied".to_string()];
    }
    log_edit(up, path, &[path.to_string()], &o, None, seen);
    o
}

pub(super) unsafe fn apply_stream_target(up: *mut Unit, target: StreamTarget, text: Vec<u8>) -> Outcome {
    let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((file, path)) = target_file(up, &target) else {
        let mut o = idle_outcome(None, "stream target is not loaded");
        o.rung = Rung::Refuse;
        return o;
    };
    let k = match streams.iter().position(|s| s.0 == up as usize && s.1 == target) {
        Some(k) => k,
        None => { streams.push((up as usize, target.clone(), StreamFile::default())); streams.len() - 1 }
    };
    let state = &mut streams[k].2;
    if state.text != text || state.changed.is_none() {
        state.changed = Some(Instant::now());
        state.reported = false;
        state.text = text.clone();
    }
    state.pending = Some(text);
    if state.held {
        let mut o = idle_outcome(None, "incomplete: the stream is held");
        o.pending = true;
        return o;
    }
    // the watcher drains a coalesced prefix and reports a stalled stream: it polls while one is open
    watch_events::kick();
    if state.last.is_some_and(|t| t.elapsed().as_millis() < 16) {
        let mut o = idle_outcome(None, "incomplete: awaiting coalesced prefix");
        o.pending = true;
        return o;
    }
    let text = state.pending.take().unwrap();
    feed_stream(up, &target, file, &path, state, text)
}

/// Feed the entire text so far for one loaded source file. Calls within 16 ms coalesce;
/// the next feed or the live watcher drains the newest pending prefix.
pub unsafe fn apply_stream(up: *mut Unit, path: &str, text: Vec<u8>) -> Outcome {
    let _z = crate::zone_alloc::compiler();
    let path = std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string());
    if let Err(error) = crate::native_macros::reload(&[(&path, Some(&text))], (&(*up).prog.session).runtime.profile) {
        let mut out = idle_outcome(None, &error); out.rung = Rung::Refuse; return out;
    }
    if crate::native_macros::owns_path(&path) { return idle_outcome(None, "native macro sources match the running compiler"); }
    apply_stream_target(up, StreamTarget::Path(path), text)
}

pub(crate) unsafe fn apply_module_stream(up: *mut Unit, h: u64, text: Vec<u8>) -> Outcome {
    apply_stream_target(up, StreamTarget::Module(h), text)
}

/// Serialize final replacement with watcher drains; no queued prefix can overwrite it.
pub(crate) unsafe fn finish_module_stream(up: *mut Unit, h: u64, text: Vec<u8>) -> Option<Outcome> {
    let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    streams.retain(|s| !(s.0 == up as usize && s.1 == StreamTarget::Module(h)));
    STREAMS_SETTLED.notify_all();
    let (file, path) = crate::modules::stream_target(h)?;
    let o = apply_full(up, vec![Edit { file, path, src: text }]);
    record_stream(up, &StreamTarget::Module(h), &o);
    Some(o)
}

pub(crate) fn forget_module_stream(up: *mut Unit, h: u64) {
    STREAMS.lock().unwrap_or_else(|e| e.into_inner()).retain(|s| !(s.0 == up as usize && s.1 == StreamTarget::Module(h)));
    STREAMS_SETTLED.notify_all();
}

/// Holds (`on`) or releases module `h`'s stream (std::relax Module::hold_stream). A release with a
/// pending text wakes the watcher, which feeds it. False: the module is not loaded.
pub(crate) fn hold_module_stream(up: *mut Unit, h: u64, on: bool) -> bool {
    let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    if crate::modules::stream_target(h).is_none() {
        return false;
    }
    let target = StreamTarget::Module(h);
    match streams.iter_mut().find(|s| s.0 == up as usize && s.1 == target) {
        Some(s) => s.2.held = on,
        // (a release of a stream that ended -- finish_stream, unload -- has nothing to release)
        None if on => streams.push((up as usize, target, StreamFile { held: true, ..StreamFile::default() })),
        None => {}
    }
    if !on {
        watch_events::kick();
    }
    true
}

/// Waits until the live watcher has nothing left of module `h`'s stream (std::relax
/// Module::stream_settled): the newest coalesced prefix fed and, once its text stopped changing,
/// the stall pass made (drain_streams). No stream open: at once. Err when nothing would settle
/// it: no live watcher runs (or it ended), or the module was unloaded meanwhile.
pub(crate) fn module_stream_settled(up: *mut Unit, h: u64) -> Result<(), String> {
    let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let mine = streams.iter().find(|s| s.0 == up as usize && s.1 == StreamTarget::Module(h));
        if mine.is_none_or(|s| s.2.settled()) {
            return Ok(());
        }
        if mine.is_some_and(|s| s.2.held) {
            return Err("the stream is held (Module::hold_stream): nothing applies it until the hold is released".to_string());
        }
        if crate::modules::stream_target(h).is_none() {
            return Err("the module was unloaded".to_string());
        }
        if !crate::run::live_session() || WATCH_GONE.load(std::sync::atomic::Ordering::Acquire) {
            return Err("no live watcher runs (a run without a live session): nothing feeds the stream's pending prefix; feed it again instead".to_string());
        }
        streams = STREAMS_SETTLED.wait(streams).unwrap_or_else(|e| e.into_inner());
    }
}

/// A stream of `up` has a coalesced prefix to feed or a stall still to report (drain_streams
/// has work in the next rounds).
pub(super) fn streams_busy(up: *mut Unit) -> bool {
    STREAMS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|s| s.0 == up as usize && !s.2.held && !s.2.settled())
}

pub(super) unsafe fn drain_streams(up: *mut Unit) {
    let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    // a stream this drain fed or reported: module_stream_settled's waiters look again
    let mut worked = false;
    for (_, target, s) in streams.iter_mut().filter(|s| s.0 == up as usize && !s.2.held) {
        let Some((file, path)) = target_file(up, target) else { continue };
        if s.pending.is_some() && s.last.is_none_or(|t| t.elapsed().as_millis() >= 16) {
            let text = s.pending.take().unwrap();
            feed_stream(up, target, file, &path, s, text);
            worked = true;
        }
        // a stall: a second since the text last changed and since its last feed ended (a feed's
        // compile, slow on a loaded machine, is the JIT's time, not the stream standing still)
        if !s.reported && s.changed.is_some_and(|t| t.elapsed().as_secs_f64() >= 1.0) && s.last.is_none_or(|t| t.elapsed().as_secs_f64() >= 1.0) {
            s.reported = true;
            worked = true;
            if let Some((file, path)) = target_file(up, target) {
                let seen = Instant::now();
                let (parsed, composed) = crate::owner::call(crate::owner::Class::Program, || {
                    let parsed = (&*up).prog.parse_version(file, &path, s.text.clone());
                    // A stall is diagnostic, not an instruction to delete the unstreamed tail.
                    let composed = if parsed.is_ok() && (path.ends_with(".rs") || matches!(target, StreamTarget::Module(_))) {
                        compose_partial(&(&*up).prog, file, &s.text).map(|r| r.0)
                    } else { Some(s.text.clone()) };
                    (parsed, composed)
                });
                if let Err(error) = parsed {
                    let mut o = idle_outcome(Some(file), &error);
                    o.rung = Rung::Refuse;
                    log_edit(up, &path, std::slice::from_ref(&path), &o, None, seen);
                    eprintln!("relax live: {}", error);
                } else if let Some(src) = composed {
                    let o = apply_mode(up, vec![Edit { file, path: path.clone(), src }], &[], 0, matches!(target, StreamTarget::Module(_)));
                    record_stream(up, target, &o);
                    if o.rung != Rung::Patch {
                        log_edit(up, &path, std::slice::from_ref(&path), &o, None, seen);
                        for line in &o.lines { eprintln!("relax live: {}: {}", path, line); }
                    }
                }
            }
        }
    }
    if worked {
        STREAMS_SETTLED.notify_all();
    }
}

pub extern "C" fn __relax_live_stream(p: *const u8, n: usize, t: *const u8, len: usize) -> u32 {
    crate::jit::host_boundary("__relax_live_stream", move || {
        if p.is_null() || t.is_null() { return 3; }
        unsafe {
            if jit::cur_unit().is_null() { return 3; }
            let Ok(path) = std::str::from_utf8(std::slice::from_raw_parts(p, n)) else { return 3; };
            let o = apply_stream(jit::cur_unit(), path, std::slice::from_raw_parts(t, len).to_vec());
            match o.rung {
                Rung::Patch if o.changed == 0 && o.lines.iter().any(|l| l.starts_with("incomplete:")) => 1,
                Rung::Patch => 0,
                Rung::Restart => 2,
                Rung::Refuse if o.lines.iter().any(|l| l.starts_with("incomplete:")) => 1,
                Rung::Refuse => 3,
            }
        }
    })
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&STREAMS, relax_session::sync::Mutex::new(Vec::new()));
}
