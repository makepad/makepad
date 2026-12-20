//! Shell pathname patterns. Expansion is separate from flag recognition and
//! produces provider references, never a second round of shell tokens.
use crate::{bind::fs_error, FsErr, FsProvider, PathRef};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::sync::atomic::{AtomicBool, Ordering};

/// Protect interpolated and quoted fragments, including class punctuation.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '-') { out.push('\\'); }
        out.push(c);
    }
    out
}

enum Atom {
    Literal(char),
    Any,
    Star,
    Class { negated: bool, ranges: Vec<(char, char)> },
}

fn literal(chars: &mut Peekable<Chars<'_>>) -> Result<char, String> {
    match chars.next() {
        Some('\\') => chars.next().ok_or_else(|| "trailing escape in pattern".into()),
        Some(c) => Ok(c),
        None => Err("unterminated character class".into()),
    }
}

fn class(chars: &mut Peekable<Chars<'_>>) -> Result<Atom, String> {
    let negated = chars.next_if_eq(&'!').is_some();
    let mut ranges = Vec::new();
    while chars.next_if_eq(&']').is_none() {
        let start = literal(chars)?;
        if chars.next_if_eq(&'-').is_some() {
            if chars.peek() == Some(&']') {
                ranges.push((start, start));
                ranges.push(('-', '-'));
            } else {
                let end = literal(chars)?;
                if end < start { return Err("descending range in character class".into()) }
                ranges.push((start, end));
            }
        } else {
            ranges.push((start, start));
        }
    }
    if ranges.is_empty() { return Err("empty character class".into()) }
    Ok(Atom::Class { negated, ranges })
}

fn compile(pattern: &str) -> Result<Vec<Atom>, String> {
    let mut atoms = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            '?' => { chars.next(); atoms.push(Atom::Any); }
            '*' => {
                while chars.next_if_eq(&'*').is_some() {}
                atoms.push(Atom::Star);
            }
            '[' => { chars.next(); atoms.push(class(&mut chars)?); }
            _ => atoms.push(Atom::Literal(literal(&mut chars)?)),
        }
    }
    Ok(atoms)
}

// A malformed native unit can match ? and *, but never a replacement-character
// literal. Keep the original OsStr for identity and ordering.
#[cfg(not(windows))]
fn units(name: &OsStr) -> impl Iterator<Item = Option<char>> + Clone + '_ {
    name.as_encoded_bytes().utf8_chunks().flat_map(|chunk| {
        chunk.valid().chars().map(Some).chain(chunk.invalid().iter().map(|_| None))
    })
}

#[cfg(windows)]
fn units(name: &OsStr) -> impl Iterator<Item = Option<char>> + Clone + '_ {
    use std::os::windows::ffi::OsStrExt;
    char::decode_utf16(name.encode_wide()).map(Result::ok)
}

fn accepts(atoms: &[Atom], name: &OsStr) -> bool {
    if name.as_encoded_bytes().first() == Some(&b'.') && !matches!(atoms.first(), Some(Atom::Literal('.'))) {
        return false;
    }
    let mut text = units(name).peekable();
    let mut i = 0;
    // Only the most recent star needs a retry position. No recursion on a
    // hostile pattern, and no exponential search across multiple stars.
    let mut retry = None;
    while let Some(&unit) = text.peek() {
        let hit = match atoms.get(i) {
            Some(Atom::Star) => {
                i += 1;
                retry = Some((i, text.clone()));
                continue;
            }
            Some(Atom::Any) => true,
            Some(Atom::Literal(c)) => unit == Some(*c),
            Some(Atom::Class { negated, ranges }) => {
                unit.is_some_and(|c| ranges.iter().any(|&(a, b)| a <= c && c <= b)) != *negated
            }
            None => false,
        };
        if hit {
            i += 1;
            text.next();
        } else if let Some((after, saved)) = &mut retry {
            i = *after;
            saved.next();
            text = saved.clone();
        } else {
            return false;
        }
    }
    atoms[i..].iter().all(|atom| matches!(atom, Atom::Star))
}

pub(crate) struct NamePattern(Vec<Atom>);

impl NamePattern {
    pub(crate) fn new(pattern: &str) -> Result<Self, String> {
        compile(pattern).map(Self)
    }

    pub(crate) fn matches(&self, name: &OsStr) -> bool {
        accepts(&self.0, name)
    }
}

#[cfg(test)]
pub(crate) fn matches(pattern: &str, name: &OsStr) -> Result<bool, String> {
    Ok(NamePattern::new(pattern)?.matches(name))
}

pub(crate) fn validate(pattern: &str) -> Result<(), String> {
    for component in pattern.split('/') {
        compile(component)?;
    }
    Ok(())
}

enum Step {
    Recursive,
    Literal(String),
    Pattern(Vec<Atom>),
}

fn step(component: &str) -> Result<Step, String> {
    if component == "**" { return Ok(Step::Recursive) }
    let atoms = compile(component)?;
    if let Some(text) = atoms.iter().map(|atom| match atom {
        Atom::Literal(c) => Some(*c),
        _ => None,
    }).collect::<Option<String>>() {
        Ok(Step::Literal(text))
    } else {
        Ok(Step::Pattern(atoms))
    }
}

pub(crate) fn expand(
    fs: &dyn FsProvider,
    base: &Path,
    pattern: &str,
    cancel: &AtomicBool,
) -> Result<Vec<PathRef>, String> {
    let steps = pattern.split('/').filter(|p| !p.is_empty() && *p != ".")
        .map(step).collect::<Result<Vec<_>, _>>()?;
    let directories = pattern.ends_with('/') || pattern.ends_with("/.");
    let root = if pattern.starts_with('/') { PathBuf::from("/") } else { base.to_owned() };
    let mut pending = vec![(root, 0)];
    let mut visited = HashSet::new();
    let mut result = Vec::new();
    while let Some((dir, index)) = pending.pop() {
        if cancel.load(Ordering::Acquire) { return Err("cancelled".into()) }
        if !visited.insert((dir.clone(), index)) { continue }
        let Some(step) = steps.get(index) else { continue };
        let last = index + 1 == steps.len();
        let children = match step {
            Step::Literal(name) => {
                let next = if name == ".." {
                    dir.parent().unwrap_or(&dir).to_owned()
                } else {
                    dir.join(name)
                };
                match fs.stat(&next) {
                    Ok(entry) => vec![entry],
                    Err(FsErr::NotFound(_)) => continue,
                    Err(e) => return Err(fs_error(e)),
                }
            }
            Step::Pattern(_) | Step::Recursive => {
                if matches!(step, Step::Recursive) && !last {
                    pending.push((dir.clone(), index + 1));
                }
                fs.list_dir(&dir, false, cancel).map_err(fs_error)?
            }
        };
        for child in children {
            if cancel.load(Ordering::Acquire) { return Err("cancelled".into()) }
            let name = child.path.path.file_name().unwrap_or_default();
            let recursive = match step {
                Step::Recursive if name.as_encoded_bytes().starts_with(b".") => continue,
                Step::Recursive => true,
                Step::Pattern(atoms) if !accepts(atoms, name) => continue,
                _ => false,
            };
            let is_dir = child.kind == "dir";
            if !is_dir && (!last || directories) { continue }
            fs.validate(&child.path, false).map_err(fs_error)?;
            if is_dir && (recursive || !last) {
                pending.push((child.path.path.clone(), if recursive { index } else { index + 1 }));
            }
            if last {
                result.push(child.path);
            }
        }
    }
    if cancel.load(Ordering::Acquire) { return Err("cancelled".into()) }
    if result.is_empty() { return Err("path pattern matched no entries".into()) }
    #[cfg(not(windows))]
    result.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    #[cfg(windows)]
    result.sort_unstable_by(|a, b| {
        use std::os::windows::ffi::OsStrExt;
        a.path.as_os_str().encode_wide().cmp(b.path.as_os_str().encode_wide())
    });
    result.dedup_by(|a, b| a.path == b.path);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockFsProvider;

    #[test]
    fn units_classes_and_protected_fragments() {
        for (pat, name, yes) in [
            ("a?b", "a🌊b", true),
            ("[α-ω][!0-9]", "βx", true),
            ("[a-z]", "A", false),
            ("[!a-z]", "z", false),
            ("*.*", ".hidden", false),
            ("[.]hidden", ".hidden", false),
            (".*", ".hidden", true),
            ("*a*ab", "aaaaab", true),
            ("***ab", "abc", false),
            ("[*?]", "*", true),
        ] {
            assert_eq!(matches(pat, OsStr::new(name)).unwrap(), yes, "{pat} {name}");
        }
        let quoted = r"[*]?\-!";
        let escaped = format!("{}*.txt", escape(quoted));
        assert!(matches(&escaped, OsStr::new(&format!("{quoted}a.txt"))).unwrap());
        for malformed in ["[]", "[!]", "[d-a]", "[a", "foo/[a-/]/bar", "\\"] {
            assert!(validate(malformed).is_err(), "{malformed}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn opaque_units_are_not_lossy_unicode() {
        use std::os::unix::ffi::OsStrExt;
        let name = OsStr::from_bytes(b"p\xff\xfe");
        assert!(matches("p??", name).unwrap());
        assert!(!matches("p?�", name).unwrap());
        let fs = MockFsProvider::new();
        fs.add_file(name, b"");
        let matches = expand(&fs, Path::new("/"), "p??", &AtomicBool::new(false)).unwrap();
        assert_eq!(matches[0].path.file_name().unwrap(), name);
        assert_eq!(matches[0].display_name, r"p\xff\xfe");
    }

    #[test]
    fn recursive_expansion_respects_identity_visibility_and_native_order() {
        let fs = MockFsProvider::new();
        for path in [
            "/src/lib/child/b.rs", "/src/z.rs", "/src/.hidden", "/src/.hidden-dir/x.rs",
            "/src/lib/a.rs", "/src/lib.txt", "/src/-rf", "/src/[literal]/a.rs", "/secrets/deny.rs",
        ] {
            fs.add_file(path, b"x");
        }
        let run = |pattern: &str| expand(&fs, Path::new("/src"), pattern, &AtomicBool::new(false))
            .map(|items| items.into_iter().map(|item| item.path).collect::<Vec<_>>());
        let expected = ["/src/[literal]/a.rs", "/src/lib/a.rs", "/src/lib/child/b.rs", "/src/z.rs"].map(PathBuf::from);
        assert_eq!(run("**/*.rs").unwrap(), expected);
        assert_eq!(run("/**/**/*.rs").unwrap(), expected);
        assert_eq!(run(r"\[literal\]/*.rs").unwrap(), [PathBuf::from("/src/[literal]/a.rs")]);
        assert_eq!(run(".*/?.rs").unwrap(), [PathBuf::from("/src/.hidden-dir/x.rs")]);
        assert_eq!(run("l*/").unwrap(), [PathBuf::from("/src/lib")]);
        assert_eq!(run("-*").unwrap(), [PathBuf::from("/src/-rf")]);
        assert!(run("missing/*").is_err());
        assert!(run("/secrets/*").is_err());
        assert!(expand(&fs, Path::new("/"), "**", &AtomicBool::new(true)).is_err());
    }
}
