//! CSS Text 3 §5.3 `line-break` strictness for CJK text: which of the UAX #14
//! `CJ`, `NS`, `IN`, `PR`, `PO` and hyphen breaks `strict`, `normal` and `loose`
//! allow, including the ones that depend on the content language being Chinese
//! or Japanese.
//!
//! Every lookup is a `match` on the character: no tables, no allocation.
#![forbid(unsafe_code)]

use makepad_web_css::WordBreak;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineBreakStrictness {
    Auto,
    Loose,
    Normal,
    Strict,
    Anywhere,
}

impl LineBreakStrictness {
    pub(crate) fn from_css(mode: Option<&str>) -> Self {
        match mode {
            Some("loose") => Self::Loose,
            Some("normal") => Self::Normal,
            Some("strict") => Self::Strict,
            Some("anywhere") => Self::Anywhere,
            _ => Self::Auto,
        }
    }
}

/// Small kana (UAX #14 `CJ`).
fn is_small_kana(ch: char) -> bool {
    matches!(ch as u32, 0x3041 | 0x3043 | 0x3045 | 0x3047 | 0x3049 | 0x3063 | 0x3083 | 0x3085 | 0x3087
        | 0x308E | 0x3095..=0x3096 | 0x30A1 | 0x30A3 | 0x30A5 | 0x30A7 | 0x30A9 | 0x30C3 | 0x30E3
        | 0x30E5 | 0x30E7 | 0x30EE | 0x30F5..=0x30F6 | 0x31F0..=0x31FF | 0xFF67..=0xFF6F)
}

/// Prolonged sound marks (UAX #14 `CJ`).
fn is_prolonged_mark(ch: char) -> bool {
    matches!(ch, 'ー' | 'ｰ')
}

/// Iteration marks (UAX #14 `NS`).
fn is_iteration_mark(ch: char) -> bool {
    matches!(ch, '々' | '〻' | 'ゝ' | 'ゞ' | 'ヽ' | 'ヾ')
}

/// Inseparable characters (UAX #14 `IN`).
fn is_inseparable(ch: char) -> bool {
    matches!(ch, '․' | '‥' | '…' | '⋯' | '︙')
}

/// East Asian prefix numerics (UAX #14 `PR`) that `loose` may break after.
fn is_prefix(ch: char) -> bool {
    matches!(ch, '±' | '€' | '№' | '﹩' | '＄' | '￡' | '￥' | '￦')
}

/// East Asian postfix numerics (UAX #14 `PO`) that `loose` may break before.
fn is_postfix(ch: char) -> bool {
    matches!(ch, '°' | '‰' | '′' | '″' | '‵' | '℃' | '℉' | '﹪' | '％' | '￠')
}

/// Hyphens that Chinese and Japanese `normal` / `loose` text may start a line with.
fn is_cj_hyphen(ch: char) -> bool {
    matches!(ch, '‐' | '–' | '〜' | '゠')
}

/// Centered punctuation (UAX #14 `NS`) that Chinese and Japanese `loose` text may
/// start a line with.
fn is_centered_punct(ch: char) -> bool {
    matches!(ch, '・' | '：' | '；' | '･' | '‼' | '⁇' | '⁈' | '⁉' | '！' | '？')
}

/// Whether `lang` (a BCP 47 tag) is written in a Chinese or Japanese writing system:
/// a `ja` / `zh` primary subtag, or a Han, kana or Japanese script subtag (`en-Hrkt`).
pub(crate) fn is_cj_lang(lang: Option<&str>) -> bool {
    let Some(lang) = lang else { return false };
    let mut tags = lang.split(['-', '_']);
    let primary = tags.next().unwrap_or("");
    if primary.len() <= 1 { return false; }
    if let Some(script) = tags.take_while(|t| t.len() != 1)
        .find(|t| t.len() == 4 && t.bytes().all(|c| c.is_ascii_alphabetic())) {
        return ["Hani", "Hans", "Hant", "Hrkt", "Hira", "Kana", "Jpan"].iter().any(|t| script.eq_ignore_ascii_case(t));
    }
    primary.eq_ignore_ascii_case("ja") || primary.eq_ignore_ascii_case("zh")
}

/// CSS Text 3 §5.3: `loose` breaks around the East Asian `PR` / `PO` numerics only in
/// Chinese and Japanese text.
fn loose_numerics(lang: Option<&str>) -> bool {
    is_cj_lang(lang)
}

/// The `(no break before, no break after)` CSS Text 3 §5.3 gives `ch` under `mode` in
/// language `lang`, or `None` when its UAX #14 class stands (`auto`, or a character
/// the strictness levels do not tailor). Without a language, the Chinese/Japanese
/// only hyphen and punctuation rules stay off; outside Chinese and Japanese, `loose`
/// prefixes and postfixes keep their UAX #14 `PR` / `PO` class.
pub(crate) fn tailored_flags(ch: char, mode: LineBreakStrictness, wb: WordBreak, lang: Option<&str>) -> Option<(bool, bool)> {
    let numeric = is_prefix(ch) || is_postfix(ch);
    if numeric && mode == LineBreakStrictness::Loose && !loose_numerics(lang) {
        return None;
    }
    let tailored = is_small_kana(ch) || is_prolonged_mark(ch) || is_iteration_mark(ch) || is_inseparable(ch)
        || numeric || (is_cj_lang(lang) && (is_cj_hyphen(ch) || is_centered_punct(ch)));
    (tailored && mode != LineBreakStrictness::Auto)
        .then(|| (forbids_break_before_in(ch, mode, wb, lang), forbids_break_after(ch, mode, wb)))
}

/// CSS Text 3 §5.3: whether a line may not break before `ch` under `mode`,
/// independent of the content language. `keep-all` keeps the kana and marks
/// glued to the preceding letter.
pub(crate) fn forbids_break_before(ch: char, mode: LineBreakStrictness, wb: WordBreak) -> bool {
    use LineBreakStrictness as M;
    if mode == M::Anywhere {
        return false;
    }
    if is_small_kana(ch) || is_prolonged_mark(ch) {
        return mode == M::Strict || wb == WordBreak::KeepAll;
    }
    if is_iteration_mark(ch) {
        return mode != M::Loose || wb == WordBreak::KeepAll;
    }
    if is_inseparable(ch) || is_postfix(ch) {
        return mode != M::Loose;
    }
    false
}

/// CSS Text 3 §5.3: whether a line may not break after `ch` under `mode`.
pub(crate) fn forbids_break_after(ch: char, mode: LineBreakStrictness, _wb: WordBreak) -> bool {
    mode != LineBreakStrictness::Loose && mode != LineBreakStrictness::Anywhere && is_prefix(ch)
}

/// [`forbids_break_before`] for content in language `lang`: Chinese and Japanese
/// also let `normal` and `loose` lines start with `‐ – 〜 ゠`, and `loose` lines with
/// centered punctuation.
pub(crate) fn forbids_break_before_in(ch: char, mode: LineBreakStrictness, wb: WordBreak, lang: Option<&str>) -> bool {
    use LineBreakStrictness as M;
    if is_cj_lang(lang) {
        if is_cj_hyphen(ch) {
            return !matches!(mode, M::Normal | M::Loose | M::Anywhere);
        }
        if is_centered_punct(ch) {
            return !matches!(mode, M::Loose | M::Anywhere);
        }
    }
    forbids_break_before(ch, mode, wb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line_break::{tailored_class, BreakClass};

    #[test]
    fn east_asian_prefixes_stay_with_the_following_ideograph_in_normal_and_strict_text() {
        let breaks = |mode, lang| crate::line_break::break_opportunities_for_lang(
            "文￥字文", Some(mode), WordBreak::Normal, Some(lang),
        ).collect::<Vec<_>>();
        for lang in ["ja", "zh-Hans", "und-Jpan"] {
            assert_eq!(breaks("normal", lang), [3, 9]);
            assert_eq!(breaks("strict", lang), [3, 9]);
            assert_eq!(breaks("loose", lang), [3, 6, 9]);
            assert_eq!(breaks("anywhere", lang), [3, 6, 9]);
        }
        assert_eq!(breaks("strict", "en"), [3, 9]);
    }

    #[test]
    fn line_break_strict_vs_loose_cjk_small_kana_and_prolonged_mark() {
        use LineBreakStrictness as M;
        let nb = WordBreak::Normal;
        for ch in ['ぁ', 'ッ', 'ョ', 'ー', 'ｰ'] {
            assert!(forbids_break_before(ch, M::Strict, nb), "strict: no break before {ch:?}");
            assert!(!forbids_break_before(ch, M::Normal, nb), "normal: break before {ch:?}");
            assert!(!forbids_break_before(ch, M::Loose, nb), "loose: break before {ch:?}");
            assert!(forbids_break_before(ch, M::Loose, WordBreak::KeepAll), "keep-all: {ch:?} stays glued");
        }
        for ch in ['々', 'ゝ', 'ヾ'] {
            assert!(forbids_break_before(ch, M::Normal, nb) && !forbids_break_before(ch, M::Loose, nb),
                "iteration mark {ch:?}: loose only");
        }
        assert!(forbids_break_before('‥', M::Normal, nb) && !forbids_break_before('‥', M::Loose, nb), "IN: loose only");
        assert!(forbids_break_after('￥', M::Strict, nb) && !forbids_break_after('￥', M::Loose, nb), "PR: loose breaks after");
        assert!(!forbids_break_before('ぁ', M::Anywhere, nb) && !forbids_break_after('￥', M::Anywhere, nb), "anywhere");
        // The language-dependent hyphen and centered-punctuation breaks.
        for lang in [Some("ja"), Some("zh-Hant"), Some("JA-jp")] {
            assert!(!forbids_break_before_in('〜', M::Normal, nb, lang), "{lang:?}: normal breaks before 〜");
            assert!(forbids_break_before_in('〜', M::Strict, nb, lang), "{lang:?}: strict keeps 〜");
            assert!(!forbids_break_before_in('・', M::Loose, nb, lang), "{lang:?}: loose breaks before ・");
            assert!(forbids_break_before_in('・', M::Normal, nb, lang), "{lang:?}: normal keeps ・");
        }
        assert!(tailored_flags('〜', M::Normal, nb, Some("en")).is_none() && tailored_flags('〜', M::Normal, nb, None).is_none(),
            "〜 is tailored only for zh/ja");
        assert!(tailored_flags('ッ', M::Auto, nb, None).is_none(), "auto keeps the UAX #14 class");
        // `loose` PR / PO: relaxed for Chinese and Japanese (and script subtags), UAX #14 elsewhere.
        assert!(is_cj_lang(Some("en-Hrkt")) && is_cj_lang(Some("und-hani")) && !is_cj_lang(Some("en")) && !is_cj_lang(Some("")));
        for lang in [Some("ja"), Some("en-Hrkt")] {
            assert_eq!(tailored_flags('°', M::Loose, nb, lang), Some((false, false)), "{lang:?}: loose breaks before °");
            assert_eq!(tailored_flags('￥', M::Loose, nb, lang), Some((false, false)), "{lang:?}: loose breaks after ￥");
        }
        for lang in [None, Some("en"), Some("de"), Some("")] {
            assert!(tailored_flags('°', M::Loose, nb, lang).is_none() && tailored_flags('€', M::Loose, nb, lang).is_none(),
                "{lang:?}: loose keeps PO / PR");
            let po = |a, b| tailored_class(a, Some("loose"), lang, true).breaks_before(tailored_class(b, Some("loose"), lang, true));
            assert!(!po('文', '°') && !po('文', '％') && po('％', '字'), "{lang:?}: PO starts no line, ends one");
            assert!(!po('€', '字') && !po('＄', '字'), "{lang:?}: PR ends no line");
        }
        // The classes the segmenter uses follow the same rules.
        let pair = |a: char, b: char, mode| tailored_class(a, mode, None, true).breaks_before(tailored_class(b, mode, None, true));
        assert!(!pair('文', 'ッ', Some("strict")) && pair('文', 'ッ', Some("normal")), "small kana by strictness");
        assert!(!pair('文', 'ー', Some("strict")) && pair('文', 'ー', Some("loose")), "prolonged mark by strictness");
        let cls = |ch, lang| tailored_class(ch, Some("normal"), lang, true);
        assert!(BreakClass::default().breaks_before(cls('〜', Some("ja"))) || cls('文', None).breaks_before(cls('〜', Some("ja"))),
            "ja normal: a break before 〜");
        assert!(!cls('文', None).breaks_before(cls('〜', None)), "no language: no break before 〜");
    }
}
