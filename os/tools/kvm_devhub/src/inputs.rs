// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ship the same compressed fixture to the resident JIT and to Linux.
#![forbid(unsafe_code)]

use super::{b64, to_hex, Guest, Result, Value};
use makepad_network::digest::Sha256;

fn archive() -> Vec<u8> {
    let mut tar = vec![0u8; 2048];
    tar[..8].copy_from_slice(b"bin/tool");
    tar[100..108].copy_from_slice(b"0000755\0");
    tar[124..136].copy_from_slice(b"00000000004\0");
    tar[148..156].fill(b' ');
    tar[156] = b'0';
    let sum: usize = tar[..512].iter().map(|&b| b as usize).sum();
    tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    tar[512..516].copy_from_slice(b"seed");
    makepad_fast_inflate::gzip_compress(&tar, 1)
}

impl Guest {
    fn send_archive(&self, id: &str, bytes: &[u8]) -> Result<(String, String)> {
        let mut digest = Sha256::new();
        digest.update(bytes);
        let hash = to_hex(&digest.finalise());
        let key = format!("{id} {hash}");
        let have = || self.request("input-have", &key);
        assert_eq!(have()?.get("have").and_then(Value::as_bool), Some(false));
        let split = bytes.len() / 2;
        let put = |off, chunk: &[u8]| self.request("input-put", &format!("{key} {off} {} {}", bytes.len(), b64(chunk)));
        assert_eq!(put(0, &bytes[..split])?.get("have").and_then(Value::as_bool), Some(false));
        assert_eq!(have()?.get("have").and_then(Value::as_bool), Some(false));
        let sent = put(split, &bytes[split..])?;
        let path = sent.get("path").and_then(Value::as_str).ok_or("no VM input")?;
        assert_eq!(have()?.get("path").and_then(Value::as_str), Some(path));
        Ok((path.to_owned(), key))
    }

    pub(super) fn inputs(&self, id: &str, fresh: bool) -> Result<String> {
        let (path, key) = self.send_archive(id, &archive())?;
        // The default live session ships one zero-filled tar record.
        let key = if fresh { self.send_archive(id, &[0; 10240])?.1 } else { key };
        let copied = self.request("input-home", &key)?;
        let home = copied.get("path").and_then(Value::as_str).ok_or("no private home")?;
        assert_ne!(home, path);
        Ok(format!("env\0DATA={path}\0MAKEPAD_TEST_HOME={home}\0"))
    }
}
