//! Searching one file for `rg` and `grep -r`: a streaming line reader that
//! reproduces each tool's binary detection, a resumable per-line regex
//! evaluation, context lines, `-m`, and the tools' exact output formats.
//!
//! Binary detection follows the real buffers: ripgrep checks each fill of its
//! 64 KiB line buffer and silently stops a walked file at the first NUL (with
//! a warning when matches were already printed); GNU grep checks each ~96 KiB
//! read and reports `grep: FILE: binary file matches` on stderr. A fill is
//! logical: it takes as many short `read_at` calls (one per unit of work) as
//! it needs to reach the real tool's read size or EOF before any line of it
//! is searched, so short VFS reads give byte-identical output.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use crate::regex_nfa::{unit_len, Dialect, MatchCache, Search, STEPS_PER_FUEL};
use crate::search_args::{OutMode, SearchConfig};
use crate::{charge, errno_text, push_decimal, Out, ReadOnlyVfs, FUEL_VFS_OP, MAX_LINE_BYTES};

/// ripgrep's line buffer capacity (`DEFAULT_BUFFER_CAPACITY`).
pub(crate) const RG_BUFFER: usize = 64 * 1024;
/// GNU grep's read size (its first buffer covers ~96 KiB).
const GREP_BUFFER: usize = 96 * 1024;
/// Before-context lines up to this size are kept in memory; longer ones are re-read.
const RING_COPY_MAX: usize = 4096;

/// State shared by all files of one search.
#[derive(Default)]
pub(crate) struct Shared {
    /// A line was printed (decides `--` group separators across files).
    pub printed_group: bool,
    /// A line was selected anywhere (exit status 0).
    pub selected_any: bool,
    pub cache: MatchCache,
}

pub(crate) enum ScanResult {
    Continue,
    FileDone,
    /// `grep -q` found a line: exit 0 now.
    Quit,
    Cap { reason: &'static str, message: Vec<u8> },
}

struct CtxLine {
    line_no: u64,
    offset: u64,
    len: usize,
    bytes: Option<Vec<u8>>,
    /// FNV-1a of a line too long to copy, to catch it changing before its reread.
    hash: u64,
}

/// 64-bit FNV-1a.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// A long before-context line being read back, one `read_at` per unit of work.
struct Reread {
    line_no: u64,
    offset: u64,
    bytes: Vec<u8>,
    got: usize,
    hash: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    NeedLine,
    Eval,
    EmitBefore,
    Finish,
}

pub(crate) struct FileScan {
    ino: u64,
    display: String,
    with_filename: bool,
    /// Found by the walk (ripgrep's quit-on-NUL mode), not named on the command line.
    walked: bool,
    /// Kept at `cap` bytes once allocated; `buf[..end]` holds file data.
    buf: Vec<u8>,
    end: usize,
    start: usize,
    buf_off: u64,
    read_off: u64,
    cap: usize,
    eof: bool,
    /// A logical fill is in progress: it began at `fill_from` in `buf`, file offset `fill_at`.
    filling: bool,
    fill_from: usize,
    fill_at: u64,
    /// ripgrep: bytes of a stripped UTF-8 BOM.
    bom: u64,
    line: (usize, usize),
    line_off: u64,
    line_no: u64,
    stage: Stage,
    eval_pos: usize,
    last_end: Option<usize>,
    /// The current line has a match (kept across paused evaluations).
    line_matched: bool,
    selected_lines: u64,
    match_count: u64,
    limit_reached: bool,
    after_left: usize,
    last_printed: u64,
    before: VecDeque<CtxLine>,
    reread: Option<Reread>,
    stop: bool,
    /// ripgrep: offset of the NUL that stopped a walked file.
    nul_offset: Option<u64>,
    /// grep: a NUL was seen; output is suppressed.
    binary: bool,
    binary_matched: bool,
    /// grep: a line was not printed because it is not valid UTF-8.
    encoding_error: bool,
}

fn cap(reason: &'static str, tool: &str, display: &str, what: &str) -> ScanResult {
    let mut message = Vec::new();
    message.extend_from_slice(tool.as_bytes());
    message.extend_from_slice(b": ");
    message.extend_from_slice(display.as_bytes());
    message.extend_from_slice(b": ");
    message.extend_from_slice(what.as_bytes());
    message.push(b'\n');
    ScanResult::Cap { reason, message }
}

impl FileScan {
    pub fn new(ino: u64, display: String, with_filename: bool, walked: bool, cfg: &SearchConfig) -> Self {
        FileScan {
            ino,
            display,
            with_filename,
            walked,
            buf: Vec::new(),
            end: 0,
            start: 0,
            buf_off: 0,
            read_off: 0,
            cap: if cfg.rg { RG_BUFFER } else { GREP_BUFFER },
            eof: false,
            filling: false,
            fill_from: 0,
            fill_at: 0,
            bom: 0,
            line: (0, 0),
            line_off: 0,
            line_no: 0,
            stage: Stage::NeedLine,
            eval_pos: 0,
            last_end: None,
            line_matched: false,
            selected_lines: 0,
            match_count: 0,
            // `-m 0` selects nothing and reads nothing.
            limit_reached: cfg.max_count == Some(0),
            after_left: 0,
            last_printed: 0,
            before: VecDeque::new(),
            reread: None,
            stop: false,
            nul_offset: None,
            binary: false,
            binary_matched: false,
            encoding_error: false,
        }
    }

    fn tool(cfg: &SearchConfig) -> &'static str {
        if cfg.rg {
            "rg"
        } else {
            "grep"
        }
    }

    pub fn work(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) -> ScanResult {
        match self.stage {
            Stage::NeedLine => self.need_line(vfs, fuel, cfg),
            Stage::Eval => self.eval(fuel, cfg, shared, out),
            Stage::EmitBefore => self.emit_before(vfs, fuel, cfg, shared, out),
            Stage::Finish => {
                self.finish(cfg, shared, out);
                ScanResult::FileDone
            }
        }
    }

    fn need_line(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, cfg: &SearchConfig) -> ScanResult {
        if self.stop || (self.limit_reached && self.after_left == 0) {
            self.stage = Stage::Finish;
            return ScanResult::Continue;
        }
        charge(fuel, 1);
        if !self.filling {
            let pending = self.buf.get(self.start..self.end).unwrap_or(&[]);
            // GNU grep treats NULs as line ends once it has seen binary data.
            let zap = self.binary && !cfg.rg;
            if let Some(nl) = pending.iter().position(|&b| b == b'\n' || (zap && b == 0)) {
                return self.take_line(self.start + nl, self.start + nl + 1, cfg);
            }
            if self.eof {
                if pending.is_empty() {
                    self.stage = Stage::Finish;
                    return ScanResult::Continue;
                }
                let end = self.end;
                return self.take_line(end, end, cfg);
            }
            // Roll the unconsumed partial line to the front, then start a fill.
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.buf_off += self.start as u64;
            self.start = 0;
            if self.end > MAX_LINE_BYTES {
                return cap("line exceeds MAX_LINE_BYTES", Self::tool(cfg), &self.display, "line too long for the accelerator");
            }
            if self.end >= self.cap {
                self.cap = self.cap.saturating_mul(2).min(MAX_LINE_BYTES + 1);
            }
            if self.buf.len() < self.cap {
                self.buf.resize(self.cap, 0);
            }
            self.filling = true;
            self.fill_from = self.end;
            self.fill_at = self.read_off;
        }
        charge(fuel, FUEL_VFS_OP);
        let got = match self.buf.get_mut(self.end..self.cap) {
            Some(free) => vfs.read_at(self.ino, self.read_off, free),
            None => Ok(0),
        };
        let n = match got {
            Ok(n) => n.min(self.cap - self.end),
            Err(e) => return cap("VFS error while reading", Self::tool(cfg), &self.display, errno_text(e)),
        };
        self.end += n;
        charge(fuel, n as u64 / 256);
        self.read_off += n as u64;
        if n == 0 {
            self.eof = true;
        } else if self.end < self.cap {
            return ScanResult::Continue;
        }
        self.filling = false;
        self.fill_done(cfg)
    }

    /// A logical fill is complete: the tools' per-fill BOM and NUL checks.
    fn fill_done(&mut self, cfg: &SearchConfig) -> ScanResult {
        if cfg.rg && self.fill_at == 0 {
            let head = self.buf.get(..self.end.min(3)).unwrap_or(&[]);
            if head == [0xEF, 0xBB, 0xBF] {
                // ripgrep strips a UTF-8 BOM before searching.
                self.start = 3;
                self.bom = 3;
            } else if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
                return cap("rg UTF-16 BOM file", Self::tool(cfg), &self.display, "UTF-16 file");
            }
        }
        let nul = self.buf.get(self.fill_from..self.end).and_then(|new| new.iter().position(|&b| b == 0));
        if let Some(p) = nul {
            if cfg.rg {
                if !self.walked {
                    // The prescan saw no NUL: the file changed under the search.
                    return cap("rg explicit file became binary", Self::tool(cfg), &self.display, "binary file");
                }
                self.nul_offset = Some((self.fill_at + p as u64).saturating_sub(self.bom));
                self.stop = true;
                self.stage = Stage::Finish;
            } else if cfg.skip_binary {
                self.selected_lines = 0;
                self.match_count = 0;
                self.stop = true;
                self.stage = Stage::Finish;
            } else {
                self.binary = true;
            }
        }
        ScanResult::Continue
    }

    fn take_line(&mut self, end: usize, next: usize, cfg: &SearchConfig) -> ScanResult {
        if end - self.start > MAX_LINE_BYTES {
            return cap("line exceeds MAX_LINE_BYTES", Self::tool(cfg), &self.display, "line too long for the accelerator");
        }
        self.line = (self.start, end);
        self.line_off = self.buf_off + self.start as u64;
        self.start = next;
        self.line_no += 1;
        self.eval_pos = 0;
        self.last_end = None;
        self.line_matched = false;
        self.stage = Stage::Eval;
        ScanResult::Continue
    }

    fn count_matches(cfg: &SearchConfig) -> bool {
        cfg.mode == OutMode::Count && cfg.count_only
    }

    fn eval(&mut self, fuel: &mut u64, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) -> ScanResult {
        let Some(regex) = cfg.regex.as_ref() else { return ScanResult::FileDone };
        let (s, e) = self.line;
        let utf8 = regex.dialect() != Dialect::GnuC;
        // `-o` prints and `rg -c -o` counts each match as it is found, so a
        // line with any number of matches needs O(1) memory.
        let only = cfg.mode == OutMode::Only && !cfg.invert;
        let counting = Self::count_matches(cfg);
        let steps_before = shared.cache.steps;
        let budget = fuel.saturating_mul(STEPS_PER_FUEL).max(STEPS_PER_FUEL);
        if only || counting {
            loop {
                let spent = shared.cache.steps - steps_before;
                if spent >= budget || out.full() {
                    *fuel = 0;
                    return ScanResult::Continue;
                }
                let line = self.buf.get(s..e).unwrap_or(&[]);
                let (a, b) = match regex.search(line, self.eval_pos, false, &mut shared.cache, budget - spent) {
                    Search::Paused => {
                        *fuel = 0;
                        return ScanResult::Continue;
                    }
                    Search::Found(None) => break,
                    Search::Found(Some(m)) => m,
                };
                let span = if cfg.rg {
                    if a == b && self.last_end == Some(b) {
                        None
                    } else {
                        self.last_end = Some(b);
                        Some((a, b))
                    }
                } else if a == b {
                    // GNU: empty matches select the line but print nothing.
                    None
                } else {
                    Some((a, b))
                };
                self.eval_pos = if span.is_some() && a != b { b } else { a + unit_len(line, a, utf8) };
                let past_end = if cfg.rg { self.eval_pos > line.len() } else { self.eval_pos >= line.len() };
                if !self.line_matched {
                    self.line_matched = true;
                    if only && !self.select_for_only(cfg, shared) {
                        break;
                    }
                }
                if let Some((a, b)) = span {
                    if counting {
                        self.match_count += 1;
                    } else {
                        self.prefix(self.line_no, b':', cfg, out);
                        out.stdout.extend_from_slice(self.buf.get(s + a..s + b).unwrap_or(&[]));
                        out.stdout.push(b'\n');
                    }
                }
                if past_end {
                    break;
                }
            }
        } else {
            let line = self.buf.get(s..e).unwrap_or(&[]);
            match regex.search(line, 0, true, &mut shared.cache, budget) {
                Search::Paused => {
                    *fuel = 0;
                    return ScanResult::Continue;
                }
                Search::Found(m) => self.line_matched = m.is_some(),
            }
        }
        let steps = shared.cache.steps - steps_before;
        charge(fuel, 1 + (e - s) as u64 / 64 + steps / STEPS_PER_FUEL);
        self.stage = Stage::NeedLine;
        if only {
            return ScanResult::Continue;
        }
        let selected = self.line_matched != cfg.invert;
        self.decide(selected, cfg, shared, out)
    }

    /// `-o` bookkeeping when a line's first match is found; `false` when its
    /// matches are not printed (GNU grep after binary data).
    fn select_for_only(&mut self, cfg: &SearchConfig, shared: &mut Shared) -> bool {
        self.selected_lines += 1;
        if self.binary {
            self.binary_matched = true;
            self.stop = true;
            return false;
        }
        if cfg.max_count.is_some_and(|m| self.selected_lines >= m) {
            self.limit_reached = true;
        }
        self.last_printed = self.line_no;
        shared.printed_group = true;
        true
    }

    fn decide(&mut self, selected: bool, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) -> ScanResult {
        match cfg.mode {
            OutMode::Quiet => {
                if selected {
                    return ScanResult::Quit;
                }
            }
            OutMode::FilesWith | OutMode::FilesWithout => {
                if selected {
                    self.selected_lines += 1;
                    self.stop = true;
                }
            }
            OutMode::Count => {
                if selected {
                    // `rg -c -o` counted its matches during evaluation.
                    self.selected_lines += 1;
                    if cfg.max_count.is_some_and(|m| self.selected_lines >= m) {
                        self.stop = true;
                    }
                }
            }
            OutMode::Lines | OutMode::Only => return self.decide_lines(selected, cfg, shared, out),
            OutMode::ListFiles => {}
        }
        ScanResult::Continue
    }

    fn decide_lines(&mut self, selected: bool, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) -> ScanResult {
        if self.binary {
            // grep after binary data: nothing is printed; stop at the first selected line.
            if selected {
                self.selected_lines += 1;
                self.binary_matched = true;
                self.stop = true;
            }
            return ScanResult::Continue;
        }
        if self.limit_reached {
            if self.after_left > 0 {
                self.after_left -= 1;
                let as_match = cfg.rg && selected;
                if as_match {
                    self.selected_lines += 1;
                }
                self.print_current(as_match, cfg, shared, out);
            }
            return ScanResult::Continue;
        }
        if selected {
            self.selected_lines += 1;
            self.after_left = cfg.after;
            if cfg.max_count.is_some_and(|m| self.selected_lines >= m) {
                self.limit_reached = true;
            }
            if !self.before.is_empty() {
                self.stage = Stage::EmitBefore;
                return ScanResult::Continue;
            }
            self.print_current(true, cfg, shared, out);
        } else if self.after_left > 0 {
            self.after_left -= 1;
            self.print_current(false, cfg, shared, out);
        } else if cfg.before > 0 {
            let (s, e) = self.line;
            let len = e - s;
            let line = self.buf.get(s..e).unwrap_or(&[]);
            let (bytes, hash) = if len <= RING_COPY_MAX { (Some(line.to_vec()), 0) } else { (None, fnv1a64(line)) };
            self.before.push_back(CtxLine { line_no: self.line_no, offset: self.line_off, len, bytes, hash });
            if self.before.len() > cfg.before {
                self.before.pop_front();
            }
        }
        ScanResult::Continue
    }

    /// Emits one before-context line, then the selected line that called for
    /// them. A line too long to keep is read back with one `read_at` per unit
    /// of work; a file that shrank meanwhile caps the session.
    fn emit_before(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) -> ScanResult {
        charge(fuel, 1);
        if self.reread.is_none() {
            let Some(ctx) = self.before.pop_front() else {
                self.stage = Stage::NeedLine;
                self.print_current(true, cfg, shared, out);
                return ScanResult::Continue;
            };
            if let Some(bytes) = ctx.bytes {
                self.print_line(&bytes, ctx.line_no, false, cfg, shared, out);
                return ScanResult::Continue;
            }
            self.reread = Some(Reread { line_no: ctx.line_no, offset: ctx.offset, bytes: alloc::vec![0u8; ctx.len], got: 0, hash: ctx.hash });
        }
        let Some(r) = self.reread.as_mut() else { return ScanResult::Continue };
        let len = r.bytes.len();
        if r.got < len {
            charge(fuel, FUEL_VFS_OP + (len - r.got) as u64 / 256);
            let dst = r.bytes.get_mut(r.got..).unwrap_or(&mut []);
            match vfs.read_at(self.ino, r.offset + r.got as u64, dst) {
                Ok(0) => return cap("VFS file shrank during reread", Self::tool(cfg), &self.display, "file changed while searching"),
                Ok(n) => r.got += n.min(len - r.got),
                Err(e) => return cap("VFS error while reading", Self::tool(cfg), &self.display, errno_text(e)),
            }
            if r.got < len {
                return ScanResult::Continue;
            }
        }
        if let Some(r) = self.reread.take() {
            // A same-length change would otherwise print bytes the scan never saw.
            if fnv1a64(&r.bytes) != r.hash {
                return cap("VFS file changed during reread", Self::tool(cfg), &self.display, "file changed while searching");
            }
            self.print_line(&r.bytes, r.line_no, false, cfg, shared, out);
        }
        ScanResult::Continue
    }

    fn print_current(&mut self, selected: bool, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) {
        let (s, e) = self.line;
        let line = core::mem::take(&mut self.buf);
        let bytes = line.get(s..e).unwrap_or(&[]);
        self.print_line(bytes, self.line_no, selected, cfg, shared, out);
        self.buf = line;
        self.before.clear();
    }

    fn prefix(&self, line_no: u64, sep: u8, cfg: &SearchConfig, out: &mut Out) {
        if self.with_filename {
            out.stdout.extend_from_slice(self.display.as_bytes());
            out.stdout.push(if cfg.null { 0 } else { sep });
        }
        if cfg.line_number {
            push_decimal(&mut out.stdout, line_no);
            out.stdout.push(sep);
        }
    }

    fn print_line(&mut self, bytes: &[u8], line_no: u64, selected: bool, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) {
        if self.binary {
            if selected {
                self.binary_matched = true;
                self.stop = true;
            }
            return;
        }
        let only = cfg.mode == OutMode::Only;
        if only && !cfg.rg {
            // GNU `-o -v` prints nothing.
            return;
        }
        if cfg.dialect == Dialect::GnuUtf8 && core::str::from_utf8(bytes).is_err() {
            // GNU grep 3.12 skips just this line, which then counts as not
            // printed (a `--` may follow), and reports the file at the end.
            self.encoding_error = true;
            return;
        }
        if cfg.before > 0 || cfg.after > 0 || cfg.context_set {
            let contiguous = self.last_printed != 0 && line_no == self.last_printed + 1;
            if shared.printed_group && !contiguous {
                out.stdout.extend_from_slice(b"--\n");
            }
        }
        self.last_printed = line_no;
        shared.printed_group = true;
        let sep = if selected { b':' } else { b'-' };
        self.prefix(line_no, sep, cfg, out);
        out.stdout.extend_from_slice(bytes);
        out.stdout.push(b'\n');
    }

    fn path_line(&self, cfg: &SearchConfig, out: &mut Out) {
        out.stdout.extend_from_slice(self.display.as_bytes());
        out.stdout.push(if cfg.null { 0 } else { b'\n' });
    }

    fn finish(&mut self, cfg: &SearchConfig, shared: &mut Shared, out: &mut Out) {
        if self.selected_lines > 0 {
            shared.selected_any = true;
        }
        match cfg.mode {
            OutMode::FilesWith if self.selected_lines > 0 => self.path_line(cfg, out),
            OutMode::FilesWithout if self.selected_lines == 0 => self.path_line(cfg, out),
            OutMode::Count => {
                let count = if Self::count_matches(cfg) { self.match_count } else { self.selected_lines };
                if count > 0 || !cfg.rg {
                    if self.with_filename {
                        out.stdout.extend_from_slice(self.display.as_bytes());
                        out.stdout.push(if cfg.null { 0 } else { b':' });
                    }
                    push_decimal(&mut out.stdout, count);
                    out.stdout.push(b'\n');
                }
            }
            OutMode::Lines | OutMode::Only => {
                if cfg.rg {
                    if let Some(offset) = self.nul_offset {
                        if self.selected_lines > 0 {
                            if self.with_filename {
                                out.stdout.extend_from_slice(self.display.as_bytes());
                                out.stdout.extend_from_slice(b": ");
                            }
                            out.stdout.extend_from_slice(b"WARNING: stopped searching binary file after match (found \"\\0\" byte around offset ");
                            push_decimal(&mut out.stdout, offset);
                            out.stdout.extend_from_slice(b")\n");
                        }
                    }
                } else if !cfg.skip_binary && (self.encoding_error || self.binary_matched) {
                    // With `-I` GNU grep drops an undecodable line silently.
                    let mut msg = Vec::new();
                    msg.extend_from_slice(b"grep: ");
                    msg.extend_from_slice(self.display.as_bytes());
                    msg.extend_from_slice(b": binary file matches\n");
                    out.err(&msg);
                }
            }
            _ => {}
        }
    }
}

