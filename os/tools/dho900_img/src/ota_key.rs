//! A device's OTA key as the host tools take it: six words with hyphens or spaces between them,
//! in any case, or 64 hex digits. No error repeats what was given.
use makepad_os_core::ota_phrase::{canonicalize_ota_key_text, generate_ota_phrase, OtaKeyText};
use std::ffi::{OsStr, OsString};

pub const EXPECTED: &str = "six words from the scope's or board's screen, or exactly 64 hexadecimal digits";

/// The first of these environment variables that is set.
pub fn from_env(names: [&str; 2]) -> Option<OsString> {
    names.into_iter().find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
}

pub fn parse(given: &OsStr) -> Result<OtaKeyText, String> {
    given.to_str().and_then(canonicalize_ota_key_text).ok_or_else(|| format!("the OTA key must be {EXPECTED}"))
}

/// The key a device is set up with.
pub struct Provisioned {
    pub text: OtaKeyText,
    /// Made here, so nobody has seen it yet.
    new: bool,
}

impl Provisioned {
    /// `random` asks for six new words.
    pub fn take(given: &OsStr) -> Result<Self, String> {
        if given != "random" { return Ok(Self { text: parse(given)?, new: false }); }
        let mut random = [0; 16];
        system_random(&mut random).map_err(|e| format!("--ota-key random: {e}"))?;
        Ok(Self { text: generate_ota_phrase(&random), new: true })
    }

    /// Shows new words, before anything holds them: the only time a tool prints a key.
    pub fn announce(&self, out: &mut impl std::io::Write) -> Result<(), String> {
        if !self.new { return Ok(()); }
        writeln!(out, "New OTA key: {}\n  shown this once: keep it for the OTA and live-coding tools", self.text.as_str()).map_err(|e| e.to_string())
    }
}

#[cfg(unix)]
pub fn system_random(out: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(out)).map_err(|e| format!("needs the system random source /dev/urandom: {e}"))?;
    if out.iter().all(|&b| b == 0) { return Err("the system random source returned zeros".into()); }
    Ok(())
}

#[cfg(not(unix))]
pub fn system_random(_: &mut [u8]) -> Result<(), String> {
    Err("needs /dev/urandom, so it works on macOS and Linux only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_typed_or_made_and_only_a_new_one_is_shown() {
        let shown = |given: &str| {
            let key = Provisioned::take(OsStr::new(given)).unwrap();
            let mut out = Vec::new();
            key.announce(&mut out).unwrap();
            (key.text.as_str().to_owned(), String::from_utf8(out).unwrap())
        };
        assert_eq!(shown("Abacus ability-above_absorb  zoology ZUCCHINI"), ("abacus-ability-above-absorb-zoology-zucchini".into(), String::new()));
        assert_eq!(shown(&"C3".repeat(32)), ("c3".repeat(32), String::new()));
        for bad in ["", "Random", "abacus ability above absorb zoology", "secretword ability above absorb zoology zucchini"] {
            let err = Provisioned::take(OsStr::new(bad)).err().unwrap();
            assert!(err.contains("six words") && err.contains("64 hexadecimal") && !err.contains("secretword"), "{err}");
        }
        #[cfg(unix)]
        {
            let ((a, said), (b, _)) = (shown("random"), shown("random"));
            assert_ne!(a, b);
            assert_eq!((a.split('-').count(), said.matches(&a).count()), (6, 1));
        }
    }
}
