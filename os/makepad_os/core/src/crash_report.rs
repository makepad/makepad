#![forbid(unsafe_code)]
//! Structured kernel & domain crash-report parser, diagnostic dumper, and
//! bounded (`<= 200` byte) QR payload formatter.
//!
//! Strictly `#![no_std]` and allocation-free so the UEFI loader, kernel,
//! `jit_host`, `makepad-os-wm`, and `apps/wm` share the exact same schema.

use core::fmt::{self, Write};

use crate::abi::{
    crc32_ieee, FaultContext, FAULT_VEC_BREAKPOINT, FAULT_VEC_DIVIDE,
    FAULT_VEC_GENERAL_PROTECTION, FAULT_VEC_INVALID_OPCODE, FAULT_VEC_KICK,
    FAULT_VEC_PAGE_FAULT, FAULT_VEC_SIMD,
};

pub const MAX_CRASH_FRAMES: usize = 32;
/// Guaranteed to fit `makepad_qr::Qr::encode` Level M (max 213 bytes at v10).
pub const MAX_QR_PAYLOAD_BYTES: usize = 200;

const QR_CRC_SUFFIX_LEN: usize = 13; // "|crc=" (5) + 8 lowercase hex chars
const QR_BODY_BUDGET: usize = MAX_QR_PAYLOAD_BYTES - QR_CRC_SUFFIX_LEN;
const LINE_BUF_CAP: usize = 320;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashSource {
    KernelPanic = 1,
    KernelFault = 2,
    DomainCrash = 3,
}

impl CrashSource {
    pub const fn short_code(self) -> char {
        match self {
            Self::KernelPanic => 'K',
            Self::KernelFault => 'F',
            Self::DomainCrash => 'D',
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::KernelPanic => "Kernel Panic",
            Self::KernelFault => "Kernel Fault",
            Self::DomainCrash => "App Domain Crash",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BacktraceFrame {
    pub pc: u64,
    pub module_offset: u64,
    pub sym_len: u8,
    pub sym: [u8; 64],
}

impl Default for BacktraceFrame {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl BacktraceFrame {
    pub const EMPTY: Self = Self {
        pc: 0,
        module_offset: 0,
        sym_len: 0,
        sym: [0u8; 64],
    };

    pub fn new(pc: u64, module_offset: u64, sym: &str) -> Self {
        let mut out = Self {
            pc,
            module_offset,
            sym_len: 0,
            sym: [0u8; 64],
        };
        out.set_sym(sym);
        out
    }

    pub fn set_sym(&mut self, s: &str) {
        let n = copy_utf8_prefix(s, &mut self.sym);
        self.sym_len = n as u8;
    }

    pub fn sym_str(&self) -> &str {
        let n = (self.sym_len as usize).min(self.sym.len());
        core::str::from_utf8(&self.sym[..n]).unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashReport {
    pub source: CrashSource,
    /// `0 = A`, `1 = B`.
    pub boot_slot: u8,
    pub boot_epoch: u64,
    /// `0` for kernel.
    pub domain_id: u32,
    /// `FAULT_VEC_*` (0, 3, 6, 13, 14, 19) or `u64::MAX` for a Rust panic.
    pub fault_vector: u64,
    pub error_code: u64,
    /// `RIP` (x86_64) or `ELR_EL1` (aarch64).
    pub pc: u64,
    /// `CR2` (x86_64) or `FAR_EL1` (aarch64).
    pub fault_addr: u64,
    pub sp: u64,
    pub fp: u64,
    pub frame_count: u8,
    pub frames: [BacktraceFrame; MAX_CRASH_FRAMES],
    pub summary_len: u8,
    pub summary: [u8; 160],
}

impl Default for CrashReport {
    fn default() -> Self {
        Self::empty(CrashSource::KernelPanic)
    }
}

impl CrashReport {
    pub const fn empty(source: CrashSource) -> Self {
        Self {
            source,
            boot_slot: 0,
            boot_epoch: 0,
            domain_id: 0,
            fault_vector: u64::MAX,
            error_code: 0,
            pc: 0,
            fault_addr: 0,
            sp: 0,
            fp: 0,
            frame_count: 0,
            frames: [BacktraceFrame::EMPTY; MAX_CRASH_FRAMES],
            summary_len: 0,
            summary: [0u8; 160],
        }
    }

    pub fn from_fault_context(
        source: CrashSource,
        boot_slot: u8,
        boot_epoch: u64,
        domain_id: u32,
        ctx: &FaultContext,
        summary: &str,
    ) -> Self {
        let mut report = Self::empty(source);
        report.boot_slot = boot_slot & 1;
        report.boot_epoch = boot_epoch;
        report.domain_id = domain_id;
        report.fault_vector = ctx.vector;
        report.error_code = ctx.error_code;
        report.pc = ctx.rip;
        report.fault_addr = ctx.cr2;
        report.sp = ctx.rsp;
        report.fp = ctx.rbp;
        report.set_summary(summary);
        report
    }

    pub const fn fault_vector_name(vector: u64) -> &'static str {
        match vector {
            FAULT_VEC_DIVIDE => "#DE Divide Error",
            FAULT_VEC_BREAKPOINT => "#BP Breakpoint",
            FAULT_VEC_INVALID_OPCODE => "#UD Invalid Opcode",
            FAULT_VEC_GENERAL_PROTECTION => "#GP General Protection",
            FAULT_VEC_PAGE_FAULT => "#PF Page Fault",
            FAULT_VEC_SIMD => "#XM SIMD Exception",
            FAULT_VEC_KICK => "Thread Kick",
            u64::MAX => "Rust Panic",
            _ => "CPU Exception",
        }
    }

    pub const fn slot_char(&self) -> char {
        if self.boot_slot == 0 {
            'A'
        } else {
            'B'
        }
    }

    pub fn set_summary(&mut self, s: &str) {
        let n = copy_utf8_prefix(s, &mut self.summary);
        self.summary_len = n as u8;
    }

    pub fn summary_str(&self) -> &str {
        let n = (self.summary_len as usize).min(self.summary.len());
        core::str::from_utf8(&self.summary[..n]).unwrap_or("")
    }

    pub fn frames_slice(&self) -> &[BacktraceFrame] {
        let n = (self.frame_count as usize).min(MAX_CRASH_FRAMES);
        &self.frames[..n]
    }

    pub fn push_frame(&mut self, frame: BacktraceFrame) -> bool {
        let idx = self.frame_count as usize;
        if idx >= MAX_CRASH_FRAMES {
            return false;
        }
        self.frames[idx] = frame;
        self.frame_count += 1;
        true
    }

    /// Parse a Pstore ring pair `(older, newer)` into the most recent structured `CrashReport`.
    ///
    /// Handles both linear (`newer.is_empty()`) and wrapped rings, including lines
    /// split across the `older`/`newer` boundary, without any heap allocation.
    pub fn parse_from_pstore(older: &[u8], newer: &[u8]) -> Option<Self> {
        let mut cursor = RingCursor::new(older, newer);
        let mut line_buf = [0u8; LINE_BUF_CAP];
        let mut current: Option<CrashReport> = None;

        while let Some(line_len) = cursor.next_line(&mut line_buf) {
            let line = match core::str::from_utf8(&line_buf[..line_len]) {
                Ok(s) => s.trim(),
                Err(_) => continue,
            };
            if line.is_empty() {
                continue;
            }

            if let Some(started) = try_start_record(line) {
                current = Some(started);
                continue;
            }

            if let Some(report) = current.as_mut() {
                parse_continuation_line(report, line);
            }
        }

        current
    }

    /// Format compact machine-readable payload (`<= 200` bytes) for QR scanning:
    /// `MKPCRASH1|s=K|sl=A|ep=42|v=14|pc=ffffffff8012ab34|cr2=0|bt=12ab34,129010,104400|crc=deadbeef`
    pub fn format_qr_payload(&self, out: &mut [u8; MAX_QR_PAYLOAD_BYTES]) -> usize {
        let mut body = FixedBuf::new(&mut out[..QR_BODY_BUDGET]);
        let _ = write!(
            body,
            "MKPCRASH1|s={}|sl={}|ep={}",
            self.source.short_code(),
            self.slot_char(),
            self.boot_epoch,
        );
        if self.domain_id != 0 {
            let _ = write!(body, "|d={}", self.domain_id);
        }
        if self.fault_vector == u64::MAX {
            let _ = body.write_str("|v=P");
        } else {
            let _ = write!(body, "|v={}", self.fault_vector);
        }
        let _ = write!(body, "|pc={:x}|cr2={:x}", self.pc, self.fault_addr);

        let mut wrote_bt_prefix = false;
        for frame in self.frames_slice() {
            let val = if frame.module_offset != 0 {
                frame.module_offset
            } else {
                frame.pc
            };
            let mut hex_tmp = [0u8; 16];
            let hex_len = write_lower_hex(val, &mut hex_tmp);
            let sep_len = if wrote_bt_prefix { 1 } else { 4 }; // "," or "|bt="
            if body.len + sep_len + hex_len > QR_BODY_BUDGET {
                break;
            }
            if !wrote_bt_prefix {
                let _ = body.write_str("|bt=");
                wrote_bt_prefix = true;
            } else {
                let _ = body.write_str(",");
            }
            let _ = body.write_bytes(&hex_tmp[..hex_len]);
        }

        let body_len = body.len;
        let crc = crc32_ieee(&out[..body_len]);
        let mut tail = FixedBuf::new(&mut out[body_len..body_len + QR_CRC_SUFFIX_LEN]);
        let _ = write!(tail, "|crc={:08x}", crc);
        body_len + tail.len
    }

    /// Verify the trailing `|crc=XXXXXXXX` IEEE CRC-32 of a formatted QR payload.
    pub fn verify_qr_payload_crc(payload: &[u8]) -> bool {
        if payload.len() <= QR_CRC_SUFFIX_LEN || payload.len() > MAX_QR_PAYLOAD_BYTES {
            return false;
        }
        let split = payload.len() - QR_CRC_SUFFIX_LEN;
        if &payload[split..split + 5] != b"|crc=" {
            return false;
        }
        let Ok(hex_str) = core::str::from_utf8(&payload[split + 5..]) else {
            return false;
        };
        let Some(expected) = parse_hex_u64(hex_str) else {
            return false;
        };
        expected == crc32_ieee(&payload[..split]) as u64
    }

    /// Format full human-readable diagnostic log (header, registers, numbered frames, summary)
    /// into any `core::fmt::Write`.
    pub fn write_full_dump(&self, w: &mut dyn fmt::Write) -> fmt::Result {
        writeln!(
            w,
            "=== MakepadOS Crash Report ({}) ===",
            self.source.label()
        )?;
        writeln!(
            w,
            "Slot: {}  Epoch: {}  Domain: {}  Vector: {} ({})",
            self.slot_char(),
            self.boot_epoch,
            self.domain_id,
            if self.fault_vector == u64::MAX {
                "PANIC"
            } else {
                Self::fault_vector_name(self.fault_vector)
            },
            self.fault_vector,
        )?;
        if !self.summary_str().is_empty() {
            writeln!(w, "Summary: {}", self.summary_str())?;
        }
        writeln!(
            w,
            "Registers:\n  PC/RIP:  {:#018x}\n  CR2/FAR: {:#018x}\n  SP:      {:#018x}\n  FP:      {:#018x}\n  ERR:     {:#018x}",
            self.pc, self.fault_addr, self.sp, self.fp, self.error_code
        )?;
        let frames = self.frames_slice();
        writeln!(w, "Backtrace ({} frame(s)):", frames.len())?;
        for (idx, frame) in frames.iter().enumerate() {
            let sym = frame.sym_str();
            if sym.is_empty() {
                writeln!(
                    w,
                    "  #{:02} {:#018x} (+{:#x})",
                    idx, frame.pc, frame.module_offset
                )?;
            } else {
                writeln!(
                    w,
                    "  #{:02} {:#018x} (+{:#x}) {}",
                    idx, frame.pc, frame.module_offset, sym
                )?;
            }
        }
        let mut qr_buf = [0u8; MAX_QR_PAYLOAD_BYTES];
        let qr_len = self.format_qr_payload(&mut qr_buf);
        if let Ok(qr_str) = core::str::from_utf8(&qr_buf[..qr_len]) {
            writeln!(w, "QR: {}", qr_str)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Zero-alloc ring-pair line reader & token parsers
// ---------------------------------------------------------------------------

struct RingCursor<'a> {
    older: &'a [u8],
    newer: &'a [u8],
    pos: usize,
}

impl<'a> RingCursor<'a> {
    const fn new(older: &'a [u8], newer: &'a [u8]) -> Self {
        Self {
            older,
            newer,
            pos: 0,
        }
    }

    fn total_len(&self) -> usize {
        self.older.len() + self.newer.len()
    }

    fn byte_at(&self, idx: usize) -> u8 {
        if idx < self.older.len() {
            self.older[idx]
        } else {
            self.newer[idx - self.older.len()]
        }
    }

    fn next_line(&mut self, dst: &mut [u8; LINE_BUF_CAP]) -> Option<usize> {
        let total = self.total_len();
        if self.pos >= total {
            return None;
        }
        let mut out_len = 0usize;
        while self.pos < total {
            let b = self.byte_at(self.pos);
            self.pos += 1;
            if b == b'\n' {
                break;
            }
            if b == b'\r' || b == 0 {
                continue;
            }
            if out_len < dst.len() {
                dst[out_len] = b;
                out_len += 1;
            }
        }
        Some(out_len)
    }
}

fn try_start_record(line: &str) -> Option<CrashReport> {
    let (base_source, rest) = if let Some(r) = line.strip_prefix("[PANIC]") {
        (CrashSource::KernelPanic, r.trim())
    } else if let Some(r) = line.strip_prefix("[FAULT]") {
        (CrashSource::KernelFault, r.trim())
    } else if let Some(r) = line.strip_prefix("[DOMAIN-CRASH]") {
        (CrashSource::DomainCrash, r.trim())
    } else if let Some(r) = line.strip_prefix("[APP-CRASH]") {
        (CrashSource::DomainCrash, r.trim())
    } else if let Some(r) = line.strip_prefix("[CRASH]") {
        (CrashSource::KernelFault, r.trim())
    } else {
        return None;
    };

    let mut report = CrashReport::empty(base_source);
    apply_kv_tokens(&mut report, rest);

    if report.source == CrashSource::KernelPanic && report.fault_vector != u64::MAX {
        report.source = CrashSource::KernelFault;
    }

    if let Some(pos) = rest.find("panicked at") {
        report.set_summary(&rest[pos..]);
    } else if let Some(pos) = rest.find("CPU exception") {
        report.set_summary(&rest[pos..]);
    } else if !rest.is_empty() && report.summary_len == 0 {
        report.set_summary(rest);
    }

    Some(report)
}

fn parse_continuation_line(report: &mut CrashReport, line: &str) {
    if let Some(after) = line.strip_prefix('#') {
        if let Some(frame) = parse_numbered_frame(after) {
            report.push_frame(frame);
            return;
        }
    }
    if let Some(after) = line.strip_prefix("bt:").or_else(|| line.strip_prefix("BT:")) {
        for tok in after.split(|c: char| c.is_ascii_whitespace() || c == ',') {
            let tok = tok.trim();
            if tok.is_empty() {
                continue;
            }
            if let Some(pc) = parse_u64_auto(tok) {
                report.push_frame(BacktraceFrame::new(pc, 0, ""));
            }
        }
        return;
    }
    if let Some(after) = line.strip_prefix("frame ").or_else(|| line.strip_prefix("FRAME ")) {
        if let Some(colon) = after.find(':') {
            let body = after[colon + 1..].trim();
            if let Some(frame) = parse_frame_body(body) {
                report.push_frame(frame);
                return;
            }
        }
    }
    if let Some(msg) = line
        .strip_prefix("summary=")
        .or_else(|| line.strip_prefix("msg="))
        .or_else(|| line.strip_prefix("Summary:"))
    {
        report.set_summary(msg.trim());
        return;
    }

    apply_kv_tokens(report, line);
}

fn parse_numbered_frame(after_hash: &str) -> Option<BacktraceFrame> {
    let mut parts = after_hash.split_whitespace();
    let idx_tok = parts.next()?.trim_end_matches(':');
    let _idx = parse_dec_u64(idx_tok)?;
    let rest = after_hash[after_hash.find(idx_tok)? + idx_tok.len()..]
        .trim_start_matches(':')
        .trim();
    parse_frame_body(rest)
}

fn parse_frame_body(body: &str) -> Option<BacktraceFrame> {
    if body.contains("pc=") {
        let mut pc = None;
        let mut off = 0u64;
        let mut sym = "";
        for tok in body.split_whitespace() {
            if let Some(v) = tok.strip_prefix("pc=") {
                pc = parse_u64_auto(v);
            } else if let Some(v) = tok.strip_prefix("off=").or_else(|| tok.strip_prefix("offset=")) {
                if let Some(parsed) = parse_u64_auto(v) {
                    off = parsed;
                }
            } else if let Some(v) = tok.strip_prefix("sym=") {
                sym = v;
            }
        }
        return Some(BacktraceFrame::new(pc?, off, sym));
    }

    let mut iter = body.split_whitespace();
    let pc_tok = iter.next()?;
    let pc = parse_u64_auto(pc_tok)?;
    let mut off = 0u64;
    let mut sym_start: Option<&str> = None;

    if let Some(second) = iter.next() {
        let stripped = second.trim_matches(|c| c == '(' || c == ')');
        if let Some(hex_off) = stripped.strip_prefix('+') {
            if let Some(parsed) = parse_u64_auto(hex_off) {
                off = parsed;
                sym_start = iter.next();
            } else {
                sym_start = Some(second);
            }
        } else {
            sym_start = Some(second);
        }
    }

    let sym = if let Some(first_sym) = sym_start {
        if let Some(pos) = body.find(first_sym) {
            body[pos..].trim()
        } else {
            first_sym
        }
    } else {
        ""
    };

    Some(BacktraceFrame::new(pc, off, sym))
}

fn apply_kv_tokens(report: &mut CrashReport, line: &str) {
    for raw_tok in line.split_whitespace() {
        let tok = raw_tok.trim_end_matches(|c| c == ',' || c == ';');
        let Some(eq) = tok.find('=') else {
            continue;
        };
        let key = &tok[..eq];
        let val = &tok[eq + 1..];
        if val.is_empty() {
            continue;
        }

        if eq_ignore_ascii_case(key, "source") || eq_ignore_ascii_case(key, "src") {
            if eq_ignore_ascii_case(val, "domain") || eq_ignore_ascii_case(val, "app") {
                report.source = CrashSource::DomainCrash;
            } else if eq_ignore_ascii_case(val, "fault") {
                report.source = CrashSource::KernelFault;
            } else if eq_ignore_ascii_case(val, "panic") {
                report.source = CrashSource::KernelPanic;
            }
        } else if eq_ignore_ascii_case(key, "slot") || eq_ignore_ascii_case(key, "sl") {
            if eq_ignore_ascii_case(val, "A") || val == "0" {
                report.boot_slot = 0;
            } else if eq_ignore_ascii_case(val, "B") || val == "1" {
                report.boot_slot = 1;
            }
        } else if eq_ignore_ascii_case(key, "epoch") || eq_ignore_ascii_case(key, "ep") {
            if let Some(v) = parse_u64_auto(val) {
                report.boot_epoch = v;
            }
        } else if eq_ignore_ascii_case(key, "domain") || eq_ignore_ascii_case(key, "dom") {
            if let Some(v) = parse_u64_auto(val) {
                report.domain_id = v as u32;
                if report.domain_id != 0 {
                    report.source = CrashSource::DomainCrash;
                }
            }
        } else if eq_ignore_ascii_case(key, "vector") || eq_ignore_ascii_case(key, "vec") {
            if let Some(v) = parse_u64_auto(val) {
                report.fault_vector = v;
            }
        } else if eq_ignore_ascii_case(key, "error")
            || eq_ignore_ascii_case(key, "err")
            || eq_ignore_ascii_case(key, "esr")
        {
            if let Some(v) = parse_u64_auto(val) {
                report.error_code = v;
            }
        } else if eq_ignore_ascii_case(key, "rip")
            || eq_ignore_ascii_case(key, "elr")
            || eq_ignore_ascii_case(key, "pc")
        {
            if let Some(v) = parse_u64_auto(val) {
                report.pc = v;
            }
        } else if eq_ignore_ascii_case(key, "cr2")
            || eq_ignore_ascii_case(key, "far")
            || eq_ignore_ascii_case(key, "fault_addr")
        {
            if let Some(v) = parse_u64_auto(val) {
                report.fault_addr = v;
            }
        } else if eq_ignore_ascii_case(key, "rsp") || eq_ignore_ascii_case(key, "sp") {
            if let Some(v) = parse_u64_auto(val) {
                report.sp = v;
            }
        } else if eq_ignore_ascii_case(key, "rbp")
            || eq_ignore_ascii_case(key, "fp")
            || eq_ignore_ascii_case(key, "x29(fp)")
        {
            if let Some(v) = parse_u64_auto(val) {
                report.fp = v;
            }
        }
    }
}

fn eq_ignore_ascii_case(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn parse_u64_auto(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        parse_hex_u64(hex)
    } else {
        parse_dec_u64(s)
    }
}

fn parse_dec_u64(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0u64;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(acc)
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    let mut acc = 0u64;
    for b in s.bytes() {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u64,
            b'a'..=b'f' => (b - b'a' + 10) as u64,
            b'A'..=b'F' => (b - b'A' + 10) as u64,
            _ => return None,
        };
        acc = (acc << 4) | digit;
    }
    Some(acc)
}

fn write_lower_hex(mut val: u64, out: &mut [u8; 16]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if val == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 16];
    let mut n = 0usize;
    while val != 0 {
        tmp[n] = HEX[(val & 0xf) as usize];
        val >>= 4;
        n += 1;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

fn copy_utf8_prefix(s: &str, dst: &mut [u8]) -> usize {
    let bytes = s.as_bytes();
    let mut n = bytes.len().min(dst.len());
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    dst[..n].copy_from_slice(&bytes[..n]);
    if n < dst.len() {
        dst[n..].fill(0);
    }
    n
}

struct FixedBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FixedBuf<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> fmt::Result {
        let avail = self.buf.len().saturating_sub(self.len);
        let n = bytes.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

impl<'a> fmt::Write for FixedBuf<'a> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::Pstore;

    #[test]
    fn crash_report_parse_pstore_wrapped_and_unwrapped() {
        // 1. Unwrapped pstore ring with a kernel #PF exception + frames.
        let mut raw = std::vec![0u8; 4096];
        {
            let mut p = Pstore::open(&mut raw).expect("pstore open");
            p.append(
                b"[PANIC] epoch=42 slot=B core=2 tid=7 CPU exception vector=14 error=0x2 rip=0xffffffff8012ab34 rsp=0xffff80000008ff10 cr2=0x0000000000000018\n\
                  rax=0x0 rbp=0xffff80000008ff80\n\
                  #0 0xffffffff8012ab34 (+0x12ab34) kernel::mm::page_fault\n\
                  #1 0xffffffff80129010 (+0x129010) kernel::arch::x86_64::idt::dispatch\n",
            );
            p.end_record();
            let (older, newer) = p.text();
            assert!(newer.is_empty());
            let rep = CrashReport::parse_from_pstore(older, newer).expect("parsed unwrapped #PF");
            assert_eq!(rep.source, CrashSource::KernelFault);
            assert_eq!(rep.boot_slot, 1);
            assert_eq!(rep.boot_epoch, 42);
            assert_eq!(rep.fault_vector, FAULT_VEC_PAGE_FAULT);
            assert_eq!(rep.error_code, 0x2);
            assert_eq!(rep.pc, 0xffff_ffff_8012_ab34);
            assert_eq!(rep.fault_addr, 0x18);
            assert_eq!(rep.sp, 0xffff_8000_0008_ff10);
            assert_eq!(rep.fp, 0xffff_8000_0008_ff80);
            assert_eq!(rep.frame_count, 2);
            assert_eq!(rep.frames[0].pc, 0xffff_ffff_8012_ab34);
            assert_eq!(rep.frames[0].module_offset, 0x12ab34);
            assert_eq!(rep.frames[0].sym_str(), "kernel::mm::page_fault");
            assert_eq!(rep.frames[1].pc, 0xffff_ffff_8012_9010);
        }

        // 2. Wrapped pstore ring: fill past capacity so the newer Rust panic record straddles the wrap.
        let mut small = std::vec![0u8; 320]; // header 64 + ring capacity 256
        {
            let mut p = Pstore::open(&mut small).expect("small pstore open");
            p.append(b"[PANIC] epoch=1 core=0 tid=0 old message padding padding padding padding padding padding\n");
            p.append(b"noise line 1 to push write pointer close to ring wrap boundary 1234567890abcdef\n");
            p.end_record();
            p.append(
                b"[PANIC] epoch=99 slot=A core=1 tid=3 pc=0xffffffff80204060 panicked at 'index out of bounds'\n\
                  #0 0xffffffff80204060 (+0x4060) kernel::sched::pick_next\n",
            );
            p.end_record();
            assert!(p.wrapped(), "ring must wrap for test coverage");
            let (older, newer) = p.text();
            assert!(!older.is_empty() && !newer.is_empty());
            let rep = CrashReport::parse_from_pstore(older, newer).expect("parsed wrapped panic");
            assert_eq!(rep.source, CrashSource::KernelPanic);
            assert_eq!(rep.boot_slot, 0);
            assert_eq!(rep.boot_epoch, 99);
            assert_eq!(rep.fault_vector, u64::MAX);
            assert_eq!(rep.pc, 0xffff_ffff_8020_4060);
            assert_eq!(rep.frame_count, 1);
            assert_eq!(rep.frames[0].module_offset, 0x4060);
            assert_eq!(rep.frames[0].sym_str(), "kernel::sched::pick_next");
            assert!(rep.summary_str().contains("panicked at 'index out of bounds'"));
        }

        // 3. Empty/non-crash pstore returns None.
        assert!(CrashReport::parse_from_pstore(b"[boot] epoch 1 ok\n", b"").is_none());
    }

    #[test]
    fn crash_report_qr_payload_always_under_200_bytes_and_encodes() {
        let mut rep = CrashReport::empty(CrashSource::DomainCrash);
        rep.boot_slot = 1;
        rep.boot_epoch = u64::MAX;
        rep.domain_id = u32::MAX;
        rep.fault_vector = FAULT_VEC_PAGE_FAULT;
        rep.error_code = 0xdead_beef;
        rep.pc = 0xffff_ffff_ffff_fffe;
        rep.fault_addr = 0xdead_beef_cafe_babe;
        rep.sp = 0x0000_7fff_ffff_f000;
        rep.fp = 0x0000_7fff_ffff_f080;
        rep.set_summary(&"X".repeat(160));
        assert_eq!(rep.summary_str().len(), 160);

        let long_sym = "S".repeat(64);
        for i in 0..MAX_CRASH_FRAMES {
            let ok = rep.push_frame(BacktraceFrame::new(
                0xffff_ffff_8000_0000 + (i as u64) * 0x1010,
                0x0000_ffff_ffff_0000 + (i as u64),
                &long_sym,
            ));
            assert!(ok);
        }
        assert_eq!(rep.frame_count as usize, MAX_CRASH_FRAMES);

        let mut buf = [0u8; MAX_QR_PAYLOAD_BYTES];
        let len = rep.format_qr_payload(&mut buf);
        assert!(len <= MAX_QR_PAYLOAD_BYTES, "QR payload len {len} exceeded 200");
        let text = core::str::from_utf8(&buf[..len]).expect("ASCII QR payload");
        assert!(text.starts_with("MKPCRASH1|s=D|sl=B|"));
        assert!(text.contains("|bt="));
        assert!(CrashReport::verify_qr_payload_crc(&buf[..len]));

        // Corrupting one byte must fail CRC verification.
        let mut bad = buf;
        bad[0] ^= 0x01;
        assert!(!CrashReport::verify_qr_payload_crc(&bad[..len]));

        // Full dump writes cleanly without error.
        let mut dump = std::string::String::new();
        rep.write_full_dump(&mut dump).expect("full dump");
        assert!(dump.contains("MakepadOS Crash Report"));
        assert!(dump.contains("#31 "));
    }
}
