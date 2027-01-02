#![forbid(unsafe_code)]

//! Signed release packages for MakepadOS on the Rigol DHO800/DHO900 (`.mkp-dho900`).
//!
//! - `sha512`: SHA-512, the hash inside Ed25519.
//! - `ed25519`: RFC 8032 Ed25519 signing and strict verification.
//! - `json`: the strict manifest reader and canonical writer.
//! - `pkg`: the container: pack, verify (signature first), inspect, extract; in memory or
//!   streamed from a file.
//! - `entries`: content checks for the well-known entries, shared by `dho900-img` and the
//!   desktop installer.
//! - `jit_cache`: the warm Relax JIT cache a release can carry for `/cache`: an `MKPPOOL3`
//!   archive of its apps, or an `MKPBDL01` bundle of CodeDB generations.
//!
//! Zero external crates; SHA-256 is the core crate's.

pub use makepad_os_core::{ed25519, jit_cache_pack as jit_cache, sha512};
pub mod entries;
pub mod json;
pub mod pkg;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    makepad_os_core::ota::Sha256::digest(data)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected an even number of hexadecimal digits".into());
    }
    Ok((0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect())
}

/// Exactly 64 hex digits (surrounding whitespace allowed) as 32 bytes.
pub fn hex_key32(text: &str) -> Option<[u8; 32]> {
    let text = text.trim();
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        parse_hex(text).ok()?.try_into().ok()
    } else {
        None
    }
}

/// A 32-byte key from a key file's contents: 64 hex digits (surrounding whitespace allowed)
/// or the 32 raw bytes. The key itself never appears in an error.
pub fn key32_from_file_bytes(bytes: &[u8], what: &str) -> Result<[u8; 32], String> {
    if let Ok(raw) = <[u8; 32]>::try_from(bytes) {
        return Ok(raw);
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(hex_key32)
        .ok_or_else(|| format!("{what}: the file holds neither 64 hex digits nor 32 raw bytes"))
}

/// A public key given as 64 hex digits, or as a file holding 64 hex digits (surrounding
/// whitespace allowed) or the 32 raw bytes. The key itself never appears in an error. Secret
/// keys never come through here: they are read from an open file handle only.
pub fn load_key32(arg: &str, what: &str) -> Result<[u8; 32], String> {
    if let Some(key) = hex_key32(arg) {
        return Ok(key);
    }
    let arg = arg.trim();
    let bytes = std::fs::read(arg).map_err(|e| format!("{what}: not 64 hex digits and not a readable file ({arg}: {e})"))?;
    key32_from_file_bytes(&bytes, what).map_err(|e| format!("{e} ({arg})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_load_from_hex_text_files_and_raw_files() {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8 * 7);
        assert_eq!(load_key32(&hex(&key), "key").unwrap(), key);
        let dir = std::env::temp_dir().join(format!("dho900-pkg-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("k.pub");
        std::fs::write(&text, format!("  {}\n", hex(&key))).unwrap();
        assert_eq!(load_key32(text.to_str().unwrap(), "key").unwrap(), key);
        let raw = dir.join("k.bin");
        std::fs::write(&raw, key).unwrap();
        assert_eq!(load_key32(raw.to_str().unwrap(), "key").unwrap(), key);
        std::fs::write(&raw, [1u8; 31]).unwrap();
        assert!(load_key32(raw.to_str().unwrap(), "key").is_err());
        assert!(load_key32("zz", "key").unwrap_err().contains("not 64 hex digits"));
        assert_eq!(key32_from_file_bytes(format!("{}\n", hex(&key)).as_bytes(), "k").unwrap(), key);
        assert!(key32_from_file_bytes(b"short", "k").unwrap_err().contains("neither"));
        assert_eq!(hex_key32(&hex(&key)), Some(key));
        assert_eq!(hex_key32(&hex(&key)[..62]), None);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(parse_hex("00ff").unwrap(), vec![0, 255]);
        assert!(parse_hex("0").is_err() && parse_hex("0g").is_err());
    }
}
