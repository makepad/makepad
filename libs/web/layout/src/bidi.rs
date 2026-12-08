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

/// Finds the first strong character direction inside an FSI..PDI span (UAX #9 P2–P3).
fn fsi_direction(classes: &[BidiClass], start: usize) -> bool {
    let mut depth = 0usize;
    for &c in &classes[start..] {
        match c {
            LRI | RLI | FSI => depth += 1,
            PDI => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            L if depth == 0 => return false,
            R | AL if depth == 0 => return true,
            _ => {}
        }
    }
    false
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
                    _ => fsi_direction(&orig, i + 1),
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
    pub(crate) para_level: u8,
    pub(crate) box_fragments: Vec<usize>,
    /// Resolved level per starting byte offset in `Segs::buf`.
    pub(crate) byte_levels: Vec<u8>,
    /// Original `BidiClass` per starting byte offset in `Segs::buf`.
    pub(crate) byte_classes: Vec<BidiClass>,
    /// Resolved level per segment index in `Segs::segs` (for Atomic/Open/Close/OOF).
    pub(crate) seg_levels: Vec<u8>,
}

/// Resolves UAX #9 paragraph levels across all bidi paragraphs of `segs`.
/// Returns `None` on the fast path when `ltr` and no bidi controls or RTL chars exist.
pub(crate) fn resolve_segs_bidi(segs: &Segs, ltr: bool) -> Option<BidiData> {
    if ltr && !segs.has_bidi {
        return None;
    }
    let para_level = if ltr { 0u8 } else { 1u8 };
    let mut byte_levels = vec![para_level; segs.buf.len()];
    let mut byte_classes = vec![L; segs.buf.len()];
    let mut seg_levels = vec![para_level; segs.segs.len()];

    enum Target {
        Byte(usize),
        Seg(usize),
        Ctrl,
    }

    let mut chars: Vec<char> = Vec::new();
    let mut targets: Vec<Target> = Vec::new();
    let mut has_tab = false;
    let mut has_explicit_ctrl = false;
    let mut flush = |chars: &mut Vec<char>, targets: &mut Vec<Target>, has_tab: &mut bool, has_explicit_ctrl: &mut bool| {
        if chars.is_empty() {
            return;
        }
        let skip_rtl_tab = !ltr && *has_tab && !*has_explicit_ctrl;
        let (levels, orig) = if skip_rtl_tab {
            (vec![0u8; chars.len()], chars.iter().map(|&c| bidi_class(c)).collect())
        } else {
            resolve_paragraph(chars, para_level)
        };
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
        *has_tab = false;
        *has_explicit_ctrl = false;
    };

    for (si, seg) in segs.segs.iter().enumerate() {
        match seg.kind {
            SegKind::Break => {
                flush(&mut chars, &mut targets, &mut has_tab, &mut has_explicit_ctrl);
            }
            SegKind::Word | SegKind::Space => {
                let slice = &segs.buf[seg.start..seg.end];
                let is_tab = seg.split == crate::inline_segs::SPLIT_TAB;
                if is_tab {
                    has_tab = true;
                }
                for (rel, ch) in slice.char_indices() {
                    chars.push(if is_tab { '\t' } else { ch });
                    targets.push(Target::Byte(seg.start + rel));
                }
                // Soft-hyphen replacement bytes inherit the preceding character's level below.
            }
            SegKind::Bidi => {
                if let Some(ch) = char::from_u32(seg.start as u32) {
                    if is_bidi_explicit_format(ch) {
                        has_explicit_ctrl = true;
                    }
                    chars.push(ch);
                    targets.push(Target::Ctrl);
                }
            }
            SegKind::Atomic => {
                chars.push('\u{FFFC}');
                targets.push(Target::Seg(si));
            }
            SegKind::Open | SegKind::Close | SegKind::OutOfFlow | SegKind::Float => {
                // Record the embedding level active at this marker's position.
                chars.push('\u{200B}'); // BN — transparent to W/N/I, receives current X6 level.
                targets.push(Target::Seg(si));
            }
        }
    }
    flush(&mut chars, &mut targets, &mut has_tab, &mut has_explicit_ctrl);

    // Copy preceding char's resolved level onto soft-hyphen bytes.
    for seg in &segs.segs {
        if seg.hyphen_end > seg.end && seg.end > seg.start {
            let last_b = segs.buf[seg.start..seg.end]
                .char_indices()
                .next_back()
                .map_or(seg.start, |(r, _)| seg.start + r);
            let lv = byte_levels[last_b];
            for (rel, ch) in segs.buf[seg.end..seg.hyphen_end].char_indices() {
                byte_levels[seg.end + rel] = lv;
                byte_classes[seg.end + rel] = bidi_class(ch);
            }
        }
    }

    let box_fragments = crate::bidi_line::paragraph_fragments(segs, &byte_levels, &seg_levels);
    Some(BidiData { para_level, byte_levels, byte_classes, seg_levels, box_fragments })
}
