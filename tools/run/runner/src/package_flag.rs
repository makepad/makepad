//! `-p <package>` / `--package <package>` (also with `=`), as cargo spells it, for the commands
//! that name their package by position: the command line is put into that form before anything
//! reads it.

/// The commands that take one package, by position. (`check` and `clean` read `-p` themselves:
/// `check -p a -p b` checks several.)
const COMMANDS: [&str; 4] = ["run", "precompile", "test", "selftest"];

/// Cargo's own flags and `makepad test`'s selections, which follow the package; the loader's
/// options come before it. With how many words each takes, its value included.
fn package_flag_len(word: &str) -> Option<usize> {
    Some(match word {
        "--features" | "-F" | "--bin" | "--example" | "--test" | "--domain" | "--changed" => 2,
        "--no-default-features" | "--all-features" | "--release" | "--lib" | "--bins" | "--tests" | "--examples"
            | "--affected" | "--live" | "--serve" | "--no-fail-fast" => 1,
        _ if ["--features=", "--bin=", "--example=", "--test=", "--cfg="].iter().any(|flag| word.starts_with(flag)) => 1,
        _ if word.starts_with('-') && !word.starts_with("--") => 1,
        _ => return None,
    })
}

/// The command line (`raw`, the executable first) with its `-p <package>` as the package's word:
/// loader options, a git URL, the package, its flags, then `--` and the program's arguments as
/// they were; and whether it changed. A line without `-p` is returned as it is. An error is what is
/// wrong with the `-p`.
pub fn positional(raw: Vec<Vec<u8>>) -> Result<(Vec<Vec<u8>>, bool), String> {
    let words: Vec<String> = raw.iter().map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    let end = words.iter().position(|w| w == "--").unwrap_or(words.len());
    let Some(command) = words.get(1) else { return Ok((raw, false)) };
    if command == "check" { return spaced(raw, end); }
    if !COMMANDS.contains(&command.as_str()) { return Ok((raw, false)); }
    // indices of `words`: the package apart, everything else before or after it
    let (mut before, mut after, mut positional) = (Vec::new(), Vec::new(), Vec::new());
    let mut package: Option<Vec<u8>> = None;
    let mut name = |flag: &str, value: Option<&[u8]>| {
        let value = package_name(flag, value)?;
        if let Some(first) = package.replace(value.to_vec()) {
            return Err(format!("one package at a time: `{flag}` names `{}` after `{}`", String::from_utf8_lossy(value), String::from_utf8_lossy(&first)));
        }
        Ok(())
    };
    let mut i = 2;
    while i < end {
        let word = words[i].as_str();
        let next = (i + 1 < end).then(|| raw[i + 1].as_slice());
        let (side, len) = match word {
            "-p" | "--package" => {
                name(word, next)?;
                i += 2;
                continue;
            }
            _ if word.starts_with("-p=") || word.starts_with("--package=") => {
                let (flag, _) = word.split_once('=').expect("matched with its `=`");
                name(flag, Some(&raw[i][flag.len() + 1..]))?;
                i += 1;
                continue;
            }
            // the changed paths may follow it
            "--affected" => (&mut after, 1 + words[i + 1..end].iter().take_while(|w| !w.starts_with('-')).count()),
            _ => match package_flag_len(word) {
                Some(len) => (&mut after, len),
                None if matches!(word, "--src" | "--root" | "--mount") => (&mut before, 2),
                None if word.starts_with("--") => (&mut before, crate::run_option_len(word.as_bytes())),
                None => (&mut positional, 1),
            },
        };
        side.extend(i..(i + len).min(end));
        i += len;
    }
    let Some(package) = package else { return Ok((raw, false)) };
    let url = positional.first().copied().filter(|&at| command == "run" && words[at].contains("://"));
    if let Some(&other) = positional.get(usize::from(url.is_some())) {
        return Err(format!("the package is named twice: `{}` with `-p`, and `{}`", String::from_utf8_lossy(&package), words[other]));
    }
    let word = |at: usize| raw[at].clone();
    let line = (0..2).chain(before).chain(url).map(word)
        .chain([package.clone()])
        .chain(after.into_iter().chain(end..raw.len()).map(word))
        .collect();
    Ok((line, true))
}

/// The package `flag` names: no empty word, and no flag in its place.
fn package_name<'a>(flag: &str, value: Option<&'a [u8]>) -> Result<&'a [u8], String> {
    value.filter(|v| !v.is_empty() && !v.starts_with(b"-")).ok_or_else(|| format!("`{flag}` needs a package name"))
}

/// `check`'s line with each `-p=<package>` as the two words it reads, and whether it changed.
fn spaced(raw: Vec<Vec<u8>>, end: usize) -> Result<(Vec<Vec<u8>>, bool), String> {
    let words = raw.len();
    let mut line = Vec::with_capacity(words);
    for (i, word) in raw.into_iter().enumerate() {
        let given = ["-p", "--package"].into_iter().filter(|_| i < end)
            .find_map(|flag| Some((flag, word.strip_prefix(flag.as_bytes())?.strip_prefix(b"=")?)));
        match given {
            Some((flag, value)) => {
                let name = package_name(flag, Some(value))?.to_vec();
                line.extend([flag.as_bytes().to_vec(), name]);
            }
            None => line.push(word),
        }
    }
    let changed = line.len() != words;
    Ok((line, changed))
}

#[cfg(test)]
mod tests {
    use super::positional;

    fn line(words: &str) -> Result<String, String> {
        let raw = format!("makepad {words}").split(' ').map(|w| w.as_bytes().to_vec()).collect();
        positional(raw).map(|(raw, _)| raw[1..].iter().map(|w| String::from_utf8_lossy(w).into_owned()).collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn the_package_flag_is_the_packages_word_wherever_it_stands() {
        for (given, wanted) in [
            ("run -p fab", "run fab"),
            ("run --package fab", "run fab"),
            ("run -p=fab", "run fab"),
            ("run --package=fab", "run fab"),
            ("run --ahead --offline -p fab", "run --ahead --offline fab"),
            ("run -p fab --ahead --offline", "run --ahead --offline fab"),
            ("run --report-to r -p fab --cfg x --features a,b --release", "run --report-to r --cfg x fab --features a,b --release"),
            ("run -p fab --cfg=x", "run fab --cfg=x"),
            ("run --cfg=x --ahead -p fab", "run --ahead fab --cfg=x"),
            ("run --features a -p fab --bin b", "run fab --features a --bin b"),
            ("run -F a --privileged -p fab", "run --privileged fab -F a"),
            ("run -p fab https://s/git/makepad.git#r1 --cached", "run --cached https://s/git/makepad.git#r1 fab"),
            ("run --src a.store -p fab", "run --src a.store fab"),
            ("precompile --force -p fab --features x", "precompile --force fab --features x"),
            ("selftest -p fab --root-only", "selftest --root-only fab"),
            ("check -p=fab --json --package=stage --lib", "check -p fab --json --package stage --lib"),
            ("test -p fab --lib --test t -- -p x", "test fab --lib --test t -- -p x"),
            ("test --live --package fab --affected a.rs b.rs --lib", "test fab --live --affected a.rs b.rs --lib"),
        ] {
            assert_eq!(line(given).as_deref(), Ok(wanted), "{given}");
        }
    }

    /// The program's arguments, an option's value and other commands' `-p` are none of it, and a
    /// line without the flag is never touched.
    #[test]
    fn a_package_flag_elsewhere_is_left_alone() {
        for same in ["run fab", "run fab -- -p x --package=y", "run --cfg -p fab", "run --report-to --package fab", "clean -p fab", "check -p fab -p stage --tests", "check fab -- -p=x",
            "run", "run --features a fab", "test a.rs filter", "devhub test -p x", "run fab --domain -p"] {
            assert_eq!(line(same).as_deref(), Ok(same));
        }
        assert_eq!(line("run -p fab -- -p x --ahead").as_deref(), Ok("run fab -- -p x --ahead"));
        // the program's bytes stay bytes
        let raw: Vec<Vec<u8>> = [&b"makepad"[..], b"run", b"-p", b"fab", b"--", b"\xff"].iter().map(|w| w.to_vec()).collect();
        assert_eq!(positional(raw).unwrap().0.last().unwrap(), b"\xff");
    }

    #[test]
    fn a_missing_or_second_package_is_an_error() {
        for missing in ["run -p", "run --package", "run -p --ahead", "run -p=", "run --package= x", "run -p -- fab",
            "check -p=", "check --package=", "check -p=--json", "check -p fab --package=-x"] {
            assert!(line(missing).unwrap_err().contains("needs a package name"), "{missing}");
        }
        for (twice, other) in [("run -p fab stage", "`stage`"), ("run stage -p fab", "`stage`"), ("run -p fab -p stage", "`stage`"),
            ("precompile -p fab https://s/x", "`https://s/x`"), ("test -p fab a.rs", "`a.rs`")] {
            let e = line(twice).unwrap_err();
            assert!(e.contains(other) && e.contains("`fab`"), "{twice}: {e}");
        }
    }
}
