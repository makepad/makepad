//! Host CLI for zero-reboot Stage-2 probe RPC (`apple-img probe ...`), EL2 hypervisor control
//! (`apple-img hv ...`), and offline ADT USB-C port hiding (`apple-img patch-adt ...`).
#![forbid(unsafe_code)]

use crate::{input, output, usb_host, Result};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_apple_core::hv_wire::{
    decode_reply_frame, watch_flags, AgxSubmitReply, AgxWorkKind, DartTranslateReply,
    GuestAction, GuestKind, HvRequest, HvStatus, JitExecReply, PingInfoReply, TraceRecord,
    WatchSpec, HV_MAX_PAYLOAD,
};
use makepad_os_apple_core::apple_adt::{hide_usb_port, AdtView, PropOverride};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

fn parse_u64(s: &str) -> Result<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| format!("invalid hex integer `{s}`: {e}"))
    } else {
        s.parse::<u64>().map_err(|e| format!("invalid integer `{s}`: {e}"))
    }
}

fn parse_u32(s: &str) -> Result<u32> {
    u32::try_from(parse_u64(s)?).map_err(|_| format!("integer out of u32 range: `{s}`"))
}

fn parse_u16(s: &str) -> Result<u16> {
    u16::try_from(parse_u64(s)?).map_err(|_| format!("integer out of u16 range: `{s}`"))
}

fn parse_u8(s: &str) -> Result<u8> {
    u8::try_from(parse_u64(s)?).map_err(|_| format!("integer out of u8 range: `{s}`"))
}

fn parse_hex_bytes(s: &str) -> Result<Vec<u8>> {
    let clean = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if clean.len() % 2 != 0 {
        return Err(format!("hex payload must have even length: `{s}`"));
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_bytes().chunks_exact(2) {
        let hex = std::str::from_utf8(pair).map_err(|_| "non-UTF-8 hex")?;
        out.push(u8::from_str_radix(hex, 16).map_err(|e| format!("bad hex byte `{hex}`: {e}"))?);
    }
    Ok(out)
}

fn parse_watch_flags(spec: &str) -> Result<u32> {
    let mut flags = 0u32;
    for tok in spec.split(',').filter(|t| !t.is_empty()) {
        match tok {
            "r" | "read" => flags |= watch_flags::READ,
            "w" | "write" => flags |= watch_flags::WRITE,
            "rw" => flags |= watch_flags::READ | watch_flags::WRITE,
            "dart" => flags |= watch_flags::DART_SNOOP,
            "doorbell" | "dma" => flags |= watch_flags::DOORBELL_DUMP,
            "swallow" => flags |= watch_flags::SWALLOW_MATCH,
            "raz" | "raz-wi" => flags |= watch_flags::RAZ_WI,
            "trace" => flags |= watch_flags::TRACE,
            "shadow" => flags |= watch_flags::SHADOW_REG,
            "vuart" => flags |= watch_flags::VUART_S5L,
            "pmgr-guard" => flags |= watch_flags::PMGR_PS_GUARD,
            "cpu-start" => flags |= watch_flags::CPU_START,
            "nvme-ro" => flags |= watch_flags::NVME_RO_GUARD,
            other => return Err(format!("unknown watch flag `{other}` (use r,w,rw,dart,doorbell,swallow,raz,trace,shadow,vuart,pmgr-guard,cpu-start,nvme-ro)")),
        }
    }
    Ok(flags)
}

fn rpc_call(dev: &Path, req: HvRequest<'_>) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; HV_MAX_PAYLOAD + 64];
    let n = req.encode(&mut buf).map_err(|e| format!("encode RPC failed: {e:?}"))?;
    let reply = usb_host::probe_rpc(dev, &buf[..n])?;
    let (hdr, body) = decode_reply_frame(&reply).map_err(|e| format!("decode RPC reply failed: {e:?}"))?;
    if hdr.op != req.op() {
        return Err(format!("mismatched RPC reply op {:?} (expected {:?})", hdr.op, req.op()));
    }
    if hdr.status != HvStatus::Ok {
        return Err(format!("target returned error {:?}", hdr.status));
    }
    Ok(body.to_vec())
}

fn format_hex_dump(bytes: &[u8], base_pa: u64, out: &mut impl Write) -> std::io::Result<()> {
    for (i, chunk) in bytes.chunks(16).enumerate() {
        write!(out, "{:#014x}:", base_pa + (i * 16) as u64)?;
        for b in chunk {
            write!(out, " {b:02x}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

pub(crate) fn format_trace_stream(mut bytes: &[u8], out: &mut impl Write) -> Result<usize> {
    let mut count = 0usize;
    while !bytes.is_empty() {
        let (rec, consumed) = TraceRecord::decode(bytes).map_err(|e| format!("trace decode: {e:?}"))?;
        match rec {
            TraceRecord::Mmio { ts_ticks, cpu, is_write, width, watch_id, ipa, pc, val } => {
                let rw = if is_write { 'W' } else { 'R' };
                writeln!(
                    out,
                    "[t={ts_ticks}] cpu{cpu} w#{watch_id} {rw}{width} ipa={ipa:#x} val={val:#x} pc={pc:#x}"
                )
                .map_err(|e| e.to_string())?;
            }
            TraceRecord::DartUpdate { ts_ticks, dart_pa, sid, level, iova, pte } => {
                writeln!(
                    out,
                    "[t={ts_ticks}] DART dart={dart_pa:#x} sid={sid} L{level} iova={iova:#x} pte={pte:#x}"
                )
                .map_err(|e| e.to_string())?;
            }
            TraceRecord::DmaDump { ts_ticks, trigger_ipa, iova, pa, bytes: dump } => {
                writeln!(
                    out,
                    "[t={ts_ticks}] DMA trigger={trigger_ipa:#x} iova={iova:#x} pa={pa:#x} len={}",
                    dump.len()
                )
                .map_err(|e| e.to_string())?;
                format_hex_dump(dump, pa, out).map_err(|e| e.to_string())?;
            }
            TraceRecord::GuestEvent { ts_ticks, cpu, kind, pc, esr, far, hpfar } => {
                writeln!(
                    out,
                    "[t={ts_ticks}] GUEST cpu{cpu} kind={kind} pc={pc:#x} esr={esr:#x} far={far:#x} hpfar={hpfar:#x}"
                )
                .map_err(|e| e.to_string())?;
            }
            TraceRecord::Console { ts_ticks, bytes: text } => {
                let s = String::from_utf8_lossy(text);
                writeln!(out, "[t={ts_ticks}] CONSOLE {s}").map_err(|e| e.to_string())?;
            }
        }
        bytes = &bytes[consumed..];
        count += 1;
    }
    Ok(count)
}

/// Offline ADT USB-C port hider (`apple-img patch-adt <in.adt> <out.adt> --hide-usb <port> [--boot-args <str>]`).
pub fn patch_adt(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let strs: Vec<&str> = args
        .iter()
        .map(|s| s.to_str().ok_or_else(|| "non-UTF-8 argument".to_string()))
        .collect::<Result<_>>()?;
    if strs.len() < 2 {
        return Err("usage: apple-img patch-adt <in.adt> <out.adt> [--hide-usb <0..9>] [--boot-args <str>]".into());
    }
    let (src_path, raw) = input(Path::new(strs[0]))?;
    let dest_path = Path::new(strs[1]);
    let mut hide_port: u8 = 0;
    let mut boot_args: Option<Vec<u8>> = None;
    let mut i = 2;
    while i < strs.len() {
        match strs[i] {
            "--hide-usb" if i + 1 < strs.len() => {
                hide_port = parse_u8(strs[i + 1])?;
                i += 2;
            }
            "--boot-args" if i + 1 < strs.len() => {
                let mut v = strs[i + 1].as_bytes().to_vec();
                v.push(0);
                boot_args = Some(v);
                i += 2;
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    let view = AdtView::parse(&raw).map_err(|e| format!("invalid ADT: {e:?}"))?;
    let mut overrides = Vec::new();
    if let Some(ref ba) = boot_args {
        overrides.push(PropOverride { path: "/chosen", key: "boot-args", value: ba.as_slice() });
    }
    let mut patched = vec![0u8; raw.len() + 4096];
    let summary = hide_usb_port(&view, hide_port, &overrides, &mut patched)
        .map_err(|e| format!("ADT patch failed: {e:?}"))?;
    patched.truncate(summary.bytes_written);
    // Re-parse output to prove structural validity before writing to disk.
    AdtView::parse(&patched).map_err(|e| format!("patched ADT failed self-check: {e:?}"))?;
    output(dest_path, &[src_path], &patched)?;
    writeln!(
        out,
        "patched ADT: {} -> {} bytes, removed {} node(s), {} pruned phandle(s), {} shielded PMGR ID(s), {} shielded IRQ(s)",
        raw.len(),
        summary.bytes_written,
        summary.nodes_removed,
        summary.phandle_count,
        summary.pmgr_id_count,
        summary.irq_count
    )
    .map_err(|e| e.to_string())
}

/// Interactive zero-reboot Stage-2 probe & EL2 hypervisor CLI (`apple-img hv <dev> <subcmd> ...`).
pub fn hv_cmd(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let strs: Vec<&str> = args
        .iter()
        .map(|s| s.to_str().ok_or_else(|| "non-UTF-8 argument".to_string()))
        .collect::<Result<_>>()?;
    if strs.len() < 2 {
        return Err(
            "usage: apple-img hv <dev> ping | rd <pa> [1|2|4|8] | wr <pa> <val> [1|2|4|8] \
             | mem-rd <pa> <len> | mem-wr <pa> <hex> | mem-dump <pa> <len> <out.bin> \
             | watch-add <id> <pa> <len> <flags> [dump_len] [mask] [match_val] \
             | watch-preset <adt_file> <ave|avd|scaler0|jpeg|all-video|node:NAME> [flags] [--no-dart] [--dump-len N] \
             | watch-del <id> | watch-clear | watch-list \
             | dart-translate <dart_pa> <sid> <iova> | dart-dump <dart_pa> <sid> <iova> <len> <out.bin> \
             | console-send <text> [--no-newline] | console-cmd <cmd> [--seconds N] [out.log] \
             | trace [max_bytes] | trace-follow [out.log] [--interval-ms N] \
             | guest <reset|start|pause|step|regs> | guest-load <raw|xnu> <entry_hex> <file> \
             | agx-submit <cdm|ta|frag> <timeout_ms> <hex_or_@file> | jit-exec <arg0> <arg1> <file>"
                .into(),
        );
    }
    let dev = Path::new(strs[0]);
    let cmd = strs[1];
    let rest = &strs[2..];

    match (cmd, rest) {
        ("ping", []) => {
            let body = rpc_call(dev, HvRequest::PingInfo)?;
            let info = PingInfoReply::decode(&body).map_err(|e| format!("decode PingInfo: {e:?}"))?;
            writeln!(
                out,
                "mode={:?} guest={:?} EL={} chip={:#06x} watches={} ring_used={} drops={} pc={:#x} esr={:#x} far={:#x} hpfar={:#x}",
                info.mode, info.guest_state, info.el, info.chip_id, info.watch_count,
                info.ring_used, info.ring_drops, info.guest_pc, info.guest_esr, info.guest_far, info.guest_hpfar
            )
            .map_err(|e| e.to_string())
        }
        ("rd", [pa]) | ("rd", [pa, _]) => {
            let pa = parse_u64(pa)?;
            let width = rest.get(1).map(|w| parse_u8(w)).transpose()?.unwrap_or(4);
            let body = rpc_call(dev, HvRequest::RegRead { pa, width })?;
            if body.len() < 8 {
                return Err("short RegRead reply".into());
            }
            let val = u64::from_le_bytes(body[..8].try_into().unwrap());
            writeln!(out, "{pa:#x} ({width}B) = {val:#x}").map_err(|e| e.to_string())
        }
        ("wr", [pa, val]) | ("wr", [pa, val, _]) => {
            let pa = parse_u64(pa)?;
            let val = parse_u64(val)?;
            let width = rest.get(2).map(|w| parse_u8(w)).transpose()?.unwrap_or(4);
            rpc_call(dev, HvRequest::RegWrite { pa, width, val })?;
            writeln!(out, "wrote {val:#x} ({width}B) -> {pa:#x}").map_err(|e| e.to_string())
        }
        ("mem-rd", [pa, len]) => {
            let pa = parse_u64(pa)?;
            let len = parse_u32(len)?;
            let body = rpc_call(dev, HvRequest::MemRead { pa, len })?;
            format_hex_dump(&body, pa, out).map_err(|e| e.to_string())
        }
        ("mem-wr", [pa, hex]) => {
            let pa = parse_u64(pa)?;
            let data = parse_hex_bytes(hex)?;
            rpc_call(dev, HvRequest::MemWrite { pa, data: &data })?;
            writeln!(out, "wrote {} byte(s) -> {pa:#x}", data.len()).map_err(|e| e.to_string())
        }
        ("mem-dump", [pa_s, len_s, out_s]) => {
            let base_pa = parse_u64(pa_s)?;
            let total_len = parse_u64(len_s)?;
            let mut dumped = Vec::with_capacity(total_len.min(64 << 20) as usize);
            let mut off = 0u64;
            while off < total_len {
                let chunk = (total_len - off).min(16384) as u32;
                let body = rpc_call(dev, HvRequest::MemRead { pa: base_pa.wrapping_add(off), len: chunk })?;
                dumped.extend_from_slice(&body);
                off += body.len() as u64;
                if body.len() < chunk as usize {
                    break;
                }
            }
            output(Path::new(out_s), &[], &dumped)?;
            writeln!(out, "dumped {} byte(s) from {base_pa:#x} -> {out_s}", dumped.len())
                .map_err(|e| e.to_string())
        }
        ("watch-add", [id, pa, len, flags_s, extra @ ..]) if extra.len() <= 3 => {
            let spec = WatchSpec {
                id: parse_u16(id)?,
                flags: parse_watch_flags(flags_s)?,
                pa_base: parse_u64(pa)?,
                len: parse_u64(len)?,
                dump_len: extra.first().map(|s| parse_u32(s)).transpose()?.unwrap_or(0),
                mask: extra.get(1).map(|s| parse_u64(s)).transpose()?.unwrap_or(0),
                match_val: extra.get(2).map(|s| parse_u64(s)).transpose()?.unwrap_or(0),
            };
            rpc_call(dev, HvRequest::WatchAdd(spec))?;
            writeln!(
                out,
                "armed watch #{} at {:#x}+{:#x} flags={:#x} dump={} mask={:#x} match={:#x}",
                spec.id, spec.pa_base, spec.len, spec.flags, spec.dump_len, spec.mask, spec.match_val
            )
            .map_err(|e| e.to_string())
        }
        ("watch-preset", [adt_s, target, opts @ ..]) => {
            let (_, raw) = input(Path::new(adt_s))?;
            let adt = AdtView::parse(&raw).map_err(|e| format!("invalid ADT `{adt_s}`: {e:?}"))?;
            let mut mode_flags = watch_flags::WRITE | watch_flags::TRACE;
            let mut include_dart = true;
            let mut dump_len = 0u32;
            let mut start_id = 100u16;
            let mut i = 0usize;
            while i < opts.len() {
                match opts[i] {
                    "--no-dart" => {
                        include_dart = false;
                        i += 1;
                    }
                    "--dump-len" if i + 1 < opts.len() => {
                        dump_len = parse_u32(opts[i + 1])?;
                        if dump_len > 0 {
                            mode_flags |= watch_flags::DOORBELL_DUMP;
                        }
                        i += 2;
                    }
                    "--start-id" if i + 1 < opts.len() => {
                        start_id = parse_u16(opts[i + 1])?;
                        i += 2;
                    }
                    other => {
                        mode_flags = parse_watch_flags(other)? | watch_flags::TRACE;
                        i += 1;
                    }
                }
            }
            let specs = resolve_adt_watch_preset(&adt, target, mode_flags, include_dart, dump_len, start_id)?;
            for (label, spec) in &specs {
                rpc_call(dev, HvRequest::WatchAdd(*spec))?;
                writeln!(
                    out,
                    "armed #{:<3} {:<26} {:#012x}+{:#08x} flags={:#x} dump={}",
                    spec.id, label, spec.pa_base, spec.len, spec.flags, spec.dump_len
                )
                .map_err(|e| e.to_string())?;
            }
            writeln!(out, "preset `{target}` armed {} watchpoint(s) cleanly", specs.len())
                .map_err(|e| e.to_string())
        }
        ("dart-translate", [dart_pa_s, sid_s, iova_s]) => {
            let dart_pa = parse_u64(dart_pa_s)?;
            let sid = if *sid_s == "any" { u32::MAX } else { parse_u32(sid_s)? };
            let iova = parse_u64(iova_s)?;
            let body = rpc_call(dev, HvRequest::DartTranslate { dart_pa, sid, iova })?;
            let r = DartTranslateReply::decode(&body).map_err(|e| format!("decode DartTranslate: {e:?}"))?;
            writeln!(
                out,
                "dart={:#x} sid={} iova={:#x} -> pa={:#x} (pte={:#x})",
                r.dart_pa, r.sid, iova, r.pa, r.pte
            )
            .map_err(|e| e.to_string())
        }
        ("dart-dump", [dart_pa_s, sid_s, iova_s, len_s, out_s]) => {
            let dart_pa = parse_u64(dart_pa_s)?;
            let sid = if *sid_s == "any" { u32::MAX } else { parse_u32(sid_s)? };
            let base_iova = parse_u64(iova_s)?;
            let total_len = parse_u64(len_s)?;
            let mut dumped = Vec::with_capacity(total_len.min(64 << 20) as usize);
            let mut off = 0u64;
            while off < total_len {
                let cur_iova = base_iova.wrapping_add(off);
                let page_rem = 0x4000 - (cur_iova & 0x3fff);
                let take = (total_len - off).min(page_rem) as u32;
                let tbody = rpc_call(dev, HvRequest::DartTranslate { dart_pa, sid, iova: cur_iova })?;
                let tr = DartTranslateReply::decode(&tbody).map_err(|e| format!("decode DartTranslate: {e:?}"))?;
                let mbody = rpc_call(dev, HvRequest::MemRead { pa: tr.pa, len: take })?;
                dumped.extend_from_slice(&mbody);
                off += take as u64;
            }
            output(Path::new(out_s), &[], &dumped)?;
            writeln!(
                out,
                "dumped {} byte(s) from dart={:#x} sid={} iova={:#x} -> {out_s}",
                dumped.len(), dart_pa, sid, base_iova
            )
            .map_err(|e| e.to_string())
        }
        ("console-send", [text, rest_opts @ ..]) => {
            let no_newline = rest_opts.iter().any(|&o| o == "--no-newline");
            let mut payload = unescape_console_text(text);
            if !no_newline {
                payload.push(b'\n');
            }
            let body = rpc_call(dev, HvRequest::ConsoleWrite { bytes: &payload })?;
            let accepted = if body.len() >= 4 {
                u32::from_le_bytes(body[0..4].try_into().unwrap())
            } else {
                payload.len() as u32
            };
            writeln!(out, "console-send: queued {accepted}/{} byte(s)", payload.len())
                .map_err(|e| e.to_string())
        }
        ("console-cmd", [cmd, opts @ ..]) => {
            let mut log_path: Option<&str> = None;
            let mut interval_ms = 50u64;
            let mut wait_secs = 3u64;
            let mut i = 0usize;
            while i < opts.len() {
                match opts[i] {
                    "--interval-ms" if i + 1 < opts.len() => {
                        interval_ms = parse_u64(opts[i + 1])?.clamp(10, 5000);
                        i += 2;
                    }
                    "--seconds" if i + 1 < opts.len() => {
                        wait_secs = parse_u64(opts[i + 1])?.max(1);
                        i += 2;
                    }
                    other if !other.starts_with("--") && log_path.is_none() => {
                        log_path = Some(other);
                        i += 1;
                    }
                    other => return Err(format!("unknown console-cmd option `{other}`")),
                }
            }
            let mut payload = unescape_console_text(cmd);
            payload.push(b'\n');
            let _ = rpc_call(dev, HvRequest::ConsoleWrite { bytes: &payload })?;
            let mut file = match log_path {
                Some(p) => Some(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .map_err(|e| format!("open `{p}`: {e}"))?,
                ),
                None => None,
            };
            let start = std::time::Instant::now();
            loop {
                let body = rpc_call(dev, HvRequest::TracePull { max_bytes: 32768 })?;
                if body.len() > 8 {
                    let mut chunk = Vec::new();
                    let _ = format_trace_stream(&body[8..], &mut chunk)?;
                    out.write_all(&chunk).map_err(|e| e.to_string())?;
                    out.flush().map_err(|e| e.to_string())?;
                    if let Some(ref mut f) = file {
                        f.write_all(&chunk).map_err(|e| e.to_string())?;
                        f.flush().map_err(|e| e.to_string())?;
                    }
                }
                if start.elapsed().as_secs() >= wait_secs {
                    break;
                }
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
            Ok(())
        }
        ("trace-follow", opts) => {
            let mut log_path: Option<&str> = None;
            let mut interval_ms = 100u64;
            let mut max_secs = 0u64;
            let mut i = 0usize;
            while i < opts.len() {
                match opts[i] {
                    "--interval-ms" if i + 1 < opts.len() => {
                        interval_ms = parse_u64(opts[i + 1])?.clamp(10, 5000);
                        i += 2;
                    }
                    "--seconds" if i + 1 < opts.len() => {
                        max_secs = parse_u64(opts[i + 1])?;
                        i += 2;
                    }
                    other if !other.starts_with("--") && log_path.is_none() => {
                        log_path = Some(other);
                        i += 1;
                    }
                    other => return Err(format!("unknown trace-follow option `{other}`")),
                }
            }
            let mut file = match log_path {
                Some(p) => Some(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .map_err(|e| format!("open `{p}`: {e}"))?,
                ),
                None => None,
            };
            let start = std::time::Instant::now();
            loop {
                let body = rpc_call(dev, HvRequest::TracePull { max_bytes: 32768 })?;
                if body.len() > 8 {
                    let mut chunk = Vec::new();
                    let _ = format_trace_stream(&body[8..], &mut chunk)?;
                    out.write_all(&chunk).map_err(|e| e.to_string())?;
                    out.flush().map_err(|e| e.to_string())?;
                    if let Some(ref mut f) = file {
                        f.write_all(&chunk).map_err(|e| e.to_string())?;
                        f.flush().map_err(|e| e.to_string())?;
                    }
                }
                if max_secs != 0 && start.elapsed().as_secs() >= max_secs {
                    break;
                }
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
            Ok(())
        }
        ("watch-del", [id]) => {
            let id = parse_u16(id)?;
            rpc_call(dev, HvRequest::WatchDel { id })?;
            writeln!(out, "removed watch #{id}").map_err(|e| e.to_string())
        }
        ("watch-clear", []) => {
            rpc_call(dev, HvRequest::WatchClear)?;
            writeln!(out, "cleared all watchpoints").map_err(|e| e.to_string())
        }
        ("watch-list", []) => {
            let body = rpc_call(dev, HvRequest::WatchList)?;
            for chunk in body.chunks_exact(WatchSpec::WIRE_LEN) {
                let s = WatchSpec::decode(chunk).map_err(|e| format!("watch decode: {e:?}"))?;
                writeln!(
                    out,
                    "#{}: {:#x}+{:#x} flags={:#x} dump={} mask={:#x} match={:#x}",
                    s.id, s.pa_base, s.len, s.flags, s.dump_len, s.mask, s.match_val
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        ("trace", extra) if extra.len() <= 1 => {
            let max_bytes = extra.first().map(|s| parse_u32(s)).transpose()?.unwrap_or(32768);
            let body = rpc_call(dev, HvRequest::TracePull { max_bytes })?;
            if body.len() < 8 {
                return Err("short TracePull reply".into());
            }
            let drops = u32::from_le_bytes(body[0..4].try_into().unwrap());
            let remaining = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let n = format_trace_stream(&body[8..], out)?;
            writeln!(out, "--- {n} record(s), drops={drops}, remaining={remaining} bytes ---")
                .map_err(|e| e.to_string())
        }
        ("guest", [action_s]) => {
            let action = match *action_s {
                "reset" => GuestAction::Reset,
                "start" => GuestAction::Start,
                "pause" => GuestAction::Pause,
                "step" => GuestAction::Step,
                "regs" => GuestAction::DumpRegs,
                other => return Err(format!("unknown guest action `{other}`")),
            };
            let body = rpc_call(dev, HvRequest::GuestControl { action })?;
            if action == GuestAction::DumpRegs && !body.is_empty() {
                format_hex_dump(&body, 0, out).map_err(|e| e.to_string())
            } else {
                writeln!(out, "guest {action_s}: ok").map_err(|e| e.to_string())
            }
        }
        ("guest-load", [kind_s, entry_s, file_s]) => {
            let kind = match *kind_s {
                "raw" => GuestKind::RawEl1,
                "xnu" => GuestKind::MachoXnu,
                other => return Err(format!("unknown guest kind `{other}` (use raw|xnu)")),
            };
            let entry_hint = parse_u64(entry_s)?;
            let (_, bytes) = input(Path::new(file_s))?;
            let total_len = bytes.len() as u64;
            const CHUNK: usize = 32 * 1024;
            for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
                let offset = (i * CHUNK) as u64;
                rpc_call(dev, HvRequest::GuestLoad { kind, entry_hint, offset, total_len, chunk })?;
            }
            writeln!(out, "uploaded {total_len} bytes ({kind:?}, entry_hint={entry_hint:#x})")
                .map_err(|e| e.to_string())
        }
        ("load-xnu", [file_s, opts @ ..]) => crate::xnu_loader::load_xnu_usb(dev, Path::new(file_s), opts, out),
        ("agx-submit", [kind_s, timeout_s, data_s]) => {
            let kind = match *kind_s {
                "cdm" => AgxWorkKind::Cdm,
                "ta" => AgxWorkKind::Ta,
                "frag" => AgxWorkKind::Frag,
                other => return Err(format!("unknown AGX work kind `{other}` (use cdm|ta|frag)")),
            };
            let timeout_ms = parse_u32(timeout_s)?;
            let work = if let Some(path) = data_s.strip_prefix('@') {
                input(Path::new(path))?.1
            } else {
                parse_hex_bytes(data_s)?
            };
            let body = rpc_call(dev, HvRequest::AgxSubmit { kind, timeout_ms, work_bytes: &work })?;
            let r = AgxSubmitReply::decode(&body).map_err(|e| format!("decode AgxSubmit: {e:?}"))?;
            writeln!(
                out,
                "agx({kind:?}): retired={} elapsed={}us fault_unit={:#x} fault_va={:#x} fault_raw={:#x}",
                r.retired, r.elapsed_us, r.fault_unit, r.fault_va, r.fault_raw
            )
            .map_err(|e| e.to_string())
        }
        ("jit-exec", [arg0_s, arg1_s, file_s]) => {
            let arg0 = parse_u64(arg0_s)?;
            let arg1 = parse_u64(arg1_s)?;
            let (_, code) = input(Path::new(file_s))?;
            let body = rpc_call(dev, HvRequest::JitExec { arg0, arg1, code: &code })?;
            let r = JitExecReply::decode(&body).map_err(|e| format!("decode JitExec: {e:?}"))?;
            writeln!(out, "jit-exec: ret0={:#x} ret1={:#x} elapsed={}us", r.ret0, r.ret1, r.elapsed_us)
                .map_err(|e| e.to_string())
        }
        _ => Err(format!("invalid hv arguments for `{cmd}`")),
    }
}

fn unescape_console_text(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push(b'\n'),
                Some('r') => out.push(b'\r'),
                Some('t') => out.push(b'\t'),
                Some('c') => out.push(0x03), // Ctrl-C
                Some('d') => out.push(0x04), // Ctrl-D
                Some('\\') => out.push(b'\\'),
                Some(other) => {
                    out.push(b'\\');
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                }
                None => out.push(b'\\'),
            }
        } else {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

/// Chip-generic M1–M5 ADT watchpoint preset resolver for hardware video/media blocks (`AVE`, `AVD`,
/// `SCALER0`, `JPEG0/1`, `all-video`, or arbitrary `node:<name>` under `/arm-io`).
///
/// Automatically skips any `reg` window overlapping `/arm-io/pmgr` (such as shared PMGR/FPAG pages)
/// and splits unified `AVD v4` apertures (`> 16 MiB`) around bulk Cortex-M3 `IMEM`/`DMEM` and
/// embedded `dart-avd` (`§9.7.4`) so control/PIODMA captures stay lossless.
pub(crate) fn resolve_adt_watch_preset(
    adt: &AdtView<'_>,
    target: &str,
    mode_flags: u32,
    include_dart: bool,
    dump_len: u32,
    start_id: u16,
) -> Result<Vec<(String, WatchSpec)>> {
    let mut pmgr_regs = [DtbMemRegion::default(); 16];
    let pmgr_n = adt.node_regs("/arm-io/pmgr", &mut pmgr_regs);
    let overlaps_pmgr = |r: DtbMemRegion| -> bool {
        let r_end = r.base.saturating_add(r.size);
        pmgr_regs[..pmgr_n].iter().any(|p| {
            let p_end = p.base.saturating_add(p.size);
            p.size != 0 && r.base < p_end && p.base < r_end
        })
    };

    let targets: Vec<(String, bool, bool)> = match target {
        "ave" => vec![("/arm-io/ave".into(), false, true), ("/arm-io/dart-ave".into(), true, false)],
        "avd" => vec![("/arm-io/avd".into(), false, true), ("/arm-io/dart-avd".into(), true, false)],
        "scaler0" | "scaler" => vec![("/arm-io/scaler0".into(), false, true), ("/arm-io/dart-scaler".into(), true, false)],
        "jpeg" => vec![
            ("/arm-io/jpeg0".into(), false, true),
            ("/arm-io/dart-jpeg0".into(), true, false),
            ("/arm-io/jpeg1".into(), false, false),
            ("/arm-io/dart-jpeg1".into(), true, false),
        ],
        "all-video" => vec![
            ("/arm-io/ave".into(), false, false),
            ("/arm-io/dart-ave".into(), true, false),
            ("/arm-io/avd".into(), false, false),
            ("/arm-io/dart-avd".into(), true, false),
            ("/arm-io/scaler0".into(), false, false),
            ("/arm-io/dart-scaler".into(), true, false),
        ],
        other => {
            let Some(name) = other.strip_prefix("node:").filter(|s| !s.is_empty()) else {
                return Err(format!(
                    "unknown watch preset `{other}` (use ave|avd|scaler0|jpeg|all-video|node:<name>)"
                ));
            };
            vec![
                (format!("/arm-io/{name}"), false, true),
                (format!("/arm-io/dart-{name}"), true, false),
            ]
        }
    };

    let mut out = Vec::new();
    let mut next_id = start_id;
    let mut regs = [DtbMemRegion::default(); 16];
    for (path, is_dart, required) in targets {
        if is_dart && !include_dart {
            continue;
        }
        let n = adt.node_regs(&path, &mut regs);
        if n == 0 {
            if required {
                return Err(format!("ADT node `{path}` has no translated `reg` ranges"));
            }
            continue;
        }
        let short = path.strip_prefix("/arm-io/").unwrap_or(&path);
        if is_dart {
            let r = regs[0];
            if r.size != 0 && !overlaps_pmgr(r) {
                out.push((
                    format!("{short}[0](dart)"),
                    WatchSpec {
                        id: next_id,
                        flags: watch_flags::DART_SNOOP | watch_flags::TRACE,
                        pa_base: r.base,
                        len: r.size.max(0x4000),
                        dump_len: 0,
                        mask: 0,
                        match_val: 0,
                    },
                ));
                next_id = next_id.wrapping_add(1);
            }
        } else {
            let is_raw_node = target.starts_with("node:");
            let ctrl_flags = mode_flags & !watch_flags::DOORBELL_DUMP;
            for (idx, &r) in regs[..n].iter().enumerate() {
                if r.size == 0 || overlaps_pmgr(r) {
                    continue;
                }
                // `AVD v4` unified 20+ MiB aperture embeds `dart-avd` (+0x1020000..+0x1040000) and
                // Cortex-M3 bulk IMEM/DMEM (+0x1080000..+0x10a0000); split into lossless control &
                // PIODMA windows unless raw `node:avd` was requested (`§9.7.4`).
                if !is_raw_node && short == "avd" && idx == 0 && r.size > 0x140_0000 {
                    let slices: &[(&str, u64, u64, bool)] = &[
                        ("avd[0].fabric", 0x000_0000, 0x0_4000, false),
                        ("avd[0].ads",    0x100_0000, 0x0_4000, false),
                        ("avd[0].piodma", 0x107_0000, 0x1_0000, true),
                        ("avd[0].m3q",    0x109_6c00, 0x0_0500, false),
                        ("avd[0].m3ctrl", 0x10a_8000, 0x0_4000, false),
                        ("avd[0].core",   0x110_0000, 0x4_0000, true),
                        ("avd[0].wrap",   0x140_0000, 0x0_4000, false),
                    ];
                    for &(label, off, sz, allow_db) in slices {
                        if off.saturating_add(sz) <= r.size {
                            out.push((
                                label.to_string(),
                                WatchSpec {
                                    id: next_id,
                                    flags: if allow_db { mode_flags } else { ctrl_flags },
                                    pa_base: r.base + off,
                                    len: sz,
                                    dump_len: if allow_db { dump_len } else { 0 },
                                    mask: 0,
                                    match_val: 0,
                                },
                            ));
                            next_id = next_id.wrapping_add(1);
                        }
                    }
                    continue;
                }
                // Keep `DOORBELL_DUMP` scoped to mailbox/PIODMA blocks (`ave[2]`, `scaler0[1]`)
                // so fabric/QoS register writes never trigger unnecessary DMA scans.
                let allow_db = is_raw_node
                    || !matches!((short, idx), ("ave", 0 | 1 | 4) | ("scaler0", 0 | 2 | 3));
                out.push((
                    format!("{short}[{idx}]"),
                    WatchSpec {
                        id: next_id,
                        flags: if allow_db { mode_flags } else { ctrl_flags },
                        pa_base: r.base,
                        len: r.size,
                        dump_len: if allow_db { dump_len } else { 0 },
                        mask: 0,
                        match_val: 0,
                    },
                ));
                next_id = next_id.wrapping_add(1);
            }
        }
    }
    if out.is_empty() {
        return Err(format!("watch preset `{target}` matched 0 watchable MMIO/DART windows"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb_host::CdcIo;
    use makepad_os_core::{
        ota::{verify_frame, OtaAck, OtaStatus, PushKind},
    };
    use makepad_os_apple_core::hv_wire::{encode_reply_frame, HvMode, GuestState};
    use std::io::{self, Cursor, Read, Write};

    #[test]
    fn probe_rpc_handles_ack_and_reply_in_same_usb_packet() {
        struct MockTarget {
            rx: Vec<u8>,
            tx: Cursor<Vec<u8>>,
        }
        impl CdcIo for MockTarget {
            fn readable(&self) -> io::Result<bool> {
                Ok((self.tx.position() as usize) < self.tx.get_ref().len())
            }
        }
        impl Read for MockTarget {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.tx.read(buf)
            }
        }
        impl Write for MockTarget {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.rx.extend_from_slice(buf);
                if let Ok((hdr, payload)) = verify_frame(&self.rx) {
                    assert_eq!(hdr.push_kind(), Some(PushKind::ProbeRpc));
                    let req = HvRequest::decode(payload).unwrap();
                    assert_eq!(req, HvRequest::PingInfo);
                    let info = PingInfoReply {
                        mode: HvMode::HvEl2,
                        guest_state: GuestState::Paused,
                        el: 2,
                        chip_id: 0x8132,
                        watch_count: 1,
                        ring_used: 0,
                        ring_drops: 0,
                        guest_pc: 0x100_0000_0000,
                        guest_esr: 0,
                        guest_far: 0,
                        guest_hpfar: 0,
                    };
                    let mut body = [0u8; 64];
                    let bn = info.encode(&mut body).unwrap();
                    let mut frame = [0u8; 128];
                    let fn_len = encode_reply_frame(req.op(), HvStatus::Ok, &body[..bn], &mut frame).unwrap();
                    // Concatenate noisy log prefix + OtaAck + HvReplyFrame in ONE single buffer!
                    let mut combined = b"console-noise\n".to_vec();
                    combined.extend_from_slice(&OtaAck::new(OtaStatus::Ok, hdr.seq, 5, fn_len as u32).to_bytes());
                    combined.extend_from_slice(&frame[..fn_len]);
                    self.tx = Cursor::new(combined);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut req_buf = [0u8; 64];
        let n = HvRequest::PingInfo.encode(&mut req_buf).unwrap();
        let mut peer = MockTarget { rx: Vec::new(), tx: Cursor::new(Vec::new()) };
        let reply = usb_host::probe_rpc_on_port(&mut peer, &req_buf[..n]).unwrap();
        let (rhdr, rbody) = decode_reply_frame(&reply).unwrap();
        assert_eq!(rhdr.status, HvStatus::Ok);
        let parsed = PingInfoReply::decode(rbody).unwrap();
        assert_eq!(parsed.chip_id, 0x8132);
        assert_eq!(parsed.mode, HvMode::HvEl2);
    }

    #[test]
    fn formats_trace_stream_cleanly() {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 256];
        let recs = [
            TraceRecord::Mmio {
                ts_ticks: 42,
                cpu: 0,
                is_write: true,
                width: 4,
                watch_id: 2,
                ipa: 0x4_2105_0000,
                pc: 0x1000,
                val: 0x1,
            },
            TraceRecord::DartUpdate {
                ts_ticks: 43,
                dart_pa: 0x4_2108_0000,
                sid: 0,
                level: 2,
                iova: 0x1000_4000,
                pte: 0xfff0_0001_010a_0001,
            },
            TraceRecord::DmaDump {
                ts_ticks: 44,
                trigger_ipa: 0x4_2105_0000,
                iova: 0x1000_4000,
                pa: 0x101_0a00_4000,
                bytes: &[0xde, 0xad, 0xbe, 0xef],
            },
        ];
        for r in recs {
            let n = r.encode(&mut tmp).unwrap();
            raw.extend_from_slice(&tmp[..n]);
        }
        let mut out = Vec::new();
        assert_eq!(format_trace_stream(&raw, &mut out).unwrap(), 3);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("W4 ipa=0x421050000 val=0x1"));
        assert!(text.contains("DART dart=0x421080000 sid=0 L2 iova=0x10004000"));
        assert!(text.contains("DMA trigger=0x421050000 iova=0x10004000 pa=0x1010a004000 len=4"));
        assert!(text.contains("de ad be ef"));
    }

    #[test]
    fn watch_preset_resolves_video_engines_and_skips_shared_pmgr_pages() {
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
        fn regs_bytes(pairs: &[(u64, u64)]) -> Vec<u8> {
            pairs.iter().flat_map(|(b, s)| [b.to_le_bytes(), s.to_le_bytes()].concat()).collect()
        }
        let u32_2 = 2u32.to_le_bytes();
        let ranges = [0u64.to_le_bytes(), 0x2_0000_0000u64.to_le_bytes(), 0x4_0000_0000u64.to_le_bytes()].concat();

        let pmgr = adt_node("pmgr", &[("reg", &regs_bytes(&[(0x1_8070_0000, 0xcc000)]))], &[]);
        // AVE has 4 private regs + reg[3] overlapping PMGR (0x3_8070_8000) which MUST be skipped!
        let ave = adt_node(
            "ave",
            &[("reg", &regs_bytes(&[
                (0x2_2110_0000, 0x45c000),
                (0x2_2180_0000, 0x800000),
                (0x2_2105_0000, 0x4000),
                (0x1_8070_8000, 0x4000),
                (0x2_2000_0000, 0x1000000),
            ]))],
            &[],
        );
        let dart_ave = adt_node(
            "dart-ave",
            &[("reg", &regs_bytes(&[(0x2_2108_0000, 0xc000), (0x1_8079_c000, 0x4000)]))],
            &[],
        );
        let avd = adt_node("avd", &[("reg", &regs_bytes(&[(0x1_a000_0000, 0x1404000)]))], &[]);
        let dart_avd = adt_node("dart-avd", &[("reg", &regs_bytes(&[(0x1_a102_0000, 0x20000)]))], &[]);
        let scaler0 = adt_node("scaler0", &[("reg", &regs_bytes(&[(0x3_0500_0000, 0x38000)]))], &[]);
        let dart_scaler = adt_node("dart-scaler", &[("reg", &regs_bytes(&[(0x3_0526_0000, 0x20000)]))], &[]);

        let arm_io = adt_node(
            "arm-io",
            &[("#address-cells", &u32_2), ("#size-cells", &u32_2), ("ranges", &ranges)],
            &[pmgr, ave, dart_ave, avd, dart_avd, scaler0, dart_scaler],
        );
        let root = adt_node("device-tree", &[("#address-cells", &u32_2), ("#size-cells", &u32_2)], &[arm_io]);
        let adt = AdtView::parse(&root).unwrap();

        let ave_specs = resolve_adt_watch_preset(
            &adt,
            "ave",
            watch_flags::WRITE | watch_flags::TRACE | watch_flags::DOORBELL_DUMP,
            true,
            64,
            100,
        )
        .unwrap();
        assert_eq!(ave_specs.len(), 5, "4 non-PMGR AVE regs + 1 dart-ave snooper");
        assert!(ave_specs.iter().all(|(_, w)| w.pa_base != 0x3_8070_8000), "shared PMGR reg must be skipped");
        assert_eq!(ave_specs[0].1.pa_base, 0x4_2110_0000);
        assert_eq!(ave_specs[0].1.flags & watch_flags::DOORBELL_DUMP, 0, "AVE QoS/core skips DOORBELL_DUMP");
        assert_ne!(ave_specs[2].1.flags & watch_flags::DOORBELL_DUMP, 0, "AVE ASC mailbox keeps DOORBELL_DUMP");
        assert_eq!(ave_specs[4].1.pa_base, 0x4_2108_0000);
        assert_eq!(ave_specs[4].1.flags, watch_flags::DART_SNOOP | watch_flags::TRACE);

        let all = resolve_adt_watch_preset(&adt, "all-video", watch_flags::WRITE | watch_flags::TRACE, true, 0, 200).unwrap();
        assert_eq!(all.len(), 15, "AVE(4+1) + AVD(7 lossless slices + 1 dart) + SCALER0(1+1)");
        assert_eq!(all.first().unwrap().1.id, 200);
        assert_eq!(all.last().unwrap().1.id, 214);
        assert!(all.iter().any(|(name, w)| name == "avd[0].m3q" && w.pa_base == 0x3_a109_6c00), "AVD M3 job queue watched");
        assert!(all.iter().all(|(_, w)| w.pa_base != 0x3_a108_0000 && w.pa_base != 0x3_a109_4000), "AVD bulk IMEM/DMEM excluded");

        let custom = resolve_adt_watch_preset(&adt, "node:avd", watch_flags::READ | watch_flags::TRACE, false, 0, 50).unwrap();
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].1.pa_base, 0x3_a000_0000);

        assert_eq!(unescape_console_text(r"ls -la\n\c\d\\"), b"ls -la\n\x03\x04\\");
    }
}
