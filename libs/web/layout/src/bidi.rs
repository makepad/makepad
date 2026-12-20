#![forbid(unsafe_code)]

//! Unicode Bidirectional Algorithm (UAX #9) for inline layout.
//!
//! Computes paragraph embedding levels (X1–X10, W1–W7, N0–N2, I1–I2) per bidi
//! paragraph (delimited by forced line breaks) and provides line-level L1/L2/L4
//! helpers including glyph mirroring for odd embedding levels.

use crate::inline_segs::{SegKind, Segs};
#[path = "bidi_tables.rs"]
mod tables;
pub(crate) use tables::{bidi_class, is_bidi_control, is_bidi_explicit_format, is_strong_rtl, mirror_char, BidiClass};
use tables::paired_bracket;
use BidiClass::*;

fn is_removed_by_x9(c: BidiClass) -> bool {
    matches!(c, RLE | LRE | RLO | LRO | PDF | BN)
}

fn is_isolate_initiator(c: BidiClass) -> bool {
    matches!(c, LRI | RLI | FSI)
}

fn is_neutral_or_isolate(c: BidiClass) -> bool {
    matches!(c, B | S | WS | ON | FSI | LRI | RLI | PDI)
}

/// Finds the first strong direction outside nested isolates (UAX #9 P2 and X5c).
fn fsi_direction(classes: &[BidiClass], start: usize, stop_at_pdi: bool) -> Option<bool> {
    let mut depth = 0usize;
    for &c in &classes[start..] {
        match c {
            LRI | RLI | FSI => depth += 1,
            PDI => {
                if depth == 0 {
                    if stop_at_pdi { return None; }
                } else {
                    depth -= 1;
                }
            }
            L if depth == 0 => return Some(false),
            R | AL if depth == 0 => return Some(true),
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Override {
    Neutral,
    Ltr,
    Rtl,
}

#[derive(Clone, Copy)]
struct Status {
    level: u8,
    ov: Override,
    isolate: bool,
}

/// Resolves UAX #9 paragraph embedding levels (X1–X10, W1–W7, N0–N2, I1–I2).
/// Returns `(levels, original_classes)`.
pub(crate) fn resolve_paragraph(chars: &[char], para_level: u8) -> (Vec<u8>, Vec<BidiClass>) {
    let n = chars.len();
    let orig: Vec<BidiClass> = chars.iter().map(|&c| bidi_class(c)).collect();
    if n == 0 {
        return (Vec::new(), orig);
    }
    let mut cls = orig.clone();
    let mut levels = vec![para_level; n];

    // X1–X8: Explicit levels and directions.
    const MAX_DEPTH: u8 = 125;
    let mut stack: Vec<Status> = Vec::with_capacity(16);
    stack.push(Status { level: para_level, ov: Override::Neutral, isolate: false });
    let mut overflow_isolate = 0usize;
    let mut overflow_embedding = 0usize;
    let mut valid_isolate = 0usize;

    for i in 0..n {
        let c = orig[i];
        let cur = *stack.last().unwrap();
        let next_odd = |lv: u8| (lv + 1) | 1;
        let next_even = |lv: u8| (lv + 2) & !1;
        match c {
            RLE | LRE | RLO | LRO => {
                levels[i] = cur.level;
                let (want, ov) = match c {
                    RLE => (next_odd(cur.level), Override::Neutral),
                    LRE => (next_even(cur.level), Override::Neutral),
                    RLO => (next_odd(cur.level), Override::Rtl),
                    _ => (next_even(cur.level), Override::Ltr),
                };
                if want <= MAX_DEPTH && overflow_isolate == 0 && overflow_embedding == 0 {
                    stack.push(Status { level: want, ov, isolate: false });
                } else if overflow_isolate == 0 {
                    overflow_embedding += 1;
                }
            }
            RLI | LRI | FSI => {
                levels[i] = cur.level;
                if cur.ov == Override::Ltr {
                    cls[i] = L;
                } else if cur.ov == Override::Rtl {
                    cls[i] = R;
                }
                let is_rtl = match c {
                    RLI => true,
                    LRI => false,
                    _ => fsi_direction(&orig, i + 1, true).unwrap_or(false),
                };
                let want = if is_rtl { next_odd(cur.level) } else { next_even(cur.level) };
                if want <= MAX_DEPTH && overflow_isolate == 0 && overflow_embedding == 0 {
                    valid_isolate += 1;
                    stack.push(Status { level: want, ov: Override::Neutral, isolate: true });
                } else {
                    overflow_isolate += 1;
                }
            }
            PDI => {
                if overflow_isolate > 0 {
                    overflow_isolate -= 1;
                } else if valid_isolate > 0 {
                    overflow_embedding = 0;
                    while stack.len() > 1 && !stack.last().unwrap().isolate {
                        stack.pop();
                    }
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    valid_isolate -= 1;
                }
                let now = *stack.last().unwrap();
                levels[i] = now.level;
                if now.ov == Override::Ltr {
                    cls[i] = L;
                } else if now.ov == Override::Rtl {
                    cls[i] = R;
                }
            }
            PDF => {
                levels[i] = cur.level;
                if overflow_isolate > 0 {
                    // ignore
                } else if overflow_embedding > 0 {
                    overflow_embedding -= 1;
                } else if !cur.isolate && stack.len() >= 2 {
                    stack.pop();
                }
            }
            B => {
                levels[i] = para_level;
            }
            BN => {
                levels[i] = cur.level;
            }
            _ => {
                levels[i] = cur.level;
                if cur.ov == Override::Ltr {
                    cls[i] = L;
                } else if cur.ov == Override::Rtl {
                    cls[i] = R;
                }
            }
        }
    }

    // X9 / X10: Build level runs (excluding X9-removed characters) and isolating run sequences.
    let active: Vec<usize> = (0..n).filter(|&i| !is_removed_by_x9(orig[i])).collect();
    if active.is_empty() {
        return (levels, orig);
    }
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for &idx in &active {
        if let Some(last) = runs.last_mut() {
            if levels[*last.last().unwrap()] == levels[idx] {
                last.push(idx);
                continue;
            }
        }
        runs.push(vec![idx]);
    }
    let mut run_of = vec![usize::MAX; n];
    for (ri, r) in runs.iter().enumerate() {
        for &idx in r {
            run_of[idx] = ri;
        }
    }
    // Match isolate initiators to their closing PDI at the same embedding level.
    let mut match_pdi = vec![None::<usize>; runs.len()];
    let mut is_cont = vec![false; runs.len()];
    for ri in 0..runs.len() {
        let last_idx = *runs[ri].last().unwrap();
        if is_isolate_initiator(orig[last_idx]) {
            let lv = levels[last_idx];
            let mut depth = 1usize;
            for rj in (ri + 1)..runs.len() {
                for &idx in &runs[rj] {
                    if levels[idx] == lv {
                        if is_isolate_initiator(orig[idx]) {
                            depth += 1;
                        } else if orig[idx] == PDI {
                            depth -= 1;
                            if depth == 0 {
                                match_pdi[ri] = Some(rj);
                                is_cont[rj] = true;
                                break;
                            }
                        }
                    }
                }
                if match_pdi[ri].is_some() {
                    break;
                }
            }
        }
    }

    let orig_levels = levels.clone();
    let prev_level_of = |first_idx: usize| -> u8 {
        for i in (0..first_idx).rev() {
            if !is_removed_by_x9(orig[i]) {
                return orig_levels[i];
            }
        }
        para_level
    };
    let next_level_of = |last_idx: usize| -> u8 {
        if is_isolate_initiator(orig[last_idx]) {
            return para_level;
        }
        for i in (last_idx + 1)..n {
            if !is_removed_by_x9(orig[i]) {
                return orig_levels[i];
            }
        }
        para_level
    };

    for ri in 0..runs.len() {
        if is_cont[ri] {
            continue;
        }
        let mut seq: Vec<usize> = Vec::new();
        let mut cur_r = ri;
        loop {
            seq.extend_from_slice(&runs[cur_r]);
            if let Some(nxt) = match_pdi[cur_r] {
                cur_r = nxt;
            } else {
                break;
            }
        }
        let irs_lv = levels[seq[0]];
        let sos = if prev_level_of(seq[0]).max(irs_lv) % 2 == 1 { R } else { L };
        let eos = if next_level_of(*seq.last().unwrap()).max(irs_lv) % 2 == 1 { R } else { L };
        resolve_irs(chars, &orig, &mut cls, &mut levels, &seq, irs_lv, sos, eos);
    }

    (levels, orig)
}

#[allow(clippy::too_many_arguments)]
fn resolve_irs(
    chars: &[char],
    orig: &[BidiClass],
    cls: &mut [BidiClass],
    levels: &mut [u8],
    seq: &[usize],
    irs_lv: u8,
    sos: BidiClass,
    eos: BidiClass,
) {
    let m = seq.len();
    // W1: NSM takes type of preceding char (or ON after isolate initiator/PDI).
    for k in 0..m {
        if cls[seq[k]] == NSM {
            let prev = if k == 0 { sos } else { cls[seq[k - 1]] };
            cls[seq[k]] = if is_isolate_initiator(prev) || prev == PDI { ON } else { prev };
        }
    }
    // W2: EN -> AN after strong AL.
    let mut last_strong = sos;
    for &idx in seq {
        match cls[idx] {
            L | R | AL => last_strong = cls[idx],
            EN if last_strong == AL => cls[idx] = AN,
            _ => {}
        }
    }
    // W3: AL -> R.
    for &idx in seq {
        if cls[idx] == AL {
            cls[idx] = R;
        }
    }
    // W4: Single ES between EN, single CS between EN or AN.
    for k in 1..m.saturating_sub(1) {
        let c = cls[seq[k]];
        let p = cls[seq[k - 1]];
        let nx = cls[seq[k + 1]];
        if c == ES && p == EN && nx == EN {
            cls[seq[k]] = EN;
        } else if c == CS && ((p == EN && nx == EN) || (p == AN && nx == AN)) {
            cls[seq[k]] = p;
        }
    }
    // W5: Sequence of ET adjacent to EN -> EN.
    let mut k = 0;
    while k < m {
        if cls[seq[k]] == ET {
            let s = k;
            while k < m && cls[seq[k]] == ET {
                k += 1;
            }
            let left_en = s > 0 && cls[seq[s - 1]] == EN;
            let right_en = k < m && cls[seq[k]] == EN;
            if left_en || right_en {
                for &idx in &seq[s..k] {
                    cls[idx] = EN;
                }
            }
        } else {
            k += 1;
        }
    }
    // W6: Remaining ES, ET, CS -> ON.
    for &idx in seq {
        if matches!(cls[idx], ES | ET | CS) {
            cls[idx] = ON;
        }
    }
    // W7: EN -> L after strong L.
    let mut last_strong = sos;
    for &idx in seq {
        match cls[idx] {
            L | R => last_strong = cls[idx],
            EN if last_strong == L => cls[idx] = L,
            _ => {}
        }
    }

    let embed = if irs_lv % 2 == 1 { R } else { L };
    let opp = if embed == R { L } else { R };

    // N0: Paired bracket resolution.
    let mut bstack: Vec<(usize, char)> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for k in 0..m {
        if cls[seq[k]] == ON {
            if let Some((is_open, partner)) = paired_bracket(chars[seq[k]]) {
                if is_open {
                    if bstack.len() >= 63 {
                        break;
                    }
                    bstack.push((k, partner));
                } else if let Some(pos) = bstack.iter().rposition(|&(_, want)| want == chars[seq[k]]) {
                    let (open_k, _) = bstack[pos];
                    bstack.truncate(pos);
                    pairs.push((open_k, k));
                }
            }
        }
    }
    pairs.sort_unstable_by_key(|&(o, _)| o);
    let strong_dir = |c: BidiClass| match c {
        L => Some(L),
        R | EN | AN => Some(R),
        _ => None,
    };
    for (ok, ck) in pairs {
        let mut found_embed = false;
        let mut found_opp = false;
        for &idx in &seq[(ok + 1)..ck] {
            if let Some(d) = strong_dir(cls[idx]) {
                if d == embed {
                    found_embed = true;
                    break;
                } else if d == opp {
                    found_opp = true;
                }
            }
        }
        let chosen = if found_embed {
            Some(embed)
        } else if found_opp {
            let ctx_dir = (0..ok)
                .rev()
                .find_map(|j| strong_dir(cls[seq[j]]))
                .unwrap_or(sos);
            Some(if ctx_dir == opp { opp } else { embed })
        } else {
            None
        };
        if let Some(d) = chosen {
            cls[seq[ok]] = d;
            cls[seq[ck]] = d;
            for &bk in &[ok, ck] {
                let mut j = bk + 1;
                while j < m && orig[seq[j]] == NSM {
                    cls[seq[j]] = d;
                    j += 1;
                }
            }
        }
    }

    // N1 & N2: Neutral and isolate resolution.
    let mut k = 0;
    while k < m {
        if is_neutral_or_isolate(cls[seq[k]]) {
            let s = k;
            while k < m && is_neutral_or_isolate(cls[seq[k]]) {
                k += 1;
            }
            let left_d = if s == 0 {
                sos
            } else {
                strong_dir(cls[seq[s - 1]]).unwrap_or(embed)
            };
            let right_d = if k == m {
                eos
            } else {
                strong_dir(cls[seq[k]]).unwrap_or(embed)
            };
            let target = if left_d == right_d { left_d } else { embed };
            for &idx in &seq[s..k] {
                cls[idx] = target;
            }
        } else {
            k += 1;
        }
    }

    // I1 & I2: Implicit levels.
    for &idx in seq {
        let c = cls[idx];
        if irs_lv % 2 == 0 {
            if c == R {
                levels[idx] = irs_lv + 1;
            } else if matches!(c, AN | EN) {
                levels[idx] = irs_lv + 2;
            }
        } else if matches!(c, L | EN | AN) {
            levels[idx] = irs_lv + 1;
        }
    }
}

/// Applies UAX #9 Rule L1 (trailing whitespace / separator reset) to a single line's
/// sequence of `(orig_class, level)` pairs.
pub(crate) fn apply_l1(orig: &[BidiClass], levels: &mut [u8], para_level: u8) {
    let n = levels.len();
    for i in 0..n {
        if matches!(orig[i], S | B) {
            levels[i] = para_level;
            let mut j = i;
            while j > 0 {
                j -= 1;
                if matches!(orig[j], WS | FSI | LRI | RLI | PDI | BN) {
                    levels[j] = para_level;
                } else {
                    break;
                }
            }
        }
    }
    let mut j = n;
    while j > 0 {
        j -= 1;
        if matches!(orig[j], WS | FSI | LRI | RLI | PDI | BN) {
            levels[j] = para_level;
        } else {
            break;
        }
    }
}

/// Applies UAX #9 Rule L2 (level-based reversal) in place to `items`, given `level_of`.
pub(crate) fn reorder_by_levels<T>(items: &mut [T], level_of: impl Fn(&T) -> u8) {
    if items.len() <= 1 {
        return;
    }
    let mut max_lv = 0u8;
    let mut min_odd = u8::MAX;
    for it in items.iter() {
        let lv = level_of(it);
        max_lv = max_lv.max(lv);
        if lv % 2 == 1 {
            min_odd = min_odd.min(lv);
        }
    }
    if min_odd == u8::MAX {
        return;
    }
    for lv in (min_odd..=max_lv).rev() {
        let mut i = 0;
        while i < items.len() {
            if level_of(&items[i]) >= lv {
                let s = i;
                while i < items.len() && level_of(&items[i]) >= lv {
                    i += 1;
                }
                items[s..i].reverse();
            } else {
                i += 1;
            }
        }
    }
}

/// Reverses extended grapheme clusters in `s` and applies UAX #9 L4 glyph mirroring.
pub(crate) fn reverse_and_mirror_rtl(s: &str) -> String {
    let clusters: Vec<_> = crate::line_break::grapheme_indices(s).map(|(_, unit)| unit).collect();
    let mut out = String::with_capacity(s.len());
    for cl in clusters.into_iter().rev() {
        for ch in cl.chars() {
            out.push(mirror_char(ch));
        }
    }
    out
}

/// Reorders a standalone single-line string (e.g. a `text-overflow` ellipsis string)
/// according to UAX #9 at `para_level`.
pub(crate) fn reorder_string(s: &str, para_level: u8) -> String {
    if para_level == 0 && !s.chars().any(|c| is_bidi_control(c) || is_strong_rtl(c)) {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut levels, orig) = resolve_paragraph(&chars, para_level);
    apply_l1(&orig, &mut levels, para_level);
    // L3 keeps a combining sequence attached to its base during L2. Treat
    // graphemes as the display units, just as ordinary RTL text runs do.
    let mut vis = Vec::new();
    let mut i = 0;
    for (_, unit) in crate::line_break::grapheme_indices(s) {
        if !is_removed_by_x9(orig[i]) && !is_bidi_control(chars[i]) {
            vis.push((unit, levels[i]));
        }
        i += unit.chars().count();
    }
    reorder_by_levels(&mut vis, |&(_, lv)| lv);
    let mut out = String::with_capacity(s.len());
    for (unit, lv) in vis {
        if lv % 2 == 1 {
            out.extend(unit.chars().map(mirror_char));
        } else {
            out.push_str(unit);
        }
    }
    out
}

/// Paragraph-resolved UAX #9 bidi data for a block container's `Segs`.
pub(crate) struct BidiData {
    pub(crate) para_levels: Vec<u8>,
    pub(crate) box_fragments: Vec<usize>,
    /// Resolved level per starting byte offset in `Segs::buf`.
    pub(crate) byte_levels: Vec<u8>,
    /// Original `BidiClass` per starting byte offset in `Segs::buf`.
    pub(crate) byte_classes: Vec<BidiClass>,
    /// Resolved level per segment index in `Segs::segs` (for Atomic/Open/Close/OOF).
    pub(crate) seg_levels: Vec<u8>,
    /// Segments that open or close an isolating inline box: their level is that of the
    /// isolate control, which reordering keeps between the content and what adjoins it.
    pub(crate) isolate_edges: Vec<bool>,
}

pub(crate) fn unicode_bidi(style: &makepad_web_css::ComputedStyle) -> &str {
    style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::UnicodeBidi)).unwrap_or("normal")
}

fn inline_controls(style: &makepad_web_css::ComputedStyle) -> (&'static str, &'static str) {
    let rtl = style.inherited.direction == makepad_web_css::Direction::Rtl;
    match unicode_bidi(style) {
        "embed" => (if rtl { "\u{202B}" } else { "\u{202A}" }, "\u{202C}"),
        "bidi-override" => (if rtl { "\u{202E}" } else { "\u{202D}" }, "\u{202C}"),
        "isolate" => (if rtl { "\u{2067}" } else { "\u{2066}" }, "\u{2069}"),
        "isolate-override" => (if rtl { "\u{2067}\u{202E}" } else { "\u{2066}\u{202D}" }, "\u{202C}\u{2069}"),
        "plaintext" => ("\u{2068}", "\u{2069}"),
        _ => ("", ""),
    }
}

/// Resolves UAX #9 paragraph levels across all bidi paragraphs of `segs`.
/// Returns `None` on the fast path when `ltr` and no bidi controls or RTL chars exist.
pub(crate) fn resolve_segs_bidi(segs: &Segs, block: &crate::box_tree::BoxNode<'_>) -> Option<BidiData> {
    use crate::box_tree::InlineItem;
    let ltr = block.style.inherited.direction == makepad_web_css::Direction::Ltr;
    let mode = unicode_bidi(&block.style);
    if ltr && !segs.has_bidi && mode == "normal" {
        return None;
    }
    let para_level = if ltr { 0u8 } else { 1u8 };
    let mut byte_levels = vec![para_level; segs.buf.len()];
    let mut byte_classes = vec![L; segs.buf.len()];
    let mut seg_levels = vec![para_level; segs.segs.len()];
    let mut isolate_edges = vec![false; segs.segs.len()];

    enum Target {
        Byte(usize),
        Seg(usize),
        Ctrl,
    }

    let mut chars: Vec<char> = Vec::new();
    let mut targets: Vec<Target> = Vec::new();
    let mut para_levels = Vec::new();
    let mut scopes: Vec<(&str, &str)> = Vec::new();
    let block_override = matches!(mode, "bidi-override" | "isolate-override");
    let opener = if ltr { '\u{202D}' } else { '\u{202E}' };
    if block_override {
        chars.push(opener);
        targets.push(Target::Ctrl);
    }
    let mut flush = |chars: &mut Vec<char>, targets: &mut Vec<Target>| {
        let level = if mode == "plaintext" {
            let classes = chars.iter().map(|&ch| bidi_class(ch)).collect::<Vec<_>>();
            fsi_direction(&classes, 0, false).map(u8::from).unwrap_or_else(|| para_levels.last().copied().unwrap_or(para_level))
        } else { para_level };
        para_levels.push(level);
        let (levels, orig) = resolve_paragraph(chars, level);
        for (i, t) in targets.drain(..).enumerate() {
            match t {
                Target::Byte(b) => {
                    byte_levels[b] = levels[i];
                    byte_classes[b] = orig[i];
                }
                Target::Seg(si) => {
                    seg_levels[si] = levels[i];
                }
                Target::Ctrl => {}
            }
        }
        chars.clear();
    };

    let push_controls = |chars: &mut Vec<char>, targets: &mut Vec<Target>, controls: &str| {
        for c in controls.chars() { chars.push(c); targets.push(Target::Ctrl); }
    };
    for (si, seg) in segs.segs.iter().enumerate() {
        match seg.kind {
            SegKind::Break if seg.continues_bidi_paragraph => {
                chars.push('\u{2028}');
                targets.push(Target::Ctrl);
            }
            SegKind::Break => {
                // CSS directional scopes close at a paragraph break and resume
                // inside-out / outside-in across it (Writing Modes §2.4).
                for &(_, close) in scopes.iter().rev() {
                    push_controls(&mut chars, &mut targets, close);
                }
                if block_override { chars.push('\u{202C}'); targets.push(Target::Ctrl); }
                flush(&mut chars, &mut targets);
                if block_override { chars.push(opener); targets.push(Target::Ctrl); }
                for &(open, _) in &scopes { push_controls(&mut chars, &mut targets, open); }
            }
            SegKind::Word | SegKind::Space => {
                let slice = &segs.buf[seg.start..seg.end];
                let is_tab = seg.split == crate::inline_segs::SPLIT_TAB;
                for (rel, ch) in slice.char_indices() {
                    chars.push(if is_tab { '\t' } else { ch });
                    targets.push(Target::Byte(seg.start + rel));
                }
                // Soft-hyphen replacement bytes inherit the preceding character's level below.
            }
            SegKind::Bidi => {
                if let Some(ch) = char::from_u32(seg.start as u32) {
                    chars.push(ch);
                    targets.push(Target::Ctrl);
                }
            }
            SegKind::Atomic => {
                chars.push('\u{FFFC}');
                targets.push(Target::Seg(si));
            }
            SegKind::Open | SegKind::Close | SegKind::OutOfFlow | SegKind::Float => {
                let opened = match (seg.kind, &block.inline[seg.item]) {
                    (SegKind::Open, InlineItem::Open { style, .. }) => Some(inline_controls(style)),
                    _ => None,
                };
                let closed = if seg.kind == SegKind::Close { scopes.pop() } else { None };
                let isolating = opened.or(closed).is_some_and(|(open, _)| open.starts_with(['\u{2066}', '\u{2067}', '\u{2068}']));
                isolate_edges[si] = isolating;
                if let Some(scope) = opened {
                    scopes.push(scope);
                    push_controls(&mut chars, &mut targets, scope.0);
                }
                if isolating {
                    // The isolate initiator and its PDI, the outermost controls, give the
                    // box's edges their resolved level: that of the text around the box.
                    if let Some((open, _)) = opened {
                        let at = targets.len() - open.chars().count();
                        targets[at] = Target::Seg(si);
                    }
                    if let Some((_, close)) = closed {
                        push_controls(&mut chars, &mut targets, close);
                        if let Some(pdi) = targets.last_mut() { *pdi = Target::Seg(si); }
                    }
                } else {
                    // Record the embedding level active at this marker's position.
                    chars.push('\u{200B}'); // BN — transparent to W/N/I, receives current X6 level.
                    targets.push(Target::Seg(si));
                    if let Some((_, close)) = closed { push_controls(&mut chars, &mut targets, close); }
                }
            }
        }
    }
    if block_override { chars.push('\u{202C}'); targets.push(Target::Ctrl); }
    flush(&mut chars, &mut targets);

    // Copy preceding char's resolved level onto soft-hyphen bytes.
    for seg in &segs.segs {
        if seg.hyphen_end > seg.hyphen_start && seg.end > seg.start {
            let last_b = segs.buf[seg.start..seg.end]
                .char_indices()
                .next_back()
                .map_or(seg.start, |(r, _)| seg.start + r);
            let lv = byte_levels[last_b];
            for (rel, ch) in segs.buf[seg.hyphen_start..seg.hyphen_end].char_indices() {
                byte_levels[seg.hyphen_start + rel] = lv;
                byte_classes[seg.hyphen_start + rel] = bidi_class(ch);
            }
        }
    }

    let box_fragments = crate::bidi_line::paragraph_fragments(segs, &byte_levels, &seg_levels);
    Some(BidiData { para_levels, byte_levels, byte_classes, seg_levels, isolate_edges, box_fragments })
}
