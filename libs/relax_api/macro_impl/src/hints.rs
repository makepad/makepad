// The vocabulary of Relax's hint attributes and its one parser. This file is
// relax-api-macro-impl's module `hints` (the attributes validate with it, under rustc and under
// Relax) and, through an `include!`, relax-base's `hints` (what Relax's phases read). So it is
// std only, and has no `//!` lines or inner attributes, which an included file cannot have.

/// The hints on one item. A hint only permits Relax to compile the item differently: rustc
/// builds it as if the hint were not there, so no hint may change what a correct program does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RelaxHints {
    /// one bit per hint that takes no parameter index: the associated constants
    flags: u32,
    /// `specialize(i, ..)`: bit `i` is set for the fn's parameter `i` (from 0, a receiver counted)
    pub specialize_args: u32,
}

/// Each argument-less hint's attribute name, the spelling [`RelaxHints`] prints, and its value.
/// `simd(fast)` is also written `simd_fast`; it and `specialize` are parsed by name.
const FLAG_HINTS: [(&str, &str, RelaxHints); 8] = [
    ("devirt", "devirt", RelaxHints::DEVIRT),
    ("simd_fast", "simd(fast)", RelaxHints::SIMD_FAST),
    ("pure", "pure", RelaxHints::PURE),
    ("runtime_const", "runtime_const", RelaxHints::RUNTIME_CONST),
    ("cold_stub", "cold_stub", RelaxHints::COLD_STUB),
    ("no_alias", "no_alias", RelaxHints::NO_ALIAS),
    ("escape_free", "escape_free", RelaxHints::ESCAPE_FREE),
    ("hot_loop", "hot_loop", RelaxHints::HOT_LOOP),
];

const EXPECTED: &str = "expected devirt, simd(fast), simd_fast, pure, runtime_const, specialize(..), cold_stub, no_alias, escape_free or hot_loop";

impl RelaxHints {
    pub const NONE: Self = Self::flag(0);
    pub const DEVIRT: Self = Self::flag(1 << 0);
    pub const SIMD_FAST: Self = Self::flag(1 << 1);
    pub const PURE: Self = Self::flag(1 << 2);
    pub const RUNTIME_CONST: Self = Self::flag(1 << 3);
    pub const COLD_STUB: Self = Self::flag(1 << 4);
    pub const NO_ALIAS: Self = Self::flag(1 << 5);
    pub const ESCAPE_FREE: Self = Self::flag(1 << 6);
    pub const HOT_LOOP: Self = Self::flag(1 << 7);

    const fn flag(flags: u32) -> Self {
        Self { flags, specialize_args: 0 }
    }

    pub const fn is_empty(self) -> bool {
        self.flags == 0 && self.specialize_args == 0
    }

    /// Whether every hint of `other`, its specialized parameters included, is in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.flags & other.flags == other.flags && self.specialize_args & other.specialize_args == other.specialize_args
    }

    /// The hints of both: what several attributes on one item ask together.
    pub const fn union(self, other: Self) -> Self {
        Self { flags: self.flags | other.flags, specialize_args: self.specialize_args | other.specialize_args }
    }

    /// [`parse_relax_hint_attr`].
    pub fn parse_attr(path_segments: &[&str], args: &str) -> Result<Self, String> {
        parse_relax_hint_attr(path_segments, args)
    }
}

/// The hints as the arguments of one `relax_hint(..)`, which parse back to the same value
/// (empty for no hint).
impl std::fmt::Display for RelaxHints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut sep = "";
        for (_, spelling, hint) in FLAG_HINTS {
            if self.contains(hint) {
                write!(f, "{sep}{spelling}")?;
                sep = ", ";
            }
        }
        if self.specialize_args != 0 {
            write!(f, "{sep}specialize(")?;
            let mut sep = "";
            for i in 0..u32::BITS {
                if self.specialize_args & (1 << i) != 0 {
                    write!(f, "{sep}{i}")?;
                    sep = ", ";
                }
            }
            f.write_str(")")?;
        }
        Ok(())
    }
}

/// Reads one hint attribute. `path_segments` is its path, which the caller has resolved to
/// relax-api (under whatever alias): the last segment names the hint. `args` is the text of the
/// tokens inside its parentheses, "" without any: `["relax", "simd"]` and "fast" for
/// `#[relax::simd(fast)]`. `relax_hint(..)` takes a comma-separated list of hints, each written as
/// its own attribute's name and arguments. The error says what to write instead.
pub fn parse_relax_hint_attr(path_segments: &[&str], args: &str) -> Result<RelaxHints, String> {
    let Some(&name) = path_segments.last() else { return Err("a hint attribute has no path".to_string()) };
    if name != "relax_hint" {
        return parse_hint(name, args);
    }
    let entries = split_list(args)?;
    if entries.is_empty() {
        return Err(format!("`relax_hint(..)` needs a hint: {EXPECTED}"));
    }
    let mut hints = RelaxHints::NONE;
    for entry in entries {
        let (name, args) = match entry.split_once('(') {
            Some((name, rest)) => match rest.strip_suffix(')') {
                Some(args) => (name.trim_end(), args),
                None => return Err(format!("cannot read the hint `{entry}`: {EXPECTED}")),
            },
            None => (entry, ""),
        };
        hints = hints.union(parse_hint(name, args)?);
    }
    Ok(hints)
}

/// One hint by its name and the text inside its parentheses.
fn parse_hint(name: &str, args: &str) -> Result<RelaxHints, String> {
    let args = args.trim();
    match name {
        "simd" => match split_list(args)?.as_slice() {
            ["fast"] => Ok(RelaxHints::SIMD_FAST),
            _ => Err(format!("`simd` takes `fast`: write `simd(fast)`, not `simd({args})`")),
        },
        "specialize" => {
            let mut mask = 0u32;
            for word in split_list(args)? {
                // digits only: `parse` alone also takes a leading `+`
                let index = word.bytes().all(|b| b.is_ascii_digit()).then(|| word.parse::<u32>().ok()).flatten();
                let Some(bit) = index.and_then(|i| 1u32.checked_shl(i)) else {
                    return Err(format!("`specialize` takes parameter indices from 0 to 31, not `{word}`"));
                };
                if mask & bit != 0 {
                    return Err(format!("`specialize` names parameter {word} twice"));
                }
                mask |= bit;
            }
            if mask == 0 {
                return Err("`specialize` needs a parameter index: write `specialize(0)`".to_string());
            }
            Ok(RelaxHints { flags: 0, specialize_args: mask })
        }
        _ => match FLAG_HINTS.iter().find(|(n, ..)| *n == name) {
            Some(&(_, _, hint)) if args.is_empty() => Ok(hint),
            Some(_) => Err(format!("`{name}` takes no argument, not `{args}`")),
            None => Err(format!("unknown hint `{name}`: {EXPECTED}")),
        },
    }
}

/// The trimmed items of a comma-separated list, split outside parentheses; a trailing comma is
/// allowed, an empty item elsewhere is not.
fn split_list(list: &str) -> Result<Vec<&str>, String> {
    let mut items = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (at, c) in list.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1).ok_or_else(|| format!("unbalanced parentheses in `{list}`"))?,
            ',' if depth == 0 => {
                items.push(list[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(format!("unbalanced parentheses in `{list}`"));
    }
    let last = list[start..].trim();
    if !last.is_empty() {
        items.push(last);
    }
    if items.iter().any(|item| item.is_empty()) {
        return Err(format!("empty item in `{list}`"));
    }
    Ok(items)
}
