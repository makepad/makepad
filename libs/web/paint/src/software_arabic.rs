#![forbid(unsafe_code)]
//! Software Arabic shaping fallback for the conformance rasterizer.
//!
//! Layout's Unicode §9.2 joining pass (`TextFragment::visit_arabic_joins`) decides
//! each letter's isolated, final, initial or medial form in logical order; this
//! module names the compatibility scalar for that form (Presentation Forms-A/B) and
//! the lam-alef ligatures. The rasterizer then looks the scalar up in the face that
//! the *source* letter selected (`software_font::positional_id`), keeping the base
//! glyph when that face lacks it. Marks keep their source order and glyphs.

use makepad_web_layout::TextFragment;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ArabicForm {
    Isolated,
    Final,
    Initial,
    Medial,
}

/// `(base, [isolated, final, initial, medial])`; zero is a form the letter lacks.
/// Explicit entries, never arithmetic: `0649` takes its initial and medial forms from
/// Forms-A, and `FE70..FE7F` are spacing mark forms, not letters.
const FORMS: &[(u32, [u32; 4])] = &[
    (0x0621, [0xFE80, 0, 0, 0]), (0x0622, [0xFE81, 0xFE82, 0, 0]), (0x0623, [0xFE83, 0xFE84, 0, 0]),
    (0x0624, [0xFE85, 0xFE86, 0, 0]), (0x0625, [0xFE87, 0xFE88, 0, 0]),
    (0x0626, [0xFE89, 0xFE8A, 0xFE8B, 0xFE8C]), (0x0627, [0xFE8D, 0xFE8E, 0, 0]),
    (0x0628, [0xFE8F, 0xFE90, 0xFE91, 0xFE92]), (0x0629, [0xFE93, 0xFE94, 0, 0]),
    (0x062A, [0xFE95, 0xFE96, 0xFE97, 0xFE98]), (0x062B, [0xFE99, 0xFE9A, 0xFE9B, 0xFE9C]),
    (0x062C, [0xFE9D, 0xFE9E, 0xFE9F, 0xFEA0]), (0x062D, [0xFEA1, 0xFEA2, 0xFEA3, 0xFEA4]),
    (0x062E, [0xFEA5, 0xFEA6, 0xFEA7, 0xFEA8]), (0x062F, [0xFEA9, 0xFEAA, 0, 0]),
    (0x0630, [0xFEAB, 0xFEAC, 0, 0]), (0x0631, [0xFEAD, 0xFEAE, 0, 0]), (0x0632, [0xFEAF, 0xFEB0, 0, 0]),
    (0x0633, [0xFEB1, 0xFEB2, 0xFEB3, 0xFEB4]), (0x0634, [0xFEB5, 0xFEB6, 0xFEB7, 0xFEB8]),
    (0x0635, [0xFEB9, 0xFEBA, 0xFEBB, 0xFEBC]), (0x0636, [0xFEBD, 0xFEBE, 0xFEBF, 0xFEC0]),
    (0x0637, [0xFEC1, 0xFEC2, 0xFEC3, 0xFEC4]), (0x0638, [0xFEC5, 0xFEC6, 0xFEC7, 0xFEC8]),
    (0x0639, [0xFEC9, 0xFECA, 0xFECB, 0xFECC]), (0x063A, [0xFECD, 0xFECE, 0xFECF, 0xFED0]),
    (0x0641, [0xFED1, 0xFED2, 0xFED3, 0xFED4]), (0x0642, [0xFED5, 0xFED6, 0xFED7, 0xFED8]),
    (0x0643, [0xFED9, 0xFEDA, 0xFEDB, 0xFEDC]), (0x0644, [0xFEDD, 0xFEDE, 0xFEDF, 0xFEE0]),
    (0x0645, [0xFEE1, 0xFEE2, 0xFEE3, 0xFEE4]), (0x0646, [0xFEE5, 0xFEE6, 0xFEE7, 0xFEE8]),
    (0x0647, [0xFEE9, 0xFEEA, 0xFEEB, 0xFEEC]), (0x0648, [0xFEED, 0xFEEE, 0, 0]),
    (0x0649, [0xFEEF, 0xFEF0, 0xFBE8, 0xFBE9]), (0x064A, [0xFEF1, 0xFEF2, 0xFEF3, 0xFEF4]),
    (0x0671, [0xFB50, 0xFB51, 0, 0]), (0x0679, [0xFB66, 0xFB67, 0xFB68, 0xFB69]),
    (0x067E, [0xFB56, 0xFB57, 0xFB58, 0xFB59]), (0x0686, [0xFB7A, 0xFB7B, 0xFB7C, 0xFB7D]),
    (0x0688, [0xFB88, 0xFB89, 0, 0]), (0x0691, [0xFB8C, 0xFB8D, 0, 0]), (0x0698, [0xFB8A, 0xFB8B, 0, 0]),
    (0x06A9, [0xFB8E, 0xFB8F, 0xFB90, 0xFB91]), (0x06AF, [0xFB92, 0xFB93, 0xFB94, 0xFB95]),
    (0x06BA, [0xFB9E, 0xFB9F, 0, 0]), (0x06BE, [0xFBAA, 0xFBAB, 0xFBAC, 0xFBAD]),
    (0x06C1, [0xFBA6, 0xFBA7, 0xFBA8, 0xFBA9]), (0x06CC, [0xFBFC, 0xFBFD, 0xFBFE, 0xFBFF]),
    (0x06D2, [0xFBAE, 0xFBAF, 0, 0]),
];

/// The compatibility scalar that draws `base` in `form`, if Unicode encodes one.
pub(crate) fn presentation_form(base: char, form: ArabicForm) -> Option<char> {
    let i = FORMS.binary_search_by_key(&(base as u32), |&(b, _)| b).ok()?;
    let code = FORMS[i].1[form as usize];
    if code == 0 { None } else { char::from_u32(code) }
}

/// The lam-alef ligature for `alef` after a lam: final when a letter joins the lam.
pub(crate) fn lam_alef_form(alef: char, joins_preceding: bool) -> Option<char> {
    let (isolated, last) = match alef {
        '\u{0622}' => ('\u{FEF5}', '\u{FEF6}'),
        '\u{0623}' => ('\u{FEF7}', '\u{FEF8}'),
        '\u{0625}' => ('\u{FEF9}', '\u{FEFA}'),
        '\u{0627}' => ('\u{FEFB}', '\u{FEFC}'),
        _ => return None,
    };
    Some(if joins_preceding { last } else { isolated })
}

/// What the software shaper tries for one scalar of a logical run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Choice {
    /// The source scalar's own glyph.
    Base,
    /// A positional form, looked up in the face the source scalar selected.
    Form(char),
    /// A lam joined to the alef at byte `at`: the ligature when the alef selects the
    /// same face and that face has it (the alef is then consumed), else `fallback`.
    LamAlef { ligature: char, alef: char, at: usize, fallback: Option<char> },
}

/// Arabic letters and literal forms (bidi class AL) whose runs arrive in logical order.
pub(crate) fn strong_arabic(c: char) -> bool {
    matches!(c as u32, 0x0608 | 0x060B | 0x060D | 0x061B..=0x064A | 0x066D..=0x066F | 0x0671..=0x06D5
        | 0x06E5..=0x06E6 | 0x06EE..=0x06EF | 0x06FA..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08C9
        | 0xFB50..=0xFD3D | 0xFD50..=0xFDFF | 0xFE70..=0xFEFC)
}

/// Scalars that may sit between a lam and its alef without breaking the ligature: exactly
/// those layout joins across (joining type `T`), so layout measures what paint draws.
fn transparent_mark(c: char) -> bool {
    makepad_web_layout::TextFragment::joins_transparently(c)
}

/// The alef a lam at `from` would ligate with, across transparent marks only.
fn alef_after(text: &str, from: usize) -> Option<(char, usize)> {
    for (i, c) in text.get(from..)?.char_indices() {
        if lam_alef_form(c, false).is_some() {
            return Some((c, from + i));
        }
        if !transparent_mark(c) {
            return None;
        }
    }
    None
}

/// One choice per scalar of logical `text`, or `None` when it has no Arabic letter or
/// literal form (no allocation for other scripts).
pub(crate) fn choices(text: &str) -> Option<Vec<Choice>> {
    if text.is_ascii() || !text.chars().any(strong_arabic) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    TextFragment::visit_arabic_joins(text, |byte, ch, before, after| {
        let form = match (before, after) {
            (false, false) => ArabicForm::Isolated,
            (true, false) => ArabicForm::Final,
            (false, true) => ArabicForm::Initial,
            (true, true) => ArabicForm::Medial,
        };
        let fallback = presentation_form(ch, form);
        let lam_alef = (ch == '\u{0644}' && after).then(|| alef_after(text, byte + ch.len_utf8())).flatten();
        out.push(match lam_alef {
            Some((alef, at)) => {
                let ligature = lam_alef_form(alef, before).expect("alef_after returns ligating alefs");
                Choice::LamAlef { ligature, alef, at, fallback }
            }
            None => fallback.map_or(Choice::Base, Choice::Form),
        });
    });
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Choice::*;

    #[test]
    fn forms_follow_joins_and_lam_alef_needs_adjacent_letters() {
        assert!(FORMS.windows(2).all(|w| w[0].0 < w[1].0), "sorted for binary search");
        assert!(FORMS.iter().all(|(_, f)| f.iter().all(|&c| c == 0 || !(0xFE70..=0xFE7F).contains(&c))));
        let beh = |form| presentation_form('\u{0628}', form);
        assert_eq!([ArabicForm::Isolated, ArabicForm::Final, ArabicForm::Initial, ArabicForm::Medial].map(beh),
            [Some('\u{FE8F}'), Some('\u{FE90}'), Some('\u{FE91}'), Some('\u{FE92}')]);
        assert_eq!(presentation_form('\u{0649}', ArabicForm::Medial), Some('\u{FBE9}'));
        assert_eq!(presentation_form('\u{0627}', ArabicForm::Initial), None);
        assert_eq!(presentation_form('\u{FE8F}', ArabicForm::Isolated), None, "literal forms stay literal");

        assert_eq!(choices("abc"), None);
        assert_eq!(choices("\u{05D0}\u{05D1}"), None, "Hebrew is not shaped here");
        // ain-beh-ain: initial, medial, final. ZWJ leads into a final, ZWNJ keeps an isolated.
        assert_eq!(choices("\u{0639}\u{0628}\u{0639}").unwrap(), [Form('\u{FECB}'), Form('\u{FE92}'), Form('\u{FECA}')]);
        assert_eq!(choices("\u{200D}\u{0628}\u{200C}").unwrap(), [Base, Form('\u{FE90}'), Base]);
        // Lam-alef across a mark: the alef keeps its final form for the fallback.
        let lam = choices("\u{0639}\u{0644}\u{064E}\u{0627}").unwrap();
        assert_eq!(lam[1], LamAlef { ligature: '\u{FEFC}', alef: '\u{0627}', at: 6, fallback: Some('\u{FEE0}') });
        assert_eq!(lam[2..], [Base, Form('\u{FE8E}')]);
        assert_eq!(choices("\u{0644}\u{0622}").unwrap()[0],
            LamAlef { ligature: '\u{FEF5}', alef: '\u{0622}', at: 2, fallback: Some('\u{FEDF}') });
        // ZWNJ stops joining; ZWJ is an explicit boundary the ligature does not skip. SHY and
        // the other transparent format controls are skipped like marks, as layout skips them.
        assert_eq!(choices("\u{0644}\u{200C}\u{0627}").unwrap(), [Form('\u{FEDD}'), Base, Form('\u{FE8D}')]);
        assert_eq!(choices("\u{0644}\u{200D}\u{0627}").unwrap()[0], Form('\u{FEDF}'));
        for between in ['\u{00AD}', '\u{200B}', '\u{2060}'] {
            assert_eq!(choices(&format!("\u{0644}{between}\u{0627}")).unwrap()[0],
                LamAlef { ligature: '\u{FEFB}', alef: '\u{0627}', at: 2 + between.len_utf8(), fallback: Some('\u{FEDF}') }, "{between:?}");
        }
        assert_eq!(choices("\u{0644}\u{0628}").unwrap()[0], Form('\u{FEDF}'));
    }
}
