//! Clean-room offline analyzer for `apple-img hv trace` / `trace-follow` logs.
//!
//! Parses MMIO, DART, and DMA dump records emitted by `apple_hv`, maps physical addresses back to
//! ADT `/arm-io/*` `reg[i]` windows (chip-generic M1..M5), reconstructs live shadow DART IOVA
//! tables, pairs 128-bit ASCv4/v6 & M3 RTKit mailbox messages, builds an MMIO register heatmap,
//! and cross-references DMA doorbell dumps against mapped IOVAs.
#![forbid(unsafe_code)]

use crate::{input, Result};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_apple_core::apple_adt::AdtView;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

const PAGE_16K: u64 = 0x4000;

#[derive(Clone, Debug)]
struct AdtWindow {
    node: String,
    reg_idx: usize,
    base: u64,
    size: u64,
}

#[derive(Clone, Debug, Default)]
struct RegStat {
    reads: u64,
    writes: u64,
    last_ts: u64,
    first_val: u64,
    last_val: u64,
    unique_vals: BTreeSet<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtkitEvent {
    pub ts_ticks: u64,
    pub mbox_base: u64,
    pub is_a2i: bool,
    pub ep: u8,
    pub data: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedSpan {
    pub dart_pa: u64,
    pub sid: u16,
    pub iova_start: u64,
    pub len: u64,
    pub first_pa: u64,
    pub rw_flags: u8,
}

#[derive(Clone, Debug)]
struct DmaCapture {
    ts_ticks: u64,
    trigger_ipa: u64,
    iova: u64,
    pa: u64,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceSummary {
    pub mmio_records: usize,
    pub dart_records: usize,
    pub dma_records: usize,
    pub unique_regs: usize,
    pub rtkit_messages: usize,
    pub active_dart_spans: usize,
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    let trimmed = s.trim_start_matches("0x").trim_start_matches("0X");
    u64::from_str_radix(trimmed, 16).ok()
}

fn kv_val<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    for tok in line.split_whitespace() {
        if let Some(v) = tok.strip_prefix(key) {
            return Some(v);
        }
    }
    None
}

fn parse_ts(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("[t=")?;
    let end = rest.find(']')?;
    rest[..end].parse::<u64>().ok()
}

fn collect_adt_windows(adt: &AdtView<'_>) -> Vec<AdtWindow> {
    let mut windows = Vec::new();
    let mut regs = [DtbMemRegion::default(); 16];
    let mut paths = Vec::new();
    adt.walk(|node, ancestors| {
        if node.depth == 2 && ancestors[1].is_some_and(|p| p.name == "arm-io") {
            paths.push(format!("/arm-io/{}", node.name));
        }
        false
    });
    for path in paths {
        let n = adt.node_regs(&path, &mut regs);
        let name = path.strip_prefix("/arm-io/").unwrap_or(&path);
        for (idx, r) in regs[..n].iter().enumerate() {
            if r.size != 0 {
                windows.push(AdtWindow {
                    node: name.to_string(),
                    reg_idx: idx,
                    base: r.base,
                    size: r.size,
                });
            }
        }
    }
    // Prefer specific device nodes over broad `/arm-io/pmgr` if an address overlaps both.
    windows.sort_by_key(|w| (w.node == "pmgr", w.size, w.base));
    windows
}

fn resolve_pa<'a>(pa: u64, windows: &'a [AdtWindow]) -> Option<(&'a AdtWindow, u64)> {
    windows
        .iter()
        .find(|w| pa >= w.base && pa < w.base.saturating_add(w.size))
        .map(|w| (w, pa - w.base))
}

fn engine_matches_node(filter: &str, node: &str) -> bool {
    match filter {
        "all" => true,
        "ave" => node == "ave" || node == "dart-ave",
        "avd" => node == "avd" || node == "dart-avd",
        "scaler" | "scaler0" => node.starts_with("scaler") || node.starts_with("dart-scaler"),
        "jpeg" => node.starts_with("jpeg") || node.starts_with("dart-jpeg"),
        "all-video" => {
            node == "ave"
                || node == "dart-ave"
                || node == "avd"
                || node == "dart-avd"
                || node.starts_with("scaler")
                || node.starts_with("dart-scaler")
                || node.starts_with("jpeg")
                || node.starts_with("dart-jpeg")
        }
        other => node == other || node == format!("dart-{other}"),
    }
}

fn asc_reg_hint(off: u64) -> Option<&'static str> {
    match off {
        0x044 => Some("ASC_CPU_CTRL"),
        0x048 => Some("ASC_CPU_STAT"),
        0x110 => Some("A2I_CTRL"),
        0x114 => Some("I2A_CTRL"),
        0x800 => Some("A2I_SEND0"),
        0x808 => Some("A2I_SEND1"),
        0x830 => Some("I2A_RECV0"),
        0x838 => Some("I2A_RECV1"),
        _ => None,
    }
}

fn decode_rtkit_desc(ep: u8, data: u64) -> String {
    let msg_type = (data >> 52) & 0xff;
    match ep {
        0 => match msg_type {
            1 => format!("MGMT HELLO min={} max={}", data & 0xffff, (data >> 16) & 0xffff),
            2 => format!("MGMT HELLO_REPLY min={} max={}", data & 0xffff, (data >> 16) & 0xffff),
            3 => format!("MGMT PING seq={:#x}", data & 0xffff),
            4 => format!("MGMT PING_REPLY seq={:#x}", data & 0xffff),
            5 => format!("MGMT STARTEP ep={:#x} flag={}", (data >> 32) & 0xff, (data >> 1) & 1),
            6 => format!("MGMT IOP_PWR_STATE state={:#x}", data & 0xffff),
            7 => format!("MGMT IOP_PWR_STATE_ACK state={:#x}", data & 0xffff),
            8 => format!(
                "MGMT EPMAP base={} last={} mask={:#010x}",
                ((data >> 32) & 7) * 32,
                (data >> 51) & 1,
                data & 0xffff_ffff
            ),
            11 => format!("MGMT AP_PWR_STATE state={:#x}", data & 0xffff),
            _ => format!("MGMT type={msg_type} raw={data:#018x}"),
        },
        1..=15 => {
            let sys = match ep {
                1 => "CRASHLOG",
                2 => "SYSLOG",
                3 => "DEBUG",
                4 => "IOREPORT",
                8 => "OSLOG",
                _ => "SYS",
            };
            if msg_type == 1 {
                let pages = (data >> 44) & 0xff;
                let iova = data & 0x0fff_ffff_ffff;
                format!("{sys} BUF_REQ pages={pages} iova={iova:#x}")
            } else {
                format!("{sys} type={msg_type} raw={data:#018x}")
            }
        }
        _ => format!("APP ep={ep:#04x} data={data:#018x}"),
    }
}

fn coalesce_dart_maps(pages: &BTreeMap<(u64, u16, u64), (u64, u64)>) -> Vec<MappedSpan> {
    let mut spans: Vec<MappedSpan> = Vec::new();
    for (&(dart_pa, sid, iova), &(pa, pte)) in pages {
        // T8110 V2 PTE: bit 2 = NO_WRITE, bit 3 = NO_READ.
        let rw_flags = (if (pte & 8) == 0 { 1 } else { 0 }) | (if (pte & 4) == 0 { 2 } else { 0 });
        if let Some(last) = spans.last_mut() {
            let contiguous_iova = last.dart_pa == dart_pa
                && last.sid == sid
                && last.rw_flags == rw_flags
                && last.iova_start.saturating_add(last.len) == iova;
            if contiguous_iova {
                last.len = last.len.saturating_add(PAGE_16K);
                continue;
            }
        }
        spans.push(MappedSpan {
            dart_pa,
            sid,
            iova_start: iova,
            len: PAGE_16K,
            first_pa: pa,
            rw_flags,
        });
    }
    spans
}

fn lookup_iova_in_spans(iova: u64, spans: &[MappedSpan]) -> Option<&MappedSpan> {
    if iova < PAGE_16K {
        return None;
    }
    spans.iter().find(|s| iova >= s.iova_start && iova < s.iova_start.saturating_add(s.len))
}

/// Parses formatted trace output from `apple-img hv trace` / `trace-follow` and emits a structured
/// summary for `AVE` / `AVD` / `SCALER0` protocol reverse-engineering.
pub fn analyze_trace_text(
    text: &str,
    adt: Option<&AdtView<'_>>,
    engine_filter: Option<&str>,
    top_n: usize,
    out: &mut impl Write,
) -> Result<TraceSummary> {
    let windows = adt.map(collect_adt_windows).unwrap_or_default();
    let filter = engine_filter.filter(|f| !f.is_empty() && *f != "all");

    let mut summary = TraceSummary::default();
    let mut reg_stats: BTreeMap<(u64, u8), RegStat> = BTreeMap::new();
    let mut dart_pages: BTreeMap<(u64, u16, u64), (u64, u64)> = BTreeMap::new();
    let mut dart_events: BTreeMap<(u64, u16), (usize, usize)> = BTreeMap::new();
    let mut pending_a2i: BTreeMap<u64, u64> = BTreeMap::new();
    let mut pending_i2a: BTreeMap<u64, u64> = BTreeMap::new();
    let mut rtkit_events: Vec<RtkitEvent> = Vec::new();
    let mut dma_captures: Vec<DmaCapture> = Vec::new();

    let mut active_dma: Option<DmaCapture> = None;
    let flush_dma = |slot: &mut Option<DmaCapture>, list: &mut Vec<DmaCapture>| {
        if let Some(d) = slot.take() {
            list.push(d);
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Continuation hex dump line belonging to the most recent `DMA` record.
        if let Some(ref mut cur) = active_dma {
            if line.starts_with("0x") {
                if let Some((_, hex_part)) = line.split_once(':') {
                    for tok in hex_part.split_whitespace() {
                        if let Ok(b) = u8::from_str_radix(tok, 16) {
                            cur.bytes.push(b);
                        }
                    }
                    continue;
                }
            }
            flush_dma(&mut active_dma, &mut dma_captures);
        }

        let Some(ts) = parse_ts(line) else { continue };
        let body = line.split_once(']').map(|(_, r)| r.trim()).unwrap_or("");

        if body.starts_with("DART ") {
            let Some(dart_pa) = kv_val(body, "dart=").and_then(parse_hex_u64) else { continue };
            let Some(sid) = kv_val(body, "sid=").and_then(|s| s.parse::<u16>().ok()) else { continue };
            let Some(iova) = kv_val(body, "iova=").and_then(parse_hex_u64) else { continue };
            let Some(pte) = kv_val(body, "pte=").and_then(parse_hex_u64) else { continue };
            let level = body
                .split_whitespace()
                .find_map(|t| t.strip_prefix('L')?.parse::<u8>().ok())
                .unwrap_or(2);
            if let Some(f) = filter {
                if let Some((w, _)) = resolve_pa(dart_pa, &windows) {
                    if !engine_matches_node(f, &w.node) {
                        continue;
                    }
                }
            }
            summary.dart_records += 1;
            let cnt = dart_events.entry((dart_pa, sid)).or_insert((0, 0));
            if level == 2 {
                let page_iova = iova & !(PAGE_16K - 1);
                if (pte & 1) != 0 {
                    let pa = ((pte >> 10) & 0x0fff_ffff) << 14;
                    dart_pages.insert((dart_pa, sid, page_iova), (pa, pte));
                    cnt.0 += 1;
                } else {
                    dart_pages.remove(&(dart_pa, sid, page_iova));
                    cnt.1 += 1;
                }
            }
        } else if body.starts_with("DMA ") {
            let Some(trigger_ipa) = kv_val(body, "trigger=").and_then(parse_hex_u64) else { continue };
            let Some(iova) = kv_val(body, "iova=").and_then(parse_hex_u64) else { continue };
            let Some(pa) = kv_val(body, "pa=").and_then(parse_hex_u64) else { continue };
            if let Some(f) = filter {
                if let Some((w, _)) = resolve_pa(trigger_ipa, &windows) {
                    if !engine_matches_node(f, &w.node) {
                        continue;
                    }
                }
            }
            summary.dma_records += 1;
            active_dma = Some(DmaCapture { ts_ticks: ts, trigger_ipa, iova, pa, bytes: Vec::new() });
        } else if body.starts_with("cpu") {
            let Some(ipa) = kv_val(body, "ipa=").and_then(parse_hex_u64) else { continue };
            let Some(val) = kv_val(body, "val=").and_then(parse_hex_u64) else { continue };
            let rw_tok = body.split_whitespace().nth(2).unwrap_or("");
            let is_write = rw_tok.starts_with('W');
            let width = rw_tok[1..].parse::<u8>().unwrap_or(4);
            if let Some(f) = filter {
                if let Some((w, _)) = resolve_pa(ipa, &windows) {
                    if !engine_matches_node(f, &w.node) {
                        continue;
                    }
                }
            }
            summary.mmio_records += 1;
            let st = reg_stats.entry((ipa, width)).or_insert_with(|| RegStat {
                last_ts: ts,
                first_val: val,
                last_val: val,
                ..RegStat::default()
            });
            if is_write {
                st.writes += 1;
            } else {
                st.reads += 1;
            }
            st.last_ts = ts;
            st.last_val = val;
            if st.unique_vals.len() < 64 {
                st.unique_vals.insert(val);
            }

            // Reconstruct 128-bit ASCv4/v6 (`+0x800/+0x808`, `+0x830/+0x838`) & M3 (`+0x60/+0x68`, `+0xa0/+0xa8`) mailbox frames.
            let page_base = ipa & !(PAGE_16K - 1);
            let page_off = ipa & (PAGE_16K - 1);
            if width == 8 && is_write && (page_off == 0x800 || page_off == 0x60) {
                pending_a2i.insert(page_base, val);
            } else if width == 8 && is_write && (page_off == 0x808 || page_off == 0x68) {
                if let Some(w0) = pending_a2i.remove(&page_base) {
                    rtkit_events.push(RtkitEvent {
                        ts_ticks: ts,
                        mbox_base: page_base,
                        is_a2i: true,
                        ep: (val & 0xff) as u8,
                        data: w0,
                    });
                }
            } else if width == 8 && !is_write && (page_off == 0x830 || page_off == 0xa0) {
                pending_i2a.insert(page_base, val);
            } else if width == 8 && !is_write && (page_off == 0x838 || page_off == 0xa8) {
                if let Some(w0) = pending_i2a.remove(&page_base) {
                    rtkit_events.push(RtkitEvent {
                        ts_ticks: ts,
                        mbox_base: page_base,
                        is_a2i: false,
                        ep: (val & 0xff) as u8,
                        data: w0,
                    });
                }
            }
        }
    }
    flush_dma(&mut active_dma, &mut dma_captures);

    let spans = coalesce_dart_maps(&dart_pages);
    summary.unique_regs = reg_stats.len();
    summary.rtkit_messages = rtkit_events.len();
    summary.active_dart_spans = spans.len();

    writeln!(
        out,
        "=== Trace Summary ===\n  MMIO records: {} ({} unique registers)\n  DART updates: {} ({} active mapped span(s))\n  RTKit frames: {}\n  DMA dumps:    {}",
        summary.mmio_records,
        summary.unique_regs,
        summary.dart_records,
        summary.active_dart_spans,
        summary.rtkit_messages,
        summary.dma_records,
    )
    .map_err(|e| e.to_string())?;

    if !spans.is_empty() || !dart_events.is_empty() {
        writeln!(out, "\n=== Active DART Mappings ===").map_err(|e| e.to_string())?;
        for s in &spans {
            let label = resolve_pa(s.dart_pa, &windows)
                .map(|(w, _)| w.node.as_str())
                .unwrap_or("dart");
            let perm = match s.rw_flags {
                3 => "RW",
                1 => "RO",
                2 => "WO",
                _ => "--",
            };
            writeln!(
                out,
                "  {label} ({:#x}) sid={} iova={:#x}..{:#x} ({} KiB, {perm}, pa0={:#x})",
                s.dart_pa,
                s.sid,
                s.iova_start,
                s.iova_start + s.len,
                s.len / 1024,
                s.first_pa,
            )
            .map_err(|e| e.to_string())?;
        }
    }

    if !rtkit_events.is_empty() {
        writeln!(out, "\n=== RTKit Mailbox Transcript ===").map_err(|e| e.to_string())?;
        for ev in &rtkit_events {
            let dir = if ev.is_a2i { "AP->IOP" } else { "IOP->AP" };
            let label = resolve_pa(ev.mbox_base, &windows)
                .map(|(w, off)| format!("{}.reg[{}]+{off:#x}", w.node, w.reg_idx))
                .unwrap_or_else(|| format!("{:#x}", ev.mbox_base));
            let mut desc = decode_rtkit_desc(ev.ep, ev.data);
            if ev.ep >= 0x20 {
                if let Some(span) = lookup_iova_in_spans(ev.data, &spans) {
                    desc.push_str(&format!(
                        "  [DART sid={} span={:#x}+{:#x}]",
                        span.sid, span.iova_start, span.len
                    ));
                }
            }
            writeln!(out, "  [t={}] {dir} {label} {desc}", ev.ts_ticks).map_err(|e| e.to_string())?;
        }
    }

    if !reg_stats.is_empty() {
        writeln!(out, "\n=== MMIO Heatmap (top {}) ===", top_n).map_err(|e| e.to_string())?;
        let mut ranked: Vec<((u64, u8), &RegStat)> = reg_stats.iter().map(|(&k, v)| (k, v)).collect();
        ranked.sort_by(|a, b| (b.1.reads + b.1.writes).cmp(&(a.1.reads + a.1.writes)).then(a.0.cmp(&b.0)));
        for ((pa, width), st) in ranked.into_iter().take(top_n) {
            let label = match resolve_pa(pa, &windows) {
                Some((w, off)) => match asc_reg_hint(off) {
                    Some(hint) => format!("{}.reg[{}]+{off:#x} ({hint})", w.node, w.reg_idx),
                    None => format!("{}.reg[{}]+{off:#x}", w.node, w.reg_idx),
                },
                None => format!("{pa:#x}"),
            };
            writeln!(
                out,
                "  {label:<36} {}B  R={} W={} uniq={} first={:#x} last={:#x}",
                width,
                st.reads,
                st.writes,
                st.unique_vals.len(),
                st.first_val,
                st.last_val,
            )
            .map_err(|e| e.to_string())?;
        }
    }

    if !dma_captures.is_empty() {
        writeln!(out, "\n=== DMA Doorbell Captures ===").map_err(|e| e.to_string())?;
        for cap in &dma_captures {
            let trig = resolve_pa(cap.trigger_ipa, &windows)
                .map(|(w, off)| format!("{}.reg[{}]+{off:#x}", w.node, w.reg_idx))
                .unwrap_or_else(|| format!("{:#x}", cap.trigger_ipa));
            writeln!(
                out,
                "  [t={}] trigger={trig} iova={:#x} pa={:#x} len={}B",
                cap.ts_ticks,
                cap.iova,
                cap.pa,
                cap.bytes.len(),
            )
            .map_err(|e| e.to_string())?;
            for (idx, chunk) in cap.bytes.chunks_exact(8).take(16).enumerate() {
                let word = u64::from_le_bytes(chunk.try_into().unwrap_or([0; 8]));
                if let Some(span) = lookup_iova_in_spans(word, &spans) {
                    writeln!(
                        out,
                        "    +{:#04x}: {word:#018x}  -> DART sid={} {:#x}+{:#x}",
                        idx * 8,
                        span.sid,
                        span.iova_start,
                        span.len
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    Ok(summary)
}

/// Offline CLI entrypoint: `apple-img hv-analyze <trace.log> [--adt <adt_file>] [--engine <name>] [--top <N>]`.
pub fn hv_analyze_cmd(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let strs: Vec<&str> = args
        .iter()
        .map(|s| s.to_str().ok_or_else(|| "non-UTF-8 argument".to_string()))
        .collect::<Result<_>>()?;
    if strs.is_empty() {
        return Err(
            "usage: apple-img hv-analyze <trace.log> [--adt <adt_file>] [--engine ave|avd|scaler0|jpeg|all-video|all] [--top <N>]"
                .into(),
        );
    }
    let (_, raw_log) = input(Path::new(strs[0]))?;
    let text = String::from_utf8_lossy(&raw_log);
    let mut adt_bytes: Option<Vec<u8>> = None;
    let mut engine: Option<&str> = None;
    let mut top_n: usize = 40;
    let mut i = 1usize;
    while i < strs.len() {
        match strs[i] {
            "--adt" if i + 1 < strs.len() => {
                adt_bytes = Some(input(Path::new(strs[i + 1]))?.1);
                i += 2;
            }
            "--engine" if i + 1 < strs.len() => {
                engine = Some(strs[i + 1]);
                i += 2;
            }
            "--top" if i + 1 < strs.len() => {
                top_n = strs[i + 1].parse::<usize>().map_err(|_| "invalid --top count")?;
                i += 2;
            }
            other => return Err(format!("unknown hv-analyze option `{other}`")),
        }
    }
    let adt = match adt_bytes.as_deref() {
        Some(b) => Some(AdtView::parse(b).map_err(|e| format!("invalid ADT: {e:?}"))?),
        None => None,
    };
    let _ = analyze_trace_text(&text, adt.as_ref(), engine, top_n, out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_media_adt() -> Vec<u8> {
        fn adt_node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((props.len() + 1) as u32).to_le_bytes());
            out.extend_from_slice(&(children.len() as u32).to_le_bytes());
            let mut emit = |k: &str, v: &[u8]| {
                let mut kb = [0u8; 32];
                kb[..k.len()].copy_from_slice(k.as_bytes());
                out.extend_from_slice(&kb);
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v);
                while out.len() % 4 != 0 {
                    out.push(0);
                }
            };
            let mut nval = name.as_bytes().to_vec();
            nval.push(0);
            emit("name", &nval);
            for (k, v) in props {
                emit(k, v);
            }
            for c in children {
                out.extend_from_slice(c);
            }
            out
        }
        fn regs(pairs: &[(u64, u64)]) -> Vec<u8> {
            pairs.iter().flat_map(|(b, s)| [b.to_le_bytes(), s.to_le_bytes()].concat()).collect()
        }
        let u32_2 = 2u32.to_le_bytes();
        let ranges = [0u64.to_le_bytes(), 0x2_0000_0000u64.to_le_bytes(), 0x4_0000_0000u64.to_le_bytes()].concat();
        let ave = adt_node(
            "ave",
            &[("reg", &regs(&[(0x2_2110_0000, 0x45c000), (0x2_2180_0000, 0x800000), (0x2_2105_0000, 0x4000)]))],
            &[],
        );
        let dart_ave = adt_node("dart-ave", &[("reg", &regs(&[(0x2_2108_0000, 0xc000)]))], &[]);
        let avd = adt_node("avd", &[("reg", &regs(&[(0x1_a000_0000, 0x1404000)]))], &[]);
        let arm_io = adt_node(
            "arm-io",
            &[("#address-cells", &u32_2), ("#size-cells", &u32_2), ("ranges", &ranges)],
            &[ave, dart_ave, avd],
        );
        adt_node("device-tree", &[("#address-cells", &u32_2), ("#size-cells", &u32_2)], &[arm_io])
    }

    #[test]
    fn analyzes_rtkit_dart_mmio_and_dma_captures() {
        let adt_raw = synthetic_media_adt();
        let adt = AdtView::parse(&adt_raw).unwrap();
        // 2 contiguous 16 KiB pages mapped on dart-ave sid=0 at 0x100_0000_4000..0x100_0000_c000.
        // Followed by RTKit HELLO, APP ep=0x20 carrying that IOVA, AVD MMIO noise, and a DMA dump
        // embedding the same IOVA at +0x08.
        let trace = "\
[t=10] DART dart=0x421080000 sid=0 L2 iova=0x10000004000 pte=0xfff0000040040001
[t=11] DART dart=0x421080000 sid=0 L2 iova=0x10000008000 pte=0xfff0000040041001
[t=20] cpu0 w#100 W8 ipa=0x421050800 val=0x00100000000c000c pc=0xfffffe000100
[t=21] cpu0 w#100 W8 ipa=0x421050808 val=0x0 pc=0xfffffe000104
[t=30] cpu0 w#100 W8 ipa=0x421050800 val=0x10000004000 pc=0xfffffe000108
[t=31] cpu0 w#100 W8 ipa=0x421050808 val=0x20 pc=0xfffffe00010c
[t=40] cpu1 w#120 W4 ipa=0x3a0000040 val=0xdeadbeef pc=0xfffffe000200
[t=50] DMA trigger=0x421050808 iova=0x10000004000 pa=0x100100000 len=16
0x000100100000: 01 00 00 00 02 00 00 00 00 40 00 00 00 01 00 00
";
        let mut out = Vec::new();
        let sum = analyze_trace_text(trace, Some(&adt), Some("ave"), 10, &mut out).unwrap();
        let report = String::from_utf8(out).unwrap();
        assert_eq!(sum.dart_records, 2);
        assert_eq!(sum.active_dart_spans, 1, "two adjacent pages coalesce into one 32 KiB span");
        assert_eq!(sum.mmio_records, 4, "AVD write filtered out when --engine ave");
        assert_eq!(sum.rtkit_messages, 2);
        assert_eq!(sum.dma_records, 1);
        assert!(report.contains("dart-ave (0x421080000) sid=0 iova=0x10000004000..0x1000000c000 (32 KiB, RW"));
        assert!(report.contains("MGMT HELLO min=12 max=12"));
        assert!(report.contains("APP ep=0x20 data=0x0000010000004000  [DART sid=0 span=0x10000004000+0x8000]"));
        assert!(report.contains("ave.reg[2]+0x800 (A2I_SEND0)"));
        assert!(report.contains("+0x08: 0x0000010000004000  -> DART sid=0 0x10000004000+0x8000"));
        assert!(!report.contains("avd.reg[0]"));
    }
}
