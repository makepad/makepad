//! What a function's display name says: its crate, generic template, idiom category and tags.
//!
//! Relax names are Rust paths without generic arguments (`core::vec::Vec::reserve`), so every
//! instance of a generic function shares its name. Trait items read `<Type as Trait>::item` after
//! the impl's module, closures `{closure#N}`, compiler glue `glueK<Type>` (`K` 0: drop in place,
//! 4: clone, others: fn-value shims such as constructors) and `drop_plan<..>#digest`, and fn-trait
//! shims end in ` - vtable shim` or ` - once shim(..)` after the call they forward.

use alloc::string::String;

/// The idiom categories, in classification priority: a body belongs to the first that matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    Panic,
    Fmt,
    Drop,
    Derive,
    Closure,
    Iter,
    Wrapper,
    OptionResult,
    Container,
    Scalar,
    /// Other `core`, `alloc` and `std` code.
    OtherStd,
    /// Everything else: the app's and its libraries' own code.
    App,
}

/// The idiom rules a name can match, several at once ([`tags`]).
pub type Tag = Category;

impl Category {
    pub const ALL: [Category; 12] = [Category::Panic, Category::Fmt, Category::Drop, Category::Derive, Category::Closure, Category::Iter,
        Category::Wrapper, Category::OptionResult, Category::Container, Category::Scalar, Category::OtherStd, Category::App];
    /// The categories with rules of their own (the others are by crate).
    pub const IDIOMS: [Category; 10] = [Category::Panic, Category::Fmt, Category::Drop, Category::Derive, Category::Closure, Category::Iter,
        Category::Wrapper, Category::OptionResult, Category::Container, Category::Scalar];

    pub fn label(self) -> &'static str {
        match self {
            Category::Panic => "panic / assert / unwind / OOB",
            Category::Fmt => "fmt / Debug / Display",
            Category::Drop => "Drop / drop glue",
            Category::Derive => "derive traits (Clone, Eq, Ord, Default, Hash)",
            Category::Closure => "closures / async / fn shims",
            Category::Iter => "iterators / ranges",
            Category::Wrapper => "wrappers / smart pointers / mem & ptr",
            Category::OptionResult => "Option / Result / Try",
            Category::Container => "containers / slices",
            Category::Scalar => "scalar / bit / ASCII / str ops",
            Category::OtherStd => "other core / std",
            Category::App => "app and library code",
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }

    fn rules(self) -> &'static [&'static str] {
        // An identifier matches whole identifiers only; anything else is a substring.
        match self {
            Category::Panic => &["panic", "panic_", "_panic", "panicking", "unwrap_failed", "expect_failed", "slice_index_", "_len_fail", "_order_fail",
                "assert_failed", "handle_alloc_error", "eh_personality", "Backtrace", "catch_unwind", "resume_unwind", "AssertUnwindSafe"],
            Category::Fmt => &["::fmt::", "core::fmt", "alloc::fmt", "fmt::Debug", "fmt::Display", "write_fmt", "debug_fmt", "Debug", "Display",
                "Arguments", "Formatter", "LowerHex", "UpperHex", "Binary", "Octal", "LowerExp", "UpperExp", ">::fmt"],
            Category::Drop => &["drop_in_place", "Drop>::drop", "::drop_slow", "core::mem::drop", "drop_plan"],
            Category::Derive => &["Clone>::clone", "PartialEq>::", "Eq>::", "PartialOrd>::", "Ord>::", "Default>::default", "Hash>::hash",
                "core::hash::", "core::clone::", "core::default::", "core::cmp::PartialEq::", "core::cmp::PartialOrd::", "core::cmp::Ord::"],
            Category::Closure => &["{closure", "{async", "{coroutine", " shim", "FnOnce", "FnMut", "Fn>::call", "core::ops::function", "Future",
                "core::future", "core::task"],
            Category::Iter => &["core::iter", "::iter::", "core::ops::range", "try_fold", "Iterator", "IntoIterator", "DoubleEndedIterator",
                "ExactSizeIterator", "FromIterator", "Extend", "Iter", "IterMut", "IntoIter", "Range", "RangeInclusive", "RangeFrom",
                "RangeTo", "Map", "Filter", "FilterMap", "TryFold", "Enumerate", "Copied", "Cloned", "Zip", "Chain", "Chunks", "ChunksExact",
                "Windows", "Drain", "Splice", "Flatten", "FlatMap", "Rev", "Skip", "Take", "StepBy", "Peekable", "Fuse", "Scan", "TakeWhile",
                "SkipWhile"],
            Category::Wrapper => &["core::mem::", "core::ptr", "ptr_methods", "core::boxed", "alloc::boxed", "core::rc", "alloc::rc",
                "core::sync::arc", "alloc::sync", "core::cell", "core::pin", "core::convert", "core::borrow", "core::any", "core::hint",
                "core::marker", "NonNull", "Unique", "ManuallyDrop", "MaybeUninit", "Cell", "RefCell", "UnsafeCell", "OnceCell", "Ref",
                "RefMut", "Pin", "Box", "Rc", "Arc", "Weak", "Cow", "Deref", "DerefMut", "AsRef", "AsMut", "Borrow", "BorrowMut", "From",
                "Into", "TryFrom", "TryInto", "PhantomData", "OnceLock", "LazyLock"],
            Category::OptionResult => &["core::option", "core::result", "core::ops::try_trait", "Option", "Result", "Try", "FromResidual",
                "ControlFlow"],
            Category::Container => &["core::vec", "alloc::vec", "core::string", "alloc::string", "core::collections", "alloc::collections",
                "core::slice", "core::array", "hashbrown", "smallvec", "[T]", "Vec", "RawVec", "String", "HashMap", "HashSet", "RawTable",
                "BTreeMap", "BTreeSet", "VecDeque", "SliceIndex", "SmallVec", "BinaryHeap", "LinkedList"],
            Category::Scalar => &["saturating_", "checked_", "wrapping_", "overflowing_", "is_ascii", "copy_from_slice", "starts_with",
                "ends_with", "core::str", "alloc::str", "str::", "core::num", "core::char", "core::f32", "core::f64", "core::libm", "_le_bytes",
                "_be_bytes", "_ne_bytes", "leading_zeros", "trailing_zeros", "count_ones", "rotate_left", "rotate_right", "swap_bytes",
                "min", "max", "clamp", "abs", "signum", "pow"],
            Category::OtherStd | Category::App => &[],
        }
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `name` holds `pat`: as a whole identifier if `pat` is one, else as a substring.
fn has(name: &str, pat: &str) -> bool {
    if !pat.chars().all(is_ident) {
        return name.contains(pat);
    }
    name.match_indices(pat).any(|(at, _)| {
        !name[..at].chars().next_back().is_some_and(is_ident) && !name[at + pat.len()..].chars().next().is_some_and(is_ident)
    })
}

/// The glue kind of a `glueK<..>` name.
fn glue_kind(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("glue")?;
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// Every idiom rule `name` matches, as bits of [`Category`].
pub fn tags(name: &str) -> u16 {
    let t = template(name);
    let mut bits = 0;
    match glue_kind(name) {
        Some(0) => return Category::Drop.bit(),
        Some(4) => return Category::Derive.bit(),
        Some(_) => return Category::Closure.bit(),
        None => {}
    }
    let std = is_std(crate_of(name));
    for c in Category::IDIOMS {
        if c.rules().iter().any(|p| has(&t, p)) || c == Category::Panic && std && t.contains("unwind") {
            bits |= c.bit();
        }
    }
    bits
}

/// Whether bit set `tags` holds `tag`.
pub fn has_tag(tags: u16, tag: Tag) -> bool {
    tags & tag.bit() != 0
}

/// The first category `name` belongs to.
pub fn category(name: &str) -> Category {
    let bits = tags(name);
    if let Some(c) = Category::IDIOMS.into_iter().find(|c| bits & c.bit() != 0) {
        return c;
    }
    if is_std(crate_of(name)) { Category::OtherStd } else { Category::App }
}

fn is_std(krate: &str) -> bool {
    matches!(krate, "core" | "alloc" | "std" | "__relax_crate_core")
}

/// The crate a name belongs to: a shim's callee's, glue's pseudo crate, else the first segment.
pub fn crate_of(name: &str) -> &str {
    match glue_kind(name) {
        Some(0) => return "(drop glue)",
        Some(_) => return "(glue)",
        None if name.starts_with("drop_plan") => return "(drop glue)",
        None => {}
    }
    let inner = name.contains(" shim").then(|| name.find('<')).flatten();
    let s = match inner {
        Some(at) => &name[at + 1..],
        None => name,
    };
    let s = s.trim_start_matches(['<', '&', '*', '[', '(', ' ']);
    let s = ["fn item ", "mut ", "const ", "dyn "].iter().fold(s, |s, p| s.strip_prefix(p).unwrap_or(s));
    let end = s.find(|c: char| !is_ident(c)).unwrap_or(s.len());
    &s[..end]
}

/// The generic template a name instantiates: generic argument lists and shim details removed,
/// closures still numbered (`{closure#2}` is its own template).
pub fn template(name: &str) -> String {
    if name.starts_with("drop_plan") {
        return "drop_plan".into();
    }
    let mut out = String::with_capacity(name.len());
    let mut depth = 0u32;
    let mut prev = ' ';
    for c in name.chars() {
        match c {
            '<' if depth > 0 || is_ident(prev) => depth += 1,
            // `->` in a fn type closes nothing.
            '>' if depth > 0 && prev != '-' => depth -= 1,
            _ if depth > 0 => {}
            _ => out.push(c),
        }
        prev = c;
    }
    if let Some(at) = out.find(" - ") {
        let kind = &out[at + 3..];
        let kind = kind.split('(').next().unwrap_or(kind).trim_end();
        let kind = String::from(kind);
        out.truncate(at + 3);
        out.push_str(&kind);
    }
    out
}

/// A template's closure family: `{closure#N}` and `{async#N}` without their numbers.
pub fn family(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut skip = false;
    for c in template.chars() {
        match c {
            '#' => skip = true,
            '}' => {
                skip = false;
                out.push(c);
            }
            _ if skip && c.is_ascii_digit() => {}
            _ => {
                skip = false;
                out.push(c);
            }
        }
    }
    out
}

/// Code size buckets: the largest size each holds (the last holds the rest).
pub const BUCKETS: [(u32, &str); 8] = [(16, "<= 16 B"), (32, "17-32 B"), (64, "33-64 B"), (128, "65-128 B"), (256, "129-256 B"),
    (512, "257-512 B"), (2048, "513-2048 B"), (u32::MAX, "> 2048 B")];

/// The bucket of a body of `code` bytes.
pub fn bucket(code: u32) -> usize {
    BUCKETS.iter().position(|&(max, _)| code <= max).unwrap_or(BUCKETS.len() - 1)
}
