//! FreeDesktop Trash v1.0 home entries. Unknown keys are ignored by other
//! readers, so the undo receipt can share the standard atomic reservation.

use crate::makepados::Manifest;
use crate::paths::measure;
use crate::TrashError;
use makepad_micro_serde::DeJson;
use std::fmt::Write;
use std::fs::{self, Metadata};
use std::path::Path;

pub(crate) fn encode(manifest: &Manifest, json: &str) -> String {
    let mut path = String::new();
    for byte in manifest.original_path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            path.push(byte as char);
        } else {
            let _ = write!(path, "%{byte:02X}");
        }
    }
    let time = manifest.trashed_at_unix;
    let date = timestamp(time + local_offset(time));
    format!("[Trash Info]\nPath={path}\nDeletionDate={date}\nX-Makepad={json}\n")
}

fn unescape(path: &str) -> Option<String> {
    let mut bytes = path.bytes();
    let mut decoded = Vec::new();
    while let Some(b) = bytes.next() {
        decoded.push(if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            b
        });
    }
    String::from_utf8(decoded).ok()
}

pub(crate) fn decode(
    text: &str,
    info: &Path,
    payload: &Path,
    meta: &Metadata,
    mount_id: u64,
) -> Result<Manifest, TrashError> {
    let invalid = || TrashError::invalid(info, "Invalid FreeDesktop Trash metadata");
    let mut lines = text.lines();
    if lines.next() != Some("[Trash Info]") {
        return Err(invalid());
    }
    let mut path = None;
    let mut date = None;
    for line in lines {
        if let Some(json) = line.strip_prefix("X-Makepad=") {
            return Manifest::deserialize_json_strict(json).map_err(|_| invalid());
        } else if let Some(value) = line.strip_prefix("Path=") {
            path = unescape(value);
        } else if let Some(value) = line.strip_prefix("DeletionDate=") {
            date = parse_timestamp(value);
        }
    }
    let original_path = path.ok_or_else(invalid)?;
    let original_name = Path::new(&original_path).file_name().and_then(|s| s.to_str()).ok_or_else(invalid)?.to_string();
    let local = date.ok_or_else(invalid)?;
    let (size_bytes, item_count) = measure(payload, meta)?;
    let name = payload.file_name().and_then(|n| n.to_str()).ok_or_else(invalid)?;
    Ok(Manifest {
        version: 1,
        id: format!("xdg-{mount_id:x}-{local}-{name}"),
        original_name,
        original_path,
        trashed_at_unix: local - local_offset(local),
        size_bytes,
        item_count,
        is_dir: meta.is_dir(),
        source_mount_id: mount_id,
        desktop_pos: None,
        source_inode: None,
    })
}

fn month_days(year: i64) -> [i64; 12] {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
}

fn timestamp(seconds: i64) -> String {
    let mut days = seconds.div_euclid(86400);
    let time = seconds.rem_euclid(86400);
    let mut year = 1970;
    while days < 0 {
        year -= 1;
        days += month_days(year).iter().sum::<i64>();
    }
    loop {
        for (index, length) in month_days(year).into_iter().enumerate() {
            if days < length {
                return format!("{year:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                    index + 1, days + 1, time / 3600, time / 60 % 60, time % 60);
            }
            days -= length;
        }
        year += 1;
    }
}

fn parse_timestamp(value: &str) -> Option<i64> {
    let mut fields = value.split(['-', 'T', ':']).map(|s| s.parse::<u16>().ok().map(i64::from));
    let (year, month, day) = (fields.next()??, fields.next()??, fields.next()??);
    let (hour, min, sec) = (fields.next()??, fields.next()??, fields.next()??);
    let months = month_days(year);
    if fields.next().is_some() || !(1..=12).contains(&month) || !(1..=months[month as usize - 1]).contains(&day)
        || hour >= 24 || min >= 60 || sec >= 60
    {
        return None;
    }
    let before = |y: i64| (y - 1) * 365 + (y - 1) / 4 - (y - 1) / 100 + (y - 1) / 400;
    let days = before(year) - before(1970) + months.iter().take(month as usize - 1).sum::<i64>() + day - 1;
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

// FreeDesktop dates use local civil time. Read the zoneinfo transition table
// directly so file workers need neither process-wide TZ changes nor libc FFI.
fn local_offset(seconds: i64) -> i64 {
    fn offset(data: &[u8], seconds: i64) -> Option<i64> {
        if data.get(..4)? != b"TZif" {
            return None;
        }
        let word = |at: usize| Some(i32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
        let count = usize::try_from(word(32)?).ok()?;
        let indices = 44usize.checked_add(count.checked_mul(4)?)?;
        let types = indices.checked_add(count)?;
        let times = data.get(44..indices)?;
        let mut kind = 0;
        for (i, chunk) in times.chunks_exact(4).enumerate() {
            if i64::from(i32::from_be_bytes(chunk.try_into().ok()?)) > seconds {
                break;
            }
            kind = usize::from(*data.get(indices + i)?);
        }
        Some(i64::from(word(types + 6 * kind)?))
    }
    fs::read("/etc/localtime").ok().and_then(|data| offset(&data, seconds)).unwrap_or(0)
}
