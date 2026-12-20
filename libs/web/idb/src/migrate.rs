#![forbid(unsafe_code)]
//! One-time, read-only decoding of MKPIDB01 snapshots and MKPIDBL1 logs.
//! The old files remain authoritative until the whole origin has a durable marker.
use crate::tx::{data_prefix, index_prefix};
use crate::{app_header, decode_key, decode_metadata, decode_value, encode_metadata, IdbError, IdbName};
use makepad_network::digest::{sha256_hash, Sha256};
use makepad_web_paged_store::{
    Config, Direction, Durability, NamespaceDurability, PageFile, Profile, StorageFs, WriteTx,
};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::ops::Bound::Unbounded;
use std::sync::Arc;

type Result<T> = std::result::Result<T, IdbError>;
const INVALID: IdbError = IdbError::UnknownError;

fn check(valid: bool) -> Result<()> {
    if valid { Ok(()) } else { Err(INVALID) }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        result.push(DIGITS[(b >> 4) as usize] as char);
        result.push(DIGITS[(b & 15) as usize] as char);
    }
    result
}

fn namespace(name: &IdbName) -> String {
    if let Ok(utf8) = String::from_utf16(name.as_utf16()) {
        return hex(utf8.as_bytes());
    }
    let mut bytes = vec![0xff];
    bytes.extend(name.0.iter().flat_map(|u| u.to_le_bytes()));
    hex(&bytes)
}

fn append_key(out: &mut Vec<u8>, encoded: &str) -> Result<()> {
    fn digit(c: u8) -> Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(INVALID),
        }
    }
    check(encoded.len() % 2 == 0)?;
    let start = out.len();
    out.reserve(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        out.push(digit(pair[0])? * 16 + digit(pair[1])?);
    }
    decode_key(&out[start..])?;
    Ok(())
}

// Group a database's rows together, with its schema first. The temporary
// transaction can spill even when the legacy snapshot or a log spans many DBs.
fn grouped(key: &str) -> Result<Vec<u8>> {
    fn id(s: &str) -> Result<u64> {
        let n = s.parse::<u64>().map_err(|_| INVALID)?;
        check(n != 0 && s == n.to_string())?;
        Ok(n)
    }
    let mut fields = key.split('/');
    let kind = fields.next().ok_or(INVALID)?;
    let ns = fields.next().ok_or(INVALID)?;
    check(ns.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let mut out = ns.as_bytes().to_vec();
    out.push(0);
    match kind {
        "m" => out.push(1),
        "d" | "i" => {
            let store = id(fields.next().ok_or(INVALID)?)?;
            if kind == "i" {
                out.extend(index_prefix(store, id(fields.next().ok_or(INVALID)?)?));
                append_key(&mut out, fields.next().ok_or(INVALID)?)?;
            } else {
                out.extend(data_prefix(store));
            }
            append_key(&mut out, fields.next().ok_or(INVALID)?)?;
        }
        _ => return Err(INVALID),
    }
    check(fields.next().is_none())?;
    Ok(out)
}

struct Input {
    file: Arc<dyn PageFile>,
    pos: u64,
    end: u64,
    hash: Sha256,
}

impl Input {
    fn open(fs: &dyn StorageFs, path: &str) -> Result<Self> {
        let file = fs.open_read_only(path)?;
        Ok(Self { end: file.len()?, file, pos: 0, hash: Sha256::new() })
    }

    fn read(&mut self, data: &mut [u8]) -> Result<()> {
        check(data.len() as u64 <= self.end - self.pos)?;
        self.file.read_exact_at(data, self.pos)?;
        self.pos += data.len() as u64;
        self.hash.update(data);
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut data = [0; N];
        self.read(&mut data)?;
        Ok(data)
    }

    fn long(&mut self) -> Result<u64> { Ok(u64::from_be_bytes(self.array()?)) }
    fn digest(&mut self) -> [u8; 32] { std::mem::take(&mut self.hash).finalise() }

    // The snapshot used network byte order. Log bodies use the IDB wire codec's little endian.
    fn count(&mut self, log: bool) -> Result<u32> {
        let bytes = self.array()?;
        Ok(if log { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) })
    }

    fn field(&mut self, log: bool) -> Result<Vec<u8>> {
        let len = self.count(log)? as usize;
        check(len as u64 <= self.end - self.pos)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| INVALID)?;
        data.resize(len, 0);
        self.read(&mut data)?;
        Ok(data)
    }

    fn edits(&mut self, tx: &mut WriteTx<'_>, log: bool) -> Result<()> {
        for _ in 0..self.count(log)? {
            let stored = if log { self.array::<1>()?[0] } else { 1 };
            let key = grouped(std::str::from_utf8(&self.field(log)?).map_err(|_| INVALID)?)?;
            match stored {
                1 => {
                    if !log { check(!tx.contains_key(&key)?)?; }
                    tx.put(&key, &self.field(log)?)?;
                }
                0 => { tx.delete(&key)?; }
                _ => return Err(INVALID),
            }
        }
        check(self.pos == self.end)
    }

    fn snapshot(mut self, tx: &mut WriteTx<'_>) -> Result<(u64, u64)> {
        self.end = self.end.checked_sub(32).ok_or(INVALID)?;
        check(&self.array::<8>()? == b"MKPIDB01")?;
        let position = match self.count(false)? {
            1 => (0, 0),
            2 => (self.long()?, self.long()?),
            _ => return Err(INVALID),
        };
        self.edits(tx, false)?;
        self.end += 32;
        check(self.digest() == self.array::<32>()?)?;
        Ok(position)
    }

    fn replay(mut self, generation: u64, mut seq: u64, tx: &mut WriteTx<'_>) -> Result<u64> {
        check(&self.array::<8>()? == b"MKPIDBL1" && self.long()? == generation && self.long()? == seq)?;
        check(self.digest() == self.array::<32>()?)?;
        let end = self.end;
        while self.pos < end {
            let size = self.long()?;
            seq = seq.checked_add(1).ok_or(INVALID)?;
            check(self.long()? == seq)?;
            let checksum = self.array::<32>()?;
            self.hash = Sha256::new();
            check(size <= end - self.pos)?;
            self.end = self.pos + size;
            self.edits(tx, true)?;
            self.end = end;
            let mut hash = Sha256::new();
            hash.update(&generation.to_be_bytes());
            hash.update(&seq.to_be_bytes());
            hash.update(&self.digest());
            check(hash.finalise() == checksum)?;
        }
        Ok(seq)
    }
}

fn install(profile: &Arc<Profile>, output: &str, rows: &WriteTx<'_>) -> Result<()> {
    let mut cursor = rows.scan(Unbounded, Unbounded, Direction::Next)?;
    let mut next = cursor.next_row(rows)?;
    while let Some((key, bytes)) = next.take() {
        let meta = decode_metadata(&bytes)?;
        let mut prefix = namespace(&meta.name).into_bytes();
        prefix.push(0);
        check(meta.version > 0 && key.strip_prefix(prefix.as_slice()) == Some(&[1][..]))?;
        let header = app_header(&meta);
        let stage = profile.stage_in(output, &header.app_tag, Config::default())?;
        let mut tx = stage.database().write()?;
        tx.set_app_header(header)?;
        tx.put(&[1], &encode_metadata(&meta)?)?;
        while let Some((key, bytes)) = cursor.next_row(rows)? {
            let Some(entry) = key.strip_prefix(prefix.as_slice()) else {
                next = Some((key, bytes));
                break;
            };
            match entry.first() {
                Some(2) => {
                    let value = crate::wire_codec::store_value(&mut tx, &decode_value(&bytes)?)?;
                    tx.put(entry, &value)?;
                }
                Some(3) if bytes.is_empty() => tx.put(entry, &[])?,
                _ => return Err(INVALID),
            }
        }
        tx.commit(Durability::Relaxed)?;
        let db = stage.promote()?;
        crate::verify_database(&db)?;
    }
    Ok(())
}

fn optional<T>(result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// A prior databases() call can leave a skeleton. Only remove known empty
// directories, and only when a POSIX rename needs an empty destination.
fn empty_origin(fs: &dyn StorageFs, root: &str, replace: bool) -> Result<()> {
    let Some(entries) = optional(fs.list_dir(root))? else { return Ok(()) };
    for sub in &entries {
        check(matches!(sub.as_str(), "d" | "b" | "p" | "x"))?;
        check(fs.list_dir(&format!("{root}/{sub}"))?.is_empty())?;
    }
    if replace {
        for sub in entries { fs.remove_dir(&format!("{root}/{sub}"))?; }
        fs.sync_dir(root)?;
    }
    Ok(())
}

pub(crate) fn migrate(profile: &Arc<Profile>, legacy: Option<&dyn StorageFs>, origin: &[u8]) -> Result<()> {
    let fs = profile.storage();
    let posix = fs.caps().namespace_durability == NamespaceDurability::PosixDirSync;
    let no_sources = || {
        // A per-DB installation without a final marker is never a complete
        // origin, even if the old directory has subsequently disappeared.
        if !posix {
            let pending = format!("{}/.v3.tmp", Profile::origin_path(origin));
            check(optional(fs.open_read_only(&pending))?.is_none())?;
        }
        Ok(())
    };
    let Some(legacy) = legacy else { return no_sources() };
    let digest = sha256_hash(origin);
    let stem = format!("{}.", hex(&digest));
    let snapshot = format!("{stem}kv");
    let generation = |name: &str| name.strip_prefix(&stem)?.strip_suffix(".log")?.parse::<u64>().ok();
    if !legacy.list_dir("")?.iter().any(|name| *name == snapshot || generation(name).is_some()) {
        return no_sources();
    }
    let _guard = legacy.try_lock_exclusive(&format!("{stem}lock"))?;
    // Re-enumerate after acquiring the old writer's lock. Never unlink the lock inode.
    let mut logs = BTreeMap::new();
    let mut has_snapshot = false;
    for name in legacy.list_dir("")? {
        if name == snapshot { has_snapshot = true; }
        if let Some(n) = generation(&name) {
            check(logs.insert(n, name).is_none())?;
        }
    }
    if !has_snapshot && logs.is_empty() { return no_sources() }

    let root = Profile::origin_path(origin);
    let marker = format!("{root}/.v3");
    if let Some(file) = optional(fs.open_read_only(&marker))? {
        let mut stored = [0; 32];
        check(file.len()? == stored.len() as u64)?;
        file.read_exact_at(&mut stored, 0)?;
        check(stored == digest)?;
    } else {
        let tag = root.strip_prefix("o/").ok_or(INVALID)?;
        let scratch = format!("p/r_{tag}");
        let output = if posix { format!("p/mig_{tag}") } else { root.clone() };
        let pending = format!("{output}/.v3.tmp");
        optional(fs.remove_dir_all(&scratch))?;
        let staged = profile.stage_in(&scratch, b"", Config::default())?;
        let mut rows = staged.database().write()?;
        let (first, mut seq) = if has_snapshot {
            Input::open(legacy, &snapshot)?.snapshot(&mut rows)?
        } else {
            (0, 0)
        };
        for (&number, path) in logs.range(first..) {
            seq = Input::open(legacy, path)?.replay(number, seq, &mut rows)?;
        }

        if posix {
            optional(fs.remove_dir_all(&output))?;
        } else if optional(fs.open_read_only(&pending))?.is_some() {
            // Keep the intent file across interruptions of cleanup itself.
            for sub in ["d", "b", "p", "x"] {
                optional(fs.remove_dir_all(&format!("{output}/{sub}")))?;
            }
        } else {
            empty_origin(fs, &root, false)?;
        }
        fs.ensure_durable_dir_chain(&output)?;
        fs.open_page_file(&pending, true)?.sync_all()?;
        install(profile, &output, &rows)?;
        drop(rows);
        drop(staged);
        fs.remove_dir_all(&scratch)?;
        fs.sync_dir("p")?;

        let file = fs.open_page_file(&pending, false)?;
        file.set_len(0)?;
        file.write_all_at(&digest, 0)?;
        file.sync_all()?;
        drop(file);
        fs.rename_file(&pending, &format!("{output}/.v3"))?;
        fs.sync_dir(&output)?;
        if posix {
            empty_origin(fs, &root, true)?;
            fs.rename_dir(&output, &root)?;
        }
    }
    // Also repeat barriers after a failure that left the marker visible but unsynced.
    if posix {
        fs.sync_dir("o")?;
        fs.sync_dir("p")?;
    } else {
        fs.open_page_file(&marker, false)?.sync_all()?;
    }
    for path in logs.values() { legacy.remove_file(path)?; }
    if has_snapshot { legacy.remove_file(&snapshot)?; }
    legacy.sync_dir("")?;
    Ok(())
}
