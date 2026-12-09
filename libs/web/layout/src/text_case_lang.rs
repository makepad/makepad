#![forbid(unsafe_code)]

//! Language-sensitive Unicode SpecialCasing and CSS Text Greek uppercasing.
//! The caller supplies one extended grapheme and its original word context.
use makepad_web_css::{ComputedStyle, TextTransform};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Locale {
    Default,
    Turkic,
    Lithuanian,
    Greek,
    Dutch,
}

impl Locale {
    pub(crate) fn for_style(style: &ComputedStyle) -> Self {
        if style.inherited.text_transform == TextTransform::None {
            return Self::Default;
        }
        let mut tags = style.inherited.lang().unwrap_or("").split('-');
        let primary = tags.next().unwrap_or("");
        if primary.len() <= 1 { return Self::Default; }
        if let Some(script) = tags.take_while(|t| t.len() != 1)
            .find(|tag| tag.len() == 4 && tag.bytes().all(|c| c.is_ascii_alphabetic())) {
            let default_script = if primary.eq_ignore_ascii_case("el") {
                "Grek"
            } else {
                "Latn"
            };
            if !script.eq_ignore_ascii_case(default_script) {
                return Self::Default;
            }
        }
        if primary.eq_ignore_ascii_case("tr") || primary.eq_ignore_ascii_case("az") {
            Self::Turkic
        } else if primary.eq_ignore_ascii_case("lt") {
            Self::Lithuanian
        } else if primary.eq_ignore_ascii_case("el") {
            Self::Greek
        } else if primary.eq_ignore_ascii_case("nl") {
            Self::Dutch
        } else {
            Self::Default
        }
    }
}

fn greek_vowel(ch: char) -> Option<char> {
    Some(match ch {
        'Ά'
        | 'ά'
        | '\u{1F00}'..='\u{1F0F}'
        | '\u{1F70}'..='\u{1F71}'
        | '\u{1FB0}'..='\u{1FB1}'
        | '\u{1FB6}'
        | '\u{1FB8}'..='\u{1FBB}' => 'Α',
        'Έ'
        | 'έ'
        | '\u{1F10}'..='\u{1F15}'
        | '\u{1F18}'..='\u{1F1D}'
        | '\u{1F72}'..='\u{1F73}'
        | '\u{1FC8}'..='\u{1FC9}' => 'Ε',
        'Ή' | 'ή' | '\u{1F20}'..='\u{1F2F}' | '\u{1F74}'..='\u{1F75}' | '\u{1FC6}' | '\u{1FCA}'..='\u{1FCB}' => {
            'Η'
        }
        'Ί'
        | 'ί'
        | '\u{1F30}'..='\u{1F3F}'
        | '\u{1F76}'..='\u{1F77}'
        | '\u{1FD0}'..='\u{1FD1}'
        | '\u{1FD6}'
        | '\u{1FD8}'..='\u{1FDB}' => 'Ι',
        'Ό'
        | 'ό'
        | '\u{1F40}'..='\u{1F45}'
        | '\u{1F48}'..='\u{1F4D}'
        | '\u{1F78}'..='\u{1F79}'
        | '\u{1FF8}'..='\u{1FF9}' => 'Ο',
        'Ύ'
        | 'ύ'
        | '\u{1F50}'..='\u{1F57}'
        | '\u{1F59}'
        | '\u{1F5B}'
        | '\u{1F5D}'
        | '\u{1F5F}'
        | '\u{1F7A}'..='\u{1F7B}'
        | '\u{1FE0}'..='\u{1FE1}'
        | '\u{1FE6}'
        | '\u{1FE8}'..='\u{1FEB}' => 'Υ',
        'Ώ' | 'ώ' | '\u{1F60}'..='\u{1F6F}' | '\u{1F7C}'..='\u{1F7D}' | '\u{1FF6}' | '\u{1FFA}'..='\u{1FFB}' => {
            'Ω'
        }
        'ΐ' | '\u{1FD2}'..='\u{1FD3}' | '\u{1FD7}' => 'Ϊ',
        'ΰ' | '\u{1FE2}'..='\u{1FE3}' | '\u{1FE7}' => 'Ϋ',
        _ => return None,
    })
}

fn accent(ch: char) -> bool {
    matches!(
        ch,
        '\u{300}' | '\u{301}' | '\u{313}' | '\u{314}' | '\u{342}' | '\u{343}'
    )
}

pub(crate) fn transform(
    locale: Locale,
    style: &ComputedStyle,
    text: &str,
    start: usize,
    end: usize,
    capitalize: &mut bool,
    dutch_j: &mut bool,
    output: &mut String,
) -> bool {
    use Locale::*;
    use TextTransform::*;
    let cluster = &text[start..end];
    let mut chars = cluster.chars();
    let base = chars.next().unwrap();
    let marks = chars.as_str();
    let mut mapped = String::new();
    let mut omit_dot = false;
    let mut omit_accents = false;
    match (locale, style.inherited.text_transform, base) {
        (Turkic, Uppercase, 'i') | (Turkic, Capitalize, 'i')
            if *capitalize || style.inherited.text_transform == Uppercase =>
        {
            mapped.push('İ')
        }
        (Turkic, Lowercase, 'İ') => mapped.push('i'),
        (Turkic, Lowercase, 'I') => {
            omit_dot = marks
                .chars()
                .take_while(|&ch| ch == '\u{307}' || !above(ch))
                .any(|ch| ch == '\u{307}');
            mapped.push(if omit_dot { 'i' } else { 'ı' });
        }
        (Lithuanian, Lowercase, 'Ì' | 'Í' | 'Ĩ') => {
            mapped.push_str("i\u{307}");
            mapped.push(match base {
                'Ì' => '\u{300}',
                'Í' => '\u{301}',
                _ => '\u{303}',
            });
        }
        (Lithuanian, Lowercase, 'I' | 'J' | 'Į') if marks.chars().any(above) => {
            mapped.extend(base.to_lowercase());
            mapped.push('\u{307}');
        }
        (Lithuanian, Uppercase, 'i' | 'j' | 'į') if marks.contains('\u{307}') => {
            mapped.extend(base.to_uppercase());
            omit_dot = true;
        }
        (Dutch, Capitalize, 'i' | 'I')
            if *capitalize && text[end..].starts_with(['j', 'J']) && marks.is_empty() =>
        {
            mapped.push('I');
            *dutch_j = true;
        }
        (Dutch, Capitalize, 'j' | 'J') if *dutch_j => {
            mapped.push('J');
            *dutch_j = false;
        }
        (Greek, Uppercase, _)
            if ('\u{370}'..='\u{3ff}').contains(&base) || ('\u{1f00}'..='\u{1fff}').contains(&base) =>
        {
            let prev = text[..start].chars().next_back();
            let next = text[end..].chars().next();
            let isolated_eta = matches!(base, 'ή' | 'Ή')
                && !prev.is_some_and(char::is_alphabetic)
                && !next.is_some_and(char::is_alphabetic);
            let follows_stress =
                prev.is_some_and(|c| matches!(c, 'ά' | 'έ' | 'ή' | 'ί' | 'ό' | 'ύ' | 'ώ' | '\u{301}'));
            if isolated_eta {
                mapped.push('Ή');
            } else if follows_stress && matches!(base, 'ι' | 'υ') {
                mapped.push(if base == 'ι' { 'Ϊ' } else { 'Ϋ' });
            } else if let Some(vowel) = greek_vowel(base) {
                mapped.push(vowel);
            } else {
                mapped.extend(base.to_uppercase());
            }
            omit_accents = true;
        }
        _ => return false,
    }
    for ch in marks.chars() {
        if omit_dot && ch == '\u{307}' {
            omit_dot = false;
            continue;
        }
        if omit_accents && accent(ch) {
            continue;
        }
        mapped.push(ch);
    }
    for ch in mapped.chars() {
        super::apply_text_transform(output, ch, style, capitalize);
    }
    true
}

// Combining marks of class Above used with Latin i, j and i-ogonek.
fn above(ch: char) -> bool {
    matches!(ch, '\u{300}'..='\u{314}' | '\u{33D}'..='\u{344}' | '\u{346}' | '\u{34A}'..='\u{34C}')
}
