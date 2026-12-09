//! Character classes for the regex engine: named classes, POSIX bracket
//! names per dialect, case folding of class contents and the normalised
//! range sets the NFA matches against.

use alloc::vec;
use alloc::vec::Vec;

use crate::regex_parse::Dialect;
use crate::unicode_tables as ut;
use crate::AccelFallback;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Named {
    /// `\w`: Unicode in Rust, the locale's in GNU.
    Word,
    /// `\d`: Unicode `Nd` in Rust, ASCII in GNU.
    Digit,
    /// `\s`: Unicode `White_Space` in Rust, the locale's in GNU.
    Space,
    /// Rust `[[:word:]]`: ASCII only.
    AsciiWord,
    /// Rust `[[:digit:]]`: ASCII only.
    AsciiDigit,
    /// Rust `[[:space:]]`: ASCII only.
    AsciiSpace,
    Alnum,
    Alpha,
    Ascii,
    Blank,
    Cntrl,
    Graph,
    Lower,
    Print,
    Punct,
    Upper,
    Xdigit,
}

/// Unit value of a byte that is not part of valid UTF-8 (matches no class, literal or `.`).
pub const INVALID_UNIT_BASE: u32 = 0x11_0000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassSet {
    pub negated: bool,
    /// Sorted, disjoint and non-adjacent after [`ClassSet::normalize`].
    pub ranges: Vec<(u32, u32)>,
    pub named: Vec<(Named, bool)>,
    /// Set when the class is a case-folded literal character (`-i`).
    pub folded_from: Option<u32>,
}

impl ClassSet {
    /// Sorts and merges overlapping or adjacent ranges and drops duplicate
    /// named items, so a class costs O(distinct ranges) to store and
    /// O(log R) to match however it was written.
    pub fn normalize(&mut self) {
        self.ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for &(lo, hi) in self.ranges.iter() {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        merged.shrink_to_fit();
        self.ranges = merged;
        let mut named: Vec<(Named, bool)> = Vec::new();
        for item in self.named.iter() {
            if !named.contains(item) {
                named.push(*item);
            }
        }
        named.shrink_to_fit();
        self.named = named;
    }

    pub fn matches(&self, unit: u32, dialect: Dialect) -> bool {
        if unit > 0x10_FFFF {
            return false;
        }
        let idx = self.ranges.partition_point(|&(lo, _)| lo <= unit);
        let in_range = idx > 0 && self.ranges.get(idx - 1).is_some_and(|&(_, hi)| unit <= hi);
        let member = in_range || self.named.iter().any(|&(named, neg)| named_matches(named, unit, dialect) != neg);
        member != self.negated
    }
}

/// `true` when `unit` is a word character for `\b`, `\w` and `-w` in this dialect.
pub fn is_word_unit(unit: u32, dialect: Dialect) -> bool {
    named_matches(Named::Word, unit, dialect)
}

pub fn named_matches(named: Named, unit: u32, dialect: Dialect) -> bool {
    if dialect == Dialect::GnuC && unit >= 0x80 {
        return false;
    }
    let Some(c) = char::from_u32(unit) else { return false };
    let glibc = dialect == Dialect::GnuUtf8;
    match named {
        Named::Word => match dialect {
            Dialect::Rust => ut::is_unicode_word(c),
            Dialect::GnuUtf8 => ut::is_glibc_word(c),
            Dialect::GnuC => ut::is_ascii_word(c),
        },
        Named::Digit => match dialect {
            Dialect::Rust => ut::is_unicode_digit(c),
            _ => c.is_ascii_digit(),
        },
        Named::Space => match dialect {
            Dialect::Rust => ut::is_unicode_space(c),
            Dialect::GnuUtf8 => ut::is_glibc_space(c),
            Dialect::GnuC => ut::is_ascii_space(c),
        },
        Named::AsciiWord => ut::is_ascii_word(c),
        Named::AsciiDigit => c.is_ascii_digit(),
        Named::AsciiSpace => ut::is_ascii_space(c),
        // Rust's POSIX classes are ASCII-only; glibc's follow the locale.
        Named::Alpha if glibc => ut::is_glibc_alpha(c),
        Named::Alpha => c.is_ascii_alphabetic(),
        Named::Alnum if glibc => ut::is_glibc_alpha(c) || c.is_ascii_digit(),
        Named::Alnum => c.is_ascii_alphanumeric(),
        Named::Blank if glibc => ut::is_glibc_blank(c),
        Named::Blank => c == ' ' || c == '\t',
        Named::Ascii => c.is_ascii(),
        Named::Cntrl => c.is_ascii_control(),
        Named::Graph => c.is_ascii_graphic(),
        Named::Lower => c.is_ascii_lowercase(),
        Named::Print => c.is_ascii_graphic() || c == ' ',
        Named::Punct => c.is_ascii_punctuation(),
        Named::Upper => c.is_ascii_uppercase(),
        Named::Xdigit => c.is_ascii_hexdigit(),
    }
}

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

/// Case variants of `c` for `-i`: ASCII pairs plus each dialect's extra folds.
pub fn case_variants(c: u32, dialect: Dialect) -> Vec<u32> {
    let mut out = vec![c];
    let Some(ch) = char::from_u32(c) else { return out };
    if ch.is_ascii_alphabetic() {
        out.push((ch as u8 ^ 0x20) as u32);
        let lower = ch.to_ascii_lowercase();
        match (dialect, lower) {
            (Dialect::Rust, 'k') => out.push(0x212A),
            (Dialect::Rust, 's') | (Dialect::GnuUtf8, 's') => out.push(0x17F),
            (Dialect::GnuUtf8, 'i') => out.push(0x131),
            _ => {}
        }
    }
    out
}

/// Folds a class for `-i`, then normalises it. Rust folds the whole set
/// before any negation (`(?i)[[:upper:]]` also takes `ſ` and `K`, and
/// `(?i)[^[:alpha:]]` excludes them).
pub fn fold_class(set: &mut ClassSet, dialect: Dialect) {
    let mut extra = Vec::new();
    for &(lo, hi) in set.ranges.iter() {
        let mut c = lo;
        while c <= hi.min(0x7F) {
            for v in case_variants(c, dialect).into_iter().skip(1) {
                extra.push((v, v));
            }
            c += 1;
        }
    }
    set.ranges.extend(extra);
    let mut letters = false;
    for item in set.named.iter_mut() {
        if matches!(item.0, Named::Upper | Named::Lower) && dialect != Dialect::GnuUtf8 {
            item.0 = Named::Alpha;
        }
        // ASCII classes holding `k` or `s` fold to Kelvin and long s in Rust.
        letters |= !item.1 && matches!(item.0, Named::Alpha | Named::Alnum | Named::AsciiWord | Named::Ascii | Named::Graph | Named::Print);
    }
    if letters && dialect == Dialect::Rust {
        set.ranges.push((0x17F, 0x17F));
        set.ranges.push((0x212A, 0x212A));
    }
    set.normalize();
}

/// The named class of a POSIX bracket name (`[[:digit:]]`) in this dialect.
pub fn posix_class(name: &str, dialect: Dialect) -> Result<Named, AccelFallback> {
    let named = match name {
        "alnum" => Named::Alnum,
        "alpha" => Named::Alpha,
        "ascii" => Named::Ascii,
        "blank" => Named::Blank,
        "cntrl" => Named::Cntrl,
        "digit" => Named::Digit,
        "graph" => Named::Graph,
        "lower" => Named::Lower,
        "print" => Named::Print,
        "punct" => Named::Punct,
        "space" => Named::Space,
        "upper" => Named::Upper,
        "word" => Named::Word,
        "xdigit" => Named::Xdigit,
        _ => return Err(fb("invalid POSIX class")),
    };
    if dialect.gnu() && matches!(named, Named::Ascii | Named::Word) {
        return Err(fb("POSIX class GNU grep does not know"));
    }
    if dialect == Dialect::GnuUtf8 && matches!(named, Named::Cntrl | Named::Graph | Named::Lower | Named::Print | Named::Punct | Named::Upper) {
        return Err(fb("locale-dependent POSIX class"));
    }
    // Rust's bracket classes are ASCII even where `\w`, `\d` and `\s` are Unicode.
    Ok(match (dialect, named) {
        (Dialect::Rust, Named::Word) => Named::AsciiWord,
        (Dialect::Rust, Named::Digit) => Named::AsciiDigit,
        (Dialect::Rust, Named::Space) => Named::AsciiSpace,
        (_, other) => other,
    })
}
