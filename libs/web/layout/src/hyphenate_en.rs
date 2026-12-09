#![forbid(unsafe_code)]

//! Conservative English syllabification for automatic hyphenation. Manual
//! soft hyphens take precedence throughout a word (CSS Text §5.4).
use makepad_web_css::{ComputedStyle, Hyphens, PropId};

fn vowel(c: u8) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

fn word_breaks(word: &str, offsets: &mut Vec<usize>) {
    let lower = word.to_ascii_lowercase();
    let b = lower.as_bytes();
    // Common productive suffixes carry their own syllable boundaries.
    let suffix = [
        "ization", "ation", "tion", "sion", "ment", "ness", "less", "ful", "able", "ible", "ing", "ate",
    ]
    .into_iter()
    .find(|s| b.len() > s.len() + 1 && lower.ends_with(s));
    let stem = suffix.map_or(b.len(), |s| b.len() - s.len());
    let mut previous = None;
    for i in 0..stem {
        if !vowel(b[i]) {
            continue;
        }
        let ending = &lower[i..];
        if b[i] == b'e' && matches!(ending, "e" | "es") && i > 0 && b[i - 1] != b'l' {
            continue;
        }
        if let Some(prev) = previous {
            let cluster = &lower[prev + 1..i];
            let cut = if cluster.is_empty() {
                if matches!(
                    &lower[prev..=i],
                    "ea" | "ee" | "ie" | "oo" | "ou" | "oi" | "ai" | "au" | "oa" | "ay" | "ey"
                ) {
                    previous = Some(i);
                    continue;
                }
                i
            } else if cluster.len() == 1 && (cluster == "x" || (cluster == "g" && b[i] == b'u')) {
                i
            } else {
                // A consonant blend that can start a syllable stays together.
                let onset = [
                    "str", "spl", "spr", "scr", "ph", "th", "ch", "sh", "pl", "pr", "bl", "br", "cl", "cr", "dr",
                    "fl", "fr", "gl", "gr", "sk", "sl", "sm", "sn", "sp", "st", "sw", "tr",
                ]
                .into_iter()
                .find(|s| cluster.ends_with(s))
                .map_or(1, str::len);
                i - onset
            };
            offsets.push(cut);
        }
        previous = Some(i);
    }
    if let Some(s) = suffix {
        // With -ation a single consonant belongs to the preceding stressed
        // syllable or to the onset of -a-. Both are possible in English.
        if s == "ation" {
            let c = b[stem - 1];
            if c == b'n' {
                offsets.push(stem);
            } else {
                offsets.push(stem - 1);
                offsets.push(stem + 1);
            }
        } else {
            offsets.push(stem);
            if s == "ization" {
                offsets.extend([stem + 1, stem + 3]);
            }
        }
    }
}

pub(crate) fn opportunities(text: &str, style: &ComputedStyle) -> Vec<usize> {
    let inh = &style.inherited;
    if inh.hyphens != Hyphens::Auto
        || !inh
            .lang()
            .is_some_and(|tag| tag.split('-').next().unwrap_or("").eq_ignore_ascii_case("en"))
    {
        return Vec::new();
    }
    let raw = crate::text_hang::property(style, PropId::HyphenateLimitChars).unwrap_or("auto");
    let mut limits = raw.split_ascii_whitespace();
    let min_word = limits.next().and_then(|n| n.parse().ok()).unwrap_or(5);
    let prefix = limits.next();
    let suffix = limits.next().or(prefix);
    let prefix = prefix.and_then(|n| n.parse().ok()).unwrap_or(2);
    let suffix = suffix.and_then(|n| n.parse().ok()).unwrap_or(2);
    let mut result = Vec::new();
    let mut points = Vec::new();
    for word in text.split(|c: char| !c.is_alphabetic() && c != '\u{ad}') {
        if word.len() < min_word || !word.bytes().all(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let start = word.as_ptr() as usize - text.as_ptr() as usize;
        points.clear();
        word_breaks(word, &mut points);
        points.sort_unstable();
        points.dedup();
        result.extend(
            points
                .iter()
                .copied()
                .filter(|&p| p >= prefix && word.len() - p >= suffix)
                .map(|p| start + p),
        );
    }
    result
}

/// Resolve words across inline boundaries. Out-of-flow placeholders are
/// transparent. Atomic inlines and forced breaks start a new text context.
pub(crate) fn for_items(items: &[crate::box_tree::InlineItem<'_>]) -> Vec<Vec<usize>> {
    use crate::box_tree::InlineItem;
    if !items
        .iter()
        .any(|it| matches!(it, InlineItem::Text { style, .. } if style.inherited.hyphens == Hyphens::Auto))
    {
        return Vec::new();
    }
    let mut result = vec![Vec::new(); items.len()];
    let mut spans = Vec::new();
    let mut group = String::new();
    let mut active: Option<&ComputedStyle> = None;
    let flush = |group: &mut String,
                 spans: &mut Vec<(usize, usize)>,
                 active: Option<&ComputedStyle>,
                 result: &mut [Vec<usize>]| {
        if let Some(style) = active {
            for at in opportunities(group, style) {
                let i = spans.partition_point(|&(_, end)| end < at);
                let start = if i == 0 { 0 } else { spans[i - 1].1 };
                result[spans[i].0].push(at - start);
            }
        }
        group.clear();
        spans.clear();
    };
    for (i, it) in items.iter().enumerate() {
        match it {
            InlineItem::Text { style, text, .. } => {
                if active.is_some_and(|s| {
                    s.inherited.hyphens != style.inherited.hyphens
                        || s.inherited.lang() != style.inherited.lang()
                        || crate::text_hang::property(s, PropId::HyphenateLimitChars)
                            != crate::text_hang::property(style, PropId::HyphenateLimitChars)
                }) {
                    flush(&mut group, &mut spans, active, &mut result);
                }
                active = Some(style);
                group.push_str(text);
                spans.push((i, group.len()));
            }
            InlineItem::Atomic(_) | InlineItem::Break(_) => {
                flush(&mut group, &mut spans, active.take(), &mut result);
            }
            _ => {}
        }
    }
    flush(&mut group, &mut spans, active, &mut result);
    result
}
