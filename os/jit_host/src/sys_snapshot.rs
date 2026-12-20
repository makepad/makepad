//! Read-only system, core, thread, and Relax domain telemetry host C-ABI exports
//! (`mkp_sys_snapshot`, `mkp_sys_domain_threads`) consumed by `apps/apps/terminal` and `apps/apps/task`.
//!
//! Reads kernel PAL v16 atomic telemetry (`sys_telemetry`, `cpu_core_stats`, `thread_list_stats`),
//! Relax domain metadata (`domain::list` / `domain::info`), live HUD/JIT counters, and O3 prewarm
//! state into compact JSON (wire version `1`).

use makepad_os_core::abi::{PalCoreStat, PalSysTelemetry, PalThreadStat};
use makepad_os_core::jit_hud::HudLiveMetrics;
use relax_compiler::domain::{DomainInfo, DomainState};
use std::fmt::Write as _;

const WIRE_VERSION: u64 = 1;
const MAX_CORES_CAP: usize = 256;
const MAX_THREADS_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, Default)]
pub struct JitCounters {
    pub compiled_fns: u64,
    pub o2_done: u64,
    pub o3_done: u64,
    pub o3b_done: u64,
    pub o3b_eligible: u64,
    pub ahead_o3: u64,
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_opt_i64(out: &mut String, v: Option<i64>) {
    match v {
        Some(n) => { let _ = write!(out, "{n}"); }
        None => out.push_str("null"),
    }
}

fn push_opt_u64(out: &mut String, v: Option<u64>) {
    match v {
        Some(n) => { let _ = write!(out, "{n}"); }
        None => out.push_str("null"),
    }
}

fn push_f64(out: &mut String, v: f64) {
    if v.is_finite() {
        let _ = write!(out, "{v:.3}");
    } else {
        out.push_str("0");
    }
}

fn write_sys(out: &mut String, sys: &PalSysTelemetry, store_free_bytes: Option<u64>) {
    let _ = write!(
        out,
        "{{\"cpu_count\":{},\"uptime_ns\":{},\"total_ram_bytes\":{},\"free_ram_bytes\":{},\
         \"store_read_bytes\":{},\"store_write_bytes\":{},\"store_read_ops\":{},\"store_write_ops\":{},\
         \"net_rx_bytes\":{},\"net_tx_bytes\":{},\"pkg_temp_mc\":",
        sys.cpu_count,
        sys.uptime_ns,
        sys.total_ram_bytes,
        sys.free_ram_bytes,
        sys.store_read_bytes,
        sys.store_write_bytes,
        sys.store_read_ops,
        sys.store_write_ops,
        sys.net_rx_bytes,
        sys.net_tx_bytes,
    );
    push_opt_i64(out, (sys.pkg_temp_mc != i32::MIN).then_some(i64::from(sys.pkg_temp_mc)));
    out.push_str(",\"fan_rpm\":");
    push_opt_u64(out, (sys.fan_rpm != 0).then_some(u64::from(sys.fan_rpm)));
    out.push_str(",\"gpu_busy_pct_x10\":");
    push_opt_i64(out, (sys.gpu_busy_pct_x10 >= 0).then_some(i64::from(sys.gpu_busy_pct_x10)));
    out.push_str(",\"store_free_bytes\":");
    push_opt_u64(out, store_free_bytes);
    out.push('}');
}

fn write_core(out: &mut String, c: &PalCoreStat) {
    let _ = write!(
        out,
        "{{\"core_id\":{},\"phys_core_id\":{},\"core_class\":{},\"online\":{},\"arch_tag\":{},\
         \"freq_mhz\":{},\"temp_mc\":",
        c.core_id,
        c.phys_core_id,
        c.core_class,
        c.online != 0,
        c.arch_tag,
        c.freq_mhz,
    );
    push_opt_i64(out, (c.temp_mc != i32::MIN).then_some(i64::from(c.temp_mc)));
    let _ = write!(
        out,
        ",\"busy_ns\":{},\"idle_ns\":{},\"ctx_switches\":{},\"current_tid\":{}}}",
        c.busy_ns, c.idle_ns, c.ctx_switches, c.current_tid
    );
}

fn write_thread(out: &mut String, t: &PalThreadStat) {
    let _ = write!(
        out,
        "{{\"tid\":{},\"cpu_ns\":{},\"stack_committed_bytes\":{},\"core_id\":",
        t.tid, t.cpu_ns, t.stack_committed_bytes
    );
    push_opt_u64(out, (t.core_id != u32::MAX).then_some(u64::from(t.core_id)));
    let _ = write!(
        out,
        ",\"state\":{},\"core_class\":{},\"is_rt\":{},\"prio\":{},\"name\":",
        t.state,
        t.core_class,
        t.is_rt != 0,
        t.prio
    );
    let name = String::from_utf8_lossy(t.name_bytes());
    push_json_str(out, &name);
    out.push('}');
}

fn domain_state_wire(state: &DomainState) -> (&'static str, String) {
    match state {
        DomainState::Compiling(phase) => ("compiling", phase.clone()),
        DomainState::Running => ("running", String::new()),
        DomainState::Crashed(msg) => ("crashed", msg.clone()),
        DomainState::Exited(code) => ("exited", code.to_string()),
        DomainState::Stopped => ("stopped", String::new()),
    }
}

fn write_domain(out: &mut String, d: &DomainInfo, uptime_ms: u64) {
    let (state, detail) = domain_state_wire(&d.state);
    let _ = write!(out, "{{\"id\":{},\"package\":", d.id);
    push_json_str(out, &d.package);
    out.push_str(",\"parent\":");
    push_opt_u64(out, d.parent.map(u64::from));
    out.push_str(",\"state\":");
    push_json_str(out, state);
    out.push_str(",\"state_detail\":");
    push_json_str(out, &detail);
    let _ = write!(out, ",\"threads\":{},\"thread_tids\":[", d.threads);
    for (i, tid) in d.thread_tids.iter().enumerate() {
        if i != 0 { out.push(','); }
        let _ = write!(out, "{tid}");
    }
    out.push_str("],\"thread_names\":[");
    for (i, name) in d.thread_names.iter().enumerate() {
        if i != 0 { out.push(','); }
        push_json_str(out, name);
    }
    let started_ms = uptime_ms.saturating_sub(d.started_elapsed_ms);
    let _ = write!(
        out,
        "],\"arena_in_use\":{},\"arena_committed\":{},\"arena_reserved\":{},\
         \"arena_small\":{},\"arena_live\":{},\"arena_large\":{},\"static_committed\":{},\
         \"first_frame_ms\":",
        d.arena_in_use,
        d.arena_committed,
        d.arena_reserved,
        d.arena_detail.0,
        d.arena_detail.1,
        d.arena_detail.2,
        d.static_committed,
    );
    match d.first_frame_ms {
        Some(ms) if ms.is_finite() => push_f64(out, ms),
        _ => out.push_str("null"),
    }
    out.push_str(",\"resolve_ms\":");
    push_f64(out, d.resolve_ms);
    out.push_str(",\"load_ms\":");
    push_f64(out, d.load_ms);
    let _ = write!(
        out,
        ",\"crates\":{},\"reused\":{},\"loaded\":{},\"started_ms\":{}}}",
        d.crates, d.reused, d.loaded, started_ms
    );
}

/// Formats a complete `mkp_sys_snapshot` wire-v1 JSON payload.
pub fn format_snapshot_json(
    sys: &PalSysTelemetry,
    store_free_bytes: Option<u64>,
    cores: &[PalCoreStat],
    threads: &[PalThreadStat],
    domains: &[DomainInfo],
    hud: &HudLiveMetrics,
    jit: &JitCounters,
    prewarm_json: Option<&str>,
) -> String {
    let uptime_ms = sys.uptime_ns / 1_000_000;
    let mut out = String::with_capacity(4096);
    let _ = write!(out, "{{\"v\":{WIRE_VERSION},\"sys\":");
    write_sys(&mut out, sys, store_free_bytes);
    out.push_str(",\"cores\":[");
    for (i, c) in cores.iter().enumerate() {
        if i != 0 { out.push(','); }
        write_core(&mut out, c);
    }
    out.push_str("],\"threads\":[");
    for (i, t) in threads.iter().enumerate() {
        if i != 0 { out.push(','); }
        write_thread(&mut out, t);
    }
    out.push_str("],\"domains\":[");
    for (i, d) in domains.iter().enumerate() {
        if i != 0 { out.push(','); }
        write_domain(&mut out, d, uptime_ms);
    }
    out.push_str("],\"hud\":{\"fps\":");
    push_opt_u64(&mut out, (hud.fps != 0).then_some(u64::from(hud.fps)));
    out.push_str(",\"p95_ms_x10\":");
    push_opt_u64(&mut out, (hud.p95_ms_x10 != 0).then_some(u64::from(hud.p95_ms_x10)));
    let _ = write!(out, ",\"ui_on_big\":{},\"ui_core_id\":", hud.ui_on_big);
    push_opt_u64(&mut out, hud.ui_core_valid.then_some(u64::from(hud.ui_core_id)));
    let _ = write!(
        out,
        ",\"jit_enabled\":{}}},\"jit\":{{\"compiled_fns\":{},\"o2_done\":{},\"o3_done\":{},\
         \"o3b_done\":{},\"o3b_eligible\":{},\"ahead_o3\":{}}},\"prewarm\":",
        hud.jit_enabled,
        jit.compiled_fns,
        jit.o2_done,
        jit.o3_done,
        jit.o3b_done,
        jit.o3b_eligible,
        jit.ahead_o3,
    );
    match prewarm_json {
        Some(json) => out.push_str(json),
        None => out.push_str("null"),
    }
    out.push('}');
    out
}

/// Formats a `mkp_sys_domain_threads` wire-v1 JSON payload for one domain.
pub fn format_domain_threads_json(
    domain: &DomainInfo,
    uptime_ns: u64,
    all_threads: &[PalThreadStat],
) -> String {
    let uptime_ms = uptime_ns / 1_000_000;
    let mut out = String::with_capacity(1024);
    let _ = write!(out, "{{\"v\":{WIRE_VERSION},\"domain\":");
    write_domain(&mut out, domain, uptime_ms);
    out.push_str(",\"threads\":[");
    let mut first = true;
    for t in all_threads {
        if domain.thread_tids.contains(&t.tid) {
            if !first { out.push(','); }
            first = false;
            write_thread(&mut out, t);
        }
    }
    out.push_str("]}");
    out
}

#[cfg(not(test))]
mod resident {
    use super::*;
    use crate::{o3_prewarm, perf_telemetry, std_shim as shim, KernelPalTable};
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;

    const ENOENT: i64 = 2;
    const ENODEV: i64 = 19;
    const EINVAL: i64 = 22;
    const ENOSPC: i64 = 28;

    static TELEMETRY_PAL: OnceLock<&'static KernelPalTable> = OnceLock::new();

    fn query_cores(pal: &'static KernelPalTable, hint: usize) -> Vec<PalCoreStat> {
        let mut cap = hint.clamp(16, MAX_CORES_CAP);
        loop {
            let mut buf = vec![PalCoreStat::default(); cap];
            let total = (pal.cpu_core_stats)(buf.as_mut_ptr(), buf.len());
            if total <= buf.len() || cap >= MAX_CORES_CAP {
                buf.truncate(total.min(buf.len()));
                return buf;
            }
            cap = total.min(MAX_CORES_CAP);
        }
    }

    fn query_threads(pal: &'static KernelPalTable) -> Vec<PalThreadStat> {
        let mut cap = 64usize;
        loop {
            let mut buf = vec![PalThreadStat::default(); cap];
            let total = (pal.thread_list_stats)(buf.as_mut_ptr(), buf.len());
            if total <= buf.len() || cap >= MAX_THREADS_CAP {
                buf.truncate(total.min(buf.len()));
                return buf;
            }
            cap = total.min(MAX_THREADS_CAP);
        }
    }

    fn copy_out(json: &str, out_buf: *mut u8, out_cap: usize) -> i64 {
        let bytes = json.as_bytes();
        if bytes.len() > out_cap {
            return -ENOSPC;
        }
        // SAFETY: caller owns `out_buf[..out_cap]` and `bytes.len() <= out_cap`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        }
        bytes.len() as i64
    }

    #[no_mangle]
    extern "C" fn mkp_sys_snapshot(out_buf: *mut u8, out_cap: usize) -> i64 {
        if out_buf.is_null() || out_cap == 0 {
            return -EINVAL;
        }
        let Some(&pal) = TELEMETRY_PAL.get().filter(|p| p.version >= 16) else {
            return -ENODEV;
        };
        let mut sys = PalSysTelemetry::default();
        let rc = (pal.sys_telemetry)(&mut sys);
        if rc < 0 {
            return i64::from(rc);
        }
        let cores = query_cores(pal, sys.cpu_count as usize);
        let threads = query_threads(pal);
        let domains = relax_compiler::domain::list();
        let hud = perf_telemetry::hud_metrics(sys.uptime_ns);
        let snap = relax_compiler::postframe::live_snapshot();
        let jit = JitCounters {
            compiled_fns: relax_compiler::jit::COMPILED_FNS.load(Ordering::Relaxed),
            o2_done: u64::from(snap.o2_done),
            o3_done: u64::from(snap.o3_done),
            o3b_done: u64::from(snap.o3b_done),
            o3b_eligible: u64::from(snap.o3b_eligible),
            ahead_o3: relax_compiler::jit::ahead_o3_stats()[1],
        };
        let store_free = shim::store_free_bytes().map(|(free, _)| free);
        let prewarm = o3_prewarm::status_snapshot().to_json();
        let json = format_snapshot_json(
            &sys,
            store_free,
            &cores,
            &threads,
            &domains,
            &hud,
            &jit,
            Some(&prewarm),
        );
        copy_out(&json, out_buf, out_cap)
    }

    #[no_mangle]
    extern "C" fn mkp_sys_domain_threads(domain_id: u32, out_buf: *mut u8, out_cap: usize) -> i64 {
        if out_buf.is_null() || out_cap == 0 {
            return -EINVAL;
        }
        let Some(&pal) = TELEMETRY_PAL.get().filter(|p| p.version >= 16) else {
            return -ENODEV;
        };
        let Some(domain) = relax_compiler::domain::info(domain_id) else {
            return -ENOENT;
        };
        let uptime_ns = (pal.monotonic_ns)();
        let threads = query_threads(pal);
        let json = format_domain_threads_json(&domain, uptime_ns, &threads);
        copy_out(&json, out_buf, out_cap)
    }

    /// Registers `mkp_sys_snapshot` and `mkp_sys_domain_threads` with `makepad-os-std-shim`.
    pub fn register_symbols(pal: &'static KernelPalTable) -> Result<(), String> {
        let _ = TELEMETRY_PAL.set(pal);
        let symbols: [(&'static str, usize); 2] = [
            ("mkp_sys_snapshot", mkp_sys_snapshot as *const () as usize),
            ("mkp_sys_domain_threads", mkp_sys_domain_threads as *const () as usize),
        ];
        for (name, addr) in symbols {
            if !shim::register_host_symbol(name, addr) {
                return Err(format!("no place left to register host function {name}"));
            }
        }
        Ok(())
    }
}

#[cfg(not(test))]
pub use resident::register_symbols;
