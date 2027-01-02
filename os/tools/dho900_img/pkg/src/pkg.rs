//! The signed `.mkp-dho900` release package.
//!
//! ```text
//! "MKPRIG01" | manifest_len: u32 LE | manifest (UTF-8 canonical JSON) | signature (64 B)
//!            | payload blobs, back to back
//! signature = Ed25519(secret, "MKPRIG01" || manifest_len LE || manifest)
//! ```
//!
//! The manifest names every blob with its absolute file `offset`, `len`, `sha256` and
//! `compression` (`"none"`, or `"lz4"` for an `MKPLZ401` boot container).
//!
//! [`verify`] trusts nothing before the signature: it bounds the header with checked
//! arithmetic, checks the Ed25519 signature over the exact header and manifest bytes, then
//! parses the manifest, then checks that the entries tile the payload exactly (every byte after
//! the signature belongs to one entry: no gaps, overlaps or unsigned tail), that every name is a
//! safe plain file name and unique (ignoring case), and that every blob's SHA-256 matches. Only
//! the results, [`Verified`] and [`VerifiedFile`], hand out blob bytes.
//!
//! [`verify_file`] and [`inspect_file`] stream a package from disk: the 12-byte header first,
//! then the bounded manifest and the signature, then the payload in 64 KiB chunks through
//! SHA-256, so memory use does not grow with the file.

use crate::ed25519::{self, SigningKey};
use crate::json::{self, Value};
use crate::{hex, parse_hex, sha256};
use makepad_os_core::ota::Sha256;
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const MAGIC: &[u8; 8] = b"MKPRIG01";
pub const HEADER_LEN: usize = 12;
pub const BOARD: &str = "dho800-dho900";
pub const EXTENSION: &str = "mkp-dho900";
pub const MAX_MANIFEST_LEN: usize = 1 << 20;
pub const MAX_ENTRIES: usize = 64;
pub const MAX_NAME_LEN: usize = 64;
pub const MAX_TEXT_LEN: usize = 16 << 10;
/// Payloads are hashed, copied and extracted in chunks of this size.
const CHUNK: usize = 64 << 10;

/// The well-known entries `dho900-img` packs and the installer reads.
pub mod names {
    pub const RECOVERY: &str = "stage1-recovery.img";
    pub const KERNEL: &str = "stage2-kernel.img";
    pub const JIT_ELF: &str = "makepad-jit.elf";
    pub const STD_BUNDLE: &str = "std-bundle";
    pub const GIT_PACK: &str = "makepad.pack";
    pub const COMMERCIAL_PACK: &str = "commercial.pack";
    pub const HOTLOAD_DOC: &str = "live-hotload.md";
    /// The warm Relax JIT cache (`jit_cache`): seeds the store's `/cache` at install.
    pub const JIT_CACHE: &str = "jit-cache.pack";
    /// The observed launches of the archive in [`JIT_CACHE`], as whole MKPREL03 records.
    pub const QUALIFICATION: &str = "jit-qualification.bin";
    /// The apps' web clients, built from this release's sources: the store's `/cache/wasm`.
    pub const WEB_CLIENTS: &str = "web-clients.bundle";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    /// An `MKPLZ401` LZ4 boot container: stored compressed, unpacked by the loader.
    Lz4,
}

impl Compression {
    pub fn as_str(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Lz4 => "lz4",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub offset: u64,
    pub len: u64,
    pub sha256: [u8; 32],
    pub compression: Compression,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub board: String,
    pub created_unix: u64,
    pub min_recovery_version: String,
    pub release_notes: String,
    pub entries: Vec<Entry>,
}

/// The release fields `pack` writes besides the entries.
#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub created_unix: u64,
    pub min_recovery_version: String,
    pub release_notes: String,
}

/// One blob to pack.
pub struct Input {
    pub name: String,
    pub data: Vec<u8>,
    pub compression: Compression,
}

/// A plain file name: 1..=64 of `[A-Za-z0-9._-]`, not starting with `.`, no `..` anywhere.
/// So no separators, no traversal, no NUL or control characters, no hidden files.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('.')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!("unsafe entry name {name:?}: use 1..={MAX_NAME_LEN} of A-Z a-z 0-9 . _ - (no leading dot, no ..)"))
    }
}

/// A version string: 1..=64 of `[A-Za-z0-9.+-]`.
pub fn check_version(field: &str, v: &str) -> Result<(), String> {
    if !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-')) {
        Ok(())
    } else {
        Err(format!("{field} {v:?}: use 1..=64 of A-Z a-z 0-9 . + -"))
    }
}

impl Manifest {
    /// The canonical JSON: fixed key order, no whitespace.
    pub fn to_json(&self) -> String {
        let mut s = String::from("{\"version\":");
        json::write_str(&mut s, &self.version);
        s.push_str(",\"board\":");
        json::write_str(&mut s, &self.board);
        s.push_str(&format!(",\"created_unix\":{},\"min_recovery_version\":", self.created_unix));
        json::write_str(&mut s, &self.min_recovery_version);
        s.push_str(",\"release_notes\":");
        json::write_str(&mut s, &self.release_notes);
        s.push_str(",\"entries\":[");
        for (i, e) in self.entries.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str("{\"name\":");
            json::write_str(&mut s, &e.name);
            s.push_str(&format!(
                ",\"offset\":{},\"len\":{},\"sha256\":\"{}\",\"compression\":\"{}\"}}",
                e.offset,
                e.len,
                hex(&e.sha256),
                e.compression.as_str()
            ));
        }
        s.push_str("]}");
        s
    }

    /// Parses and type-checks a manifest: exactly the known keys, each with its type.
    pub fn from_json(bytes: &[u8]) -> Result<Manifest, String> {
        let Value::Obj(fields) = json::parse(bytes)? else { return Err("manifest must be a JSON object".into()) };
        let top = Fields::new(fields, &["version", "board", "created_unix", "min_recovery_version", "release_notes", "entries"])?;
        let Value::Arr(items) = top.get("entries") else { return Err("entries must be an array".into()) };
        if items.is_empty() || items.len() > MAX_ENTRIES {
            return Err(format!("a package has 1..={MAX_ENTRIES} entries"));
        }
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let Value::Obj(fields) = item else { return Err("each entry must be an object".into()) };
            let f = Fields::new(fields.clone(), &["name", "offset", "len", "sha256", "compression"])?;
            let sha: [u8; 32] = parse_hex(f.str("sha256")?)
                .ok()
                .and_then(|v| v.try_into().ok())
                .ok_or("sha256 must be 64 hexadecimal digits")?;
            let compression = match f.str("compression")? {
                "none" => Compression::None,
                "lz4" => Compression::Lz4,
                other => return Err(format!("unknown compression {other:?} (none | lz4)")),
            };
            entries.push(Entry { name: f.str("name")?.to_owned(), offset: f.num("offset")?, len: f.num("len")?, sha256: sha, compression });
        }
        let m = Manifest {
            version: top.str("version")?.to_owned(),
            board: top.str("board")?.to_owned(),
            created_unix: top.num("created_unix")?,
            min_recovery_version: top.str("min_recovery_version")?.to_owned(),
            release_notes: top.str("release_notes")?.to_owned(),
            entries,
        };
        check_version("version", &m.version)?;
        check_version("min_recovery_version", &m.min_recovery_version)?;
        if m.board != BOARD {
            return Err(format!("package is for board {:?}, not {BOARD:?}", m.board));
        }
        if m.release_notes.len() > MAX_TEXT_LEN {
            return Err("release notes are too long".into());
        }
        Ok(m)
    }

    pub fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    pub fn payload_len(&self) -> u64 {
        self.entries.iter().map(|e| e.len).sum()
    }
}

struct Fields(Vec<(String, Value)>);

impl Fields {
    fn new(fields: Vec<(String, Value)>, keys: &[&str]) -> Result<Self, String> {
        if let Some((k, _)) = fields.iter().find(|(k, _)| !keys.contains(&k.as_str())) {
            return Err(format!("unknown manifest key {k:?}"));
        }
        if let Some(k) = keys.iter().find(|k| !fields.iter().any(|(f, _)| f == *k)) {
            return Err(format!("missing manifest key {k:?}"));
        }
        Ok(Self(fields))
    }
    fn get(&self, key: &str) -> &Value {
        &self.0.iter().find(|(k, _)| k == key).unwrap().1
    }
    fn str(&self, key: &str) -> Result<&str, String> {
        self.get(key).as_str().ok_or_else(|| format!("{key} must be a string"))
    }
    fn num(&self, key: &str) -> Result<u64, String> {
        self.get(key).as_u64().ok_or_else(|| format!("{key} must be a non-negative integer"))
    }
}

/// The header split out of a package, before anything is trusted.
pub struct Header<'a> {
    pub manifest: &'a [u8],
    pub signature: [u8; 64],
    /// Header + manifest: the signed bytes.
    pub signed: &'a [u8],
    pub payload_base: usize,
}

/// Bounds-checks the header of an in-memory package; trusts nothing.
pub fn split(bytes: &[u8]) -> Result<Header<'_>, String> {
    let len = manifest_len(bytes.get(..HEADER_LEN).and_then(|h| h.try_into().ok()))?;
    let signed_end = HEADER_LEN + len;
    let payload_base = signed_end + ed25519::SIGNATURE_LEN;
    if payload_base > bytes.len() {
        return Err(TRUNCATED.into());
    }
    Ok(Header {
        manifest: &bytes[HEADER_LEN..signed_end],
        signature: bytes[signed_end..payload_base].try_into().unwrap(),
        signed: &bytes[..signed_end],
        payload_base,
    })
}

const TRUNCATED: &str = "package is truncated before the end of its signature";

/// The manifest length from the 12-byte header: the magic, then 1..=MAX_MANIFEST_LEN.
fn manifest_len(head: Option<&[u8; HEADER_LEN]>) -> Result<usize, String> {
    let head = head.filter(|h| &h[..8] == MAGIC).ok_or("not a .mkp-dho900 package (missing MKPRIG01 magic)")?;
    let len = u32::from_le_bytes(head[8..12].try_into().unwrap()) as usize;
    if len == 0 || len > MAX_MANIFEST_LEN {
        return Err(format!("manifest length {len} is outside 1..={MAX_MANIFEST_LEN}"));
    }
    Ok(len)
}

/// What one pass over a package found.
struct Scanned {
    manifest: Manifest,
    manifest_sha256: [u8; 32],
    signature: [u8; 64],
    /// The layout and every entry's SHA-256 (and `lz4` marking).
    payload: Result<(), String>,
}

fn read_exact(r: &mut impl Read, buf: &mut [u8], what: &str) -> Result<(), String> {
    r.read_exact(buf).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { what.to_string() } else { e.to_string() })
}

/// Reads a package of `file_len` bytes front to back, holding at most the header, the manifest
/// and one 64 KiB chunk: the 12-byte header (magic, bounded manifest length), the manifest and
/// the signature; with `public`, the Ed25519 signature before the manifest is parsed; then the
/// layout against `file_len`; then every entry's SHA-256 in file order. With a key every failure
/// is an error; without one a broken layout or hash is reported in `payload`.
fn scan(r: &mut impl Read, file_len: u64, public: Option<&[u8; 32]>) -> Result<Scanned, String> {
    let mut head = [0u8; HEADER_LEN];
    if file_len < HEADER_LEN as u64 {
        manifest_len(None)?;
    }
    read_exact(r, &mut head, TRUNCATED)?;
    let len = manifest_len(Some(&head))?;
    let payload_base = (HEADER_LEN + len + ed25519::SIGNATURE_LEN) as u64;
    if payload_base > file_len {
        return Err(TRUNCATED.into());
    }
    let mut signed = vec![0u8; HEADER_LEN + len];
    signed[..HEADER_LEN].copy_from_slice(&head);
    read_exact(r, &mut signed[HEADER_LEN..], TRUNCATED)?;
    let mut signature = [0u8; ed25519::SIGNATURE_LEN];
    read_exact(r, &mut signature, TRUNCATED)?;
    if let Some(public) = public {
        ed25519::verify(public, &signed, &signature).map_err(|e| format!("signature check failed: {e}"))?;
    }
    let json = &signed[HEADER_LEN..];
    let manifest = Manifest::from_json(json)?;
    let payload = check_layout(&manifest, payload_base, file_len).and_then(|_| hash_entries(r, &manifest));
    if public.is_some() {
        payload.clone()?;
    }
    Ok(Scanned { manifest_sha256: sha256(json), manifest, signature, payload })
}

/// Hashes the entries of a checked layout, which tile the payload, in file order from the
/// reader's position (the payload base).
fn hash_entries(r: &mut impl Read, m: &Manifest) -> Result<(), String> {
    let mut order: Vec<&Entry> = m.entries.iter().collect();
    order.sort_unstable_by_key(|e| e.offset);
    let mut buf = vec![0u8; CHUNK];
    for e in order {
        let mut h = Sha256::new();
        let mut left = e.len;
        let mut first = true;
        while left > 0 {
            let n = left.min(CHUNK as u64) as usize;
            read_exact(r, &mut buf[..n], &format!("{}: the package is truncated", e.name))?;
            if first && e.compression == Compression::Lz4 && !makepad_os_core::lz4_boot::is_mkplz4(&buf[..n]) {
                return Err(format!("{}: marked lz4 but is not an MKPLZ401 container", e.name));
            }
            first = false;
            h.update(&buf[..n]);
            left -= n as u64;
        }
        if !ed25519::ct_eq(&h.finalize(), &e.sha256) {
            return Err(format!("{}: SHA-256 mismatch (payload tampered or corrupt)", e.name));
        }
    }
    Ok(())
}

/// An in-memory package whose signature, layout and every blob hash checked out. The verified
/// manifest is private: callers read it, they cannot change what `entry` hands out.
pub struct Verified<'a> {
    manifest: Manifest,
    manifest_sha256: [u8; 32],
    bytes: &'a [u8],
}

/// Prints the manifest and the package size, never the payload bytes.
impl std::fmt::Debug for Verified<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verified")
            .field("manifest", &self.manifest)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

impl<'a> Verified<'a> {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The SHA-256 of the signed manifest JSON: names this exact release.
    pub fn manifest_sha256(&self) -> [u8; 32] {
        self.manifest_sha256
    }

    /// The verified bytes of one entry.
    pub fn entry(&self, name: &str) -> Option<&'a [u8]> {
        let e = self.manifest.entry(name)?;
        let start = usize::try_from(e.offset).ok()?;
        self.bytes.get(start..start.checked_add(usize::try_from(e.len).ok()?)?)
    }

    /// Writes every entry into `dir` (created if missing) under its own name. Refuses to
    /// replace an existing file; on any failure removes what it wrote. Returns the paths.
    pub fn extract_to(&self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        extract(&self.manifest, dir, |e, f| {
            let bytes = self.entry(&e.name).ok_or_else(|| format!("{}: outside the package", e.name))?;
            f.write_all(bytes).map_err(|err| err.to_string())
        })
    }
}

/// A package file whose signature, layout and every entry's SHA-256 were checked while it was
/// streamed. It keeps the file open; entries are read again from that handle and re-hashed, so
/// bytes changed after verification are refused rather than used.
#[derive(Debug)]
pub struct VerifiedFile {
    manifest: Manifest,
    manifest_sha256: [u8; 32],
    file: std::fs::File,
    file_len: u64,
}

impl VerifiedFile {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The SHA-256 of the signed manifest JSON: names this exact release.
    pub fn manifest_sha256(&self) -> [u8; 32] {
        self.manifest_sha256
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// One entry's bytes, read from the open file and checked against its signed SHA-256.
    pub fn read_entry(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(e) = self.manifest.entry(name) else { return Ok(None) };
        let mut out = vec![0u8; usize::try_from(e.len).map_err(|_| format!("{name}: too large for this computer"))?];
        let mut f = &self.file;
        f.seek(SeekFrom::Start(e.offset)).map_err(|err| format!("{name}: {err}"))?;
        read_exact(&mut f, &mut out, &format!("{name}: the package file shrank after it was verified"))?;
        if !ed25519::ct_eq(&sha256(&out), &e.sha256) {
            return Err(format!("{name}: the package file changed after it was verified (SHA-256 mismatch)"));
        }
        Ok(Some(out))
    }

    /// `Verified::extract_to`, streamed from the file in 64 KiB chunks and re-hashed.
    pub fn extract_to(&self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        let mut buf = vec![0u8; CHUNK];
        extract(&self.manifest, dir, |e, out| {
            let mut f = &self.file;
            f.seek(SeekFrom::Start(e.offset)).map_err(|err| err.to_string())?;
            let (mut h, mut left) = (Sha256::new(), e.len);
            while left > 0 {
                let n = left.min(CHUNK as u64) as usize;
                read_exact(&mut f, &mut buf[..n], "the package file shrank after it was verified")?;
                h.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|err| err.to_string())?;
                left -= n as u64;
            }
            if ed25519::ct_eq(&h.finalize(), &e.sha256) {
                Ok(())
            } else {
                Err("the package file changed after it was verified (SHA-256 mismatch)".into())
            }
        })
    }
}

/// Creates each entry's file with `create_new` (never replacing one) and fills it with `fill`.
/// On any failure the files written so far, and `dir` if this call created it, are removed.
fn extract(m: &Manifest, dir: &Path, mut fill: impl FnMut(&Entry, &mut std::fs::File) -> Result<(), String>) -> Result<Vec<PathBuf>, String> {
    for e in &m.entries {
        check_name(&e.name)?;
        let path = dir.join(&e.name);
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(format!("{}: already exists (extraction never replaces a file)", path.display()));
        }
    }
    let created = std::fs::symlink_metadata(dir).is_err();
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut written = Vec::new();
    let result = m.entries.iter().try_for_each(|e| {
        let path = dir.join(&e.name);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        written.push(path.clone());
        fill(e, &mut f).and_then(|_| f.sync_all().map_err(|err| err.to_string())).map_err(|err| format!("{}: {err}", path.display()))
    });
    if let Err(e) = result {
        for path in &written {
            let _ = std::fs::remove_file(path);
        }
        if created {
            let _ = std::fs::remove_dir(dir);
        }
        return Err(e);
    }
    Ok(written)
}

/// Checks the layout of a manifest against a file of `file_len` bytes whose payload starts at
/// `payload_base`: safe names, unique even on a case-insensitive file system, and in-bounds
/// ranges that tile the payload exactly.
pub fn check_layout(m: &Manifest, payload_base: u64, file_len: u64) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for e in &m.entries {
        check_name(&e.name)?;
        if !seen.insert(e.name.to_ascii_lowercase()) {
            return Err(format!("duplicate entry {:?} (names are compared ignoring case)", e.name));
        }
    }
    for e in &m.entries {
        let end = e.offset.checked_add(e.len).ok_or_else(|| format!("{}: offset + len overflows", e.name))?;
        if e.len == 0 || e.offset < payload_base || end > file_len {
            return Err(format!("{}: range {}..{end} is outside the payload {payload_base}..{file_len}", e.name, e.offset));
        }
    }
    let mut ranges: Vec<(u64, u64, &str)> = m.entries.iter().map(|e| (e.offset, e.offset + e.len, e.name.as_str())).collect();
    ranges.sort_unstable();
    let mut at = payload_base;
    for (start, end, name) in ranges {
        if start < at {
            return Err(format!("{name}: overlaps the previous entry"));
        }
        if start > at {
            return Err(format!("{name}: unsigned gap of {} bytes before it", start - at));
        }
        at = end;
    }
    if at != file_len {
        return Err(format!("{} unsigned trailing bytes after the last entry", file_len - at));
    }
    Ok(())
}

/// Verifies a whole in-memory package against a trusted public key (see the module comment).
pub fn verify<'a>(bytes: &'a [u8], public: &[u8; 32]) -> Result<Verified<'a>, String> {
    let s = scan(&mut &bytes[..], bytes.len() as u64, Some(public))?;
    Ok(Verified { manifest: s.manifest, manifest_sha256: s.manifest_sha256, bytes })
}

/// Opens a regular file and returns it with its length.
fn open_regular(path: &Path) -> Result<(std::fs::File, u64), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok((file, meta.len()))
}

/// Verifies a package file against a trusted public key, streaming it: memory use does not
/// grow with the file, so a huge or sparse file cannot exhaust the computer.
pub fn verify_file(path: &Path, public: &[u8; 32]) -> Result<VerifiedFile, String> {
    let (file, file_len) = open_regular(path)?;
    let s = scan(&mut &file, file_len, Some(public)).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(VerifiedFile { manifest: s.manifest, manifest_sha256: s.manifest_sha256, file, file_len })
}

/// What `inspect` can say without a trusted key: the manifest as written (UNTRUSTED) and
/// whether its layout and hashes are self-consistent.
#[derive(Debug)]
pub struct Inspection {
    pub manifest: Manifest,
    pub layout: Result<(), String>,
    pub signature_hex: String,
}

impl From<Scanned> for Inspection {
    fn from(s: Scanned) -> Self {
        Inspection { manifest: s.manifest, layout: s.payload, signature_hex: hex(&s.signature) }
    }
}

pub fn inspect_unverified(bytes: &[u8]) -> Result<Inspection, String> {
    scan(&mut &bytes[..], bytes.len() as u64, None).map(Inspection::from)
}

/// `inspect_unverified`, streamed from a file.
pub fn inspect_file(path: &Path) -> Result<Inspection, String> {
    let (file, file_len) = open_regular(path)?;
    scan(&mut &file, file_len, None).map(Inspection::from).map_err(|e| format!("{}: {e}", path.display()))
}

/// Builds and signs a package. Entries keep the given order; names must be safe and unique.
pub fn pack(release: &Release, inputs: &[Input], key: &SigningKey) -> Result<Vec<u8>, String> {
    if inputs.is_empty() || inputs.len() > MAX_ENTRIES {
        return Err(format!("a package has 1..={MAX_ENTRIES} entries"));
    }
    check_version("version", &release.version)?;
    check_version("min_recovery_version", &release.min_recovery_version)?;
    let mut seen = BTreeSet::new();
    for input in inputs {
        check_name(&input.name)?;
        if !seen.insert(input.name.to_ascii_lowercase()) {
            return Err(format!("duplicate entry {:?} (names are compared ignoring case)", input.name));
        }
        if input.data.is_empty() {
            return Err(format!("{}: empty entry", input.name));
        }
        if input.compression == Compression::Lz4 && !makepad_os_core::lz4_boot::is_mkplz4(&input.data) {
            return Err(format!("{}: marked lz4 but is not an MKPLZ401 container", input.name));
        }
    }
    let hashes: Vec<[u8; 32]> = inputs.iter().map(|i| sha256(&i.data)).collect();
    // The offsets are absolute, so they depend on the manifest's own length: iterate to the
    // fixed point (the length only grows with the base, so this settles in a few rounds).
    let mut base = HEADER_LEN + ed25519::SIGNATURE_LEN;
    let manifest = loop {
        let mut offset = base as u64;
        let entries = inputs
            .iter()
            .zip(&hashes)
            .map(|(i, sha)| {
                let e = Entry { name: i.name.clone(), offset, len: i.data.len() as u64, sha256: *sha, compression: i.compression };
                offset += e.len;
                e
            })
            .collect();
        let m = Manifest {
            version: release.version.clone(),
            board: BOARD.into(),
            created_unix: release.created_unix,
            min_recovery_version: release.min_recovery_version.clone(),
            release_notes: release.release_notes.clone(),
            entries,
        };
        let next = HEADER_LEN + m.to_json().len() + ed25519::SIGNATURE_LEN;
        if next == base {
            break m;
        }
        base = next;
    };
    let json = manifest.to_json();
    if json.len() > MAX_MANIFEST_LEN || manifest.release_notes.len() > MAX_TEXT_LEN {
        return Err("manifest or release notes too large".into());
    }
    let mut out = Vec::with_capacity(base + manifest.payload_len() as usize);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(json.as_bytes());
    let sig = key.sign(&out);
    out.extend_from_slice(&sig);
    for i in inputs {
        out.extend_from_slice(&i.data);
    }
    // Never hand out a package that does not verify.
    verify(&out, &key.public_key())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_seed(&[0x42; 32])
    }

    fn release() -> Release {
        Release { version: "1.2.0".into(), created_unix: 1_765_238_400, min_recovery_version: "1".into(), release_notes: "Notes \"quoted\"\nsecond line".into() }
    }

    fn inputs() -> Vec<Input> {
        let mut jit = makepad_os_core::lz4_boot::MKPLZ4_MAGIC.to_vec();
        jit.extend([0x5a; 100]);
        vec![
            Input { name: names::RECOVERY.into(), data: vec![1; 300], compression: Compression::None },
            Input { name: names::JIT_ELF.into(), data: jit, compression: Compression::Lz4 },
            Input { name: names::STD_BUNDLE.into(), data: b"bundle".to_vec(), compression: Compression::None },
            Input { name: names::GIT_PACK.into(), data: vec![9; 7000], compression: Compression::None },
        ]
    }

    /// Re-signs a tampered manifest with the honest key, so the layout checks themselves are hit.
    fn resign(manifest: &Manifest, payload: &[u8], key: &SigningKey) -> Vec<u8> {
        let json = manifest.to_json();
        let mut out = MAGIC.to_vec();
        out.extend((json.len() as u32).to_le_bytes());
        out.extend(json.as_bytes());
        let sig = key.sign(&out);
        out.extend(sig);
        out.extend(payload);
        out
    }

    #[test]
    fn pack_verify_inspect_extract_round_trip() {
        let k = key();
        let bytes = pack(&release(), &inputs(), &k).unwrap();
        let v = verify(&bytes, &k.public_key()).unwrap();
        assert_eq!(v.manifest().version, "1.2.0");
        assert_eq!(v.manifest().board, BOARD);
        assert_eq!(v.manifest().release_notes, "Notes \"quoted\"\nsecond line");
        assert_eq!(v.manifest().entries.len(), 4);
        for i in inputs() {
            assert_eq!(v.entry(&i.name), Some(&i.data[..]), "{}", i.name);
        }
        let first = &v.manifest().entries[0];
        assert_eq!(first.offset as usize, split(&bytes).unwrap().payload_base, "payload starts right after the signature");
        // The manifest is canonical: re-serialising gives the signed bytes back.
        assert_eq!(v.manifest().to_json().as_bytes(), split(&bytes).unwrap().manifest);
        let insp = inspect_unverified(&bytes).unwrap();
        assert_eq!(&insp.manifest, v.manifest());
        assert!(insp.layout.is_ok());
        let dir = std::env::temp_dir().join(format!("dho900-pkg-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = v.extract_to(&dir).unwrap();
        assert_eq!(paths.len(), 4);
        assert_eq!(std::fs::read(dir.join(names::GIT_PACK)).unwrap(), vec![9; 7000]);
        assert!(v.extract_to(&dir).unwrap_err().contains("exists"), "extraction never overwrites");
        std::fs::remove_dir_all(&dir).unwrap();
        // A failed extraction leaves nothing behind: the last entry's name is taken.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join(names::GIT_PACK)).unwrap();
        assert!(v.extract_to(&dir).unwrap_err().contains("exists"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no partial extraction");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(v.manifest_sha256(), sha256(split(&bytes).unwrap().manifest), "names the signed manifest");
        assert!(v.entry("missing").is_none());
        // Another key does not verify it.
        let other = SigningKey::from_seed(&[1; 32]);
        assert!(verify(&bytes, &other.public_key()).unwrap_err().contains("signature"));
    }

    #[test]
    fn tampering_is_rejected_before_any_payload_is_trusted() {
        let k = key();
        let public = k.public_key();
        let bytes = pack(&release(), &inputs(), &k).unwrap();
        let h = split(&bytes).unwrap();
        let (manifest_at, sig_at, base) = (HEADER_LEN, h.payload_base - 64, h.payload_base);
        // A flipped manifest byte, signature byte, payload byte, or length byte.
        for (at, what) in [(manifest_at + 5, "signature"), (sig_at + 3, "signature"), (sig_at + 40, "signature"), (base + 10, "SHA-256"), (bytes.len() - 1, "SHA-256")] {
            let mut t = bytes.clone();
            t[at] ^= 0x01;
            let err = verify(&t, &public).err().unwrap_or_else(|| panic!("flip at {at} accepted"));
            assert!(err.contains(what), "flip at {at}: {err}");
        }
        let mut t = bytes.clone();
        t[8] ^= 0x01;
        assert!(verify(&t, &public).is_err(), "manifest length tampering");
        let mut t = bytes.clone();
        t[0] = b'X';
        assert!(verify(&t, &public).unwrap_err().contains("magic"));
        assert!(verify(&bytes[..base - 1], &public).unwrap_err().contains("truncated"));
        let mut t = bytes.clone();
        t[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(verify(&t, &public).unwrap_err().contains("outside"));
        let mut t = bytes.clone();
        t.push(0);
        assert!(verify(&t, &public).unwrap_err().contains("trailing"), "an unsigned tail is refused");
    }

    #[test]
    fn signed_but_malformed_layouts_are_refused() {
        let k = key();
        let public = k.public_key();
        let bytes = pack(&release(), &inputs(), &k).unwrap();
        let h = split(&bytes).unwrap();
        let good = Manifest::from_json(h.manifest).unwrap();
        let payload = bytes[h.payload_base..].to_vec();
        let check = |m: &Manifest, want: &str| {
            // Keep the base where it was by padding the notes to the same JSON length.
            let mut m = m.clone();
            let diff = good.to_json().len() as i64 - m.to_json().len() as i64;
            if diff > 0 {
                m.release_notes.push_str(&"x".repeat(diff as usize));
            }
            let t = resign(&m, &payload, &k);
            let err = verify(&t, &public).err().unwrap_or_else(|| panic!("{want}: accepted"));
            assert!(err.contains(want), "{want}: {err}");
        };
        let mut m = good.clone();
        m.entries[1].offset -= 1;
        check(&m, "overlaps");
        let mut m = good.clone();
        m.entries[0].offset = u64::MAX - 2;
        check(&m, "overflows");
        let mut m = good.clone();
        m.entries[3].len += 1;
        check(&m, "outside the payload");
        let mut m = good.clone();
        m.entries[0].offset = 0;
        check(&m, "outside the payload");
        let mut m = good.clone();
        m.entries[2].len -= 1;
        check(&m, "gap");
        let long = "x".repeat(65);
        for evil in ["../evil", "a/b", "a\\b", "..", ".hidden", "nul\0", "tab\t", "", long.as_str()] {
            let mut m = good.clone();
            m.entries[0].name = evil.into();
            check(&m, "unsafe entry name");
        }
        let mut m = good.clone();
        m.entries[1].name = m.entries[0].name.clone();
        check(&m, "duplicate");
        let mut m = good.clone();
        m.entries[1].name = m.entries[0].name.to_ascii_uppercase();
        check(&m, "ignoring case");
        let mut m = good.clone();
        m.entries[0].sha256[0] ^= 1;
        check(&m, "SHA-256");
        let mut m = good.clone();
        m.entries[2].compression = Compression::Lz4;
        check(&m, "MKPLZ401");
        let mut m = good.clone();
        m.board = "dho1000".into();
        check(&m, "board");
        // Unknown or missing keys, and wrong types, are refused by the strict reader.
        for (from, to) in [("\"board\"", "\"boards\""), ("\"len\":300", "\"len\":\"300\""), (",\"compression\":\"none\"", "")] {
            let json = good.to_json().replacen(from, to, 1);
            assert!(Manifest::from_json(json.as_bytes()).is_err(), "{from} -> {to}");
        }
    }

    #[test]
    fn pack_refuses_bad_inputs() {
        let k = key();
        let mut dup = inputs();
        dup[1].name = names::RECOVERY.into();
        dup[1].compression = Compression::None;
        assert!(pack(&release(), &dup, &k).unwrap_err().contains("duplicate"));
        let mut bad = inputs();
        bad[0].name = "../recovery.img".into();
        assert!(pack(&release(), &bad, &k).unwrap_err().contains("unsafe"));
        let mut lz = inputs();
        lz[2].compression = Compression::Lz4;
        assert!(pack(&release(), &lz, &k).unwrap_err().contains("MKPLZ401"));
        let mut r = release();
        r.version = "1.0 beta".into();
        assert!(pack(&r, &inputs(), &k).unwrap_err().contains("version"));
        let mut case = inputs();
        case[2].name = "notes.txt".into();
        case[3].name = "NOTES.TXT".into();
        assert!(pack(&release(), &case, &k).unwrap_err().contains("ignoring case"));
    }

    #[test]
    fn files_are_verified_streamed_and_entries_rechecked_on_read() {
        let k = key();
        let bytes = pack(&release(), &inputs(), &k).unwrap();
        let dir = std::env::temp_dir().join(format!("dho900-pkg-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.mkp-dho900");
        std::fs::write(&path, &bytes).unwrap();
        let v = verify_file(&path, &k.public_key()).unwrap();
        let mem = verify(&bytes, &k.public_key()).unwrap();
        assert_eq!((v.manifest(), v.manifest_sha256(), v.file_len()), (mem.manifest(), mem.manifest_sha256(), bytes.len() as u64));
        assert_eq!(v.read_entry(names::GIT_PACK).unwrap(), Some(vec![9; 7000]));
        assert_eq!(v.read_entry("missing").unwrap(), None);
        let out = dir.join("out");
        assert_eq!(v.extract_to(&out).unwrap().len(), 4);
        assert_eq!(std::fs::read(out.join(names::RECOVERY)).unwrap(), vec![1; 300]);
        assert!(inspect_file(&path).unwrap().layout.is_ok());
        // Changed after verification: the open handle reads the new bytes and refuses them.
        let mut t = bytes.clone();
        let last = t.len() - 1;
        t[last] ^= 1;
        std::fs::write(&path, &t).unwrap();
        assert!(v.read_entry(names::GIT_PACK).unwrap_err().contains("changed after it was verified"));
        assert!(v.extract_to(&dir.join("again")).unwrap_err().contains("changed"));
        assert!(!dir.join("again").exists(), "a failed extraction removes its folder");
        assert!(verify_file(&path, &k.public_key()).unwrap_err().contains("SHA-256"));
        assert!(inspect_file(&path).unwrap().layout.unwrap_err().contains("SHA-256"));
        // A huge declared manifest is refused from the 12-byte header, before any allocation.
        let mut huge = MAGIC.to_vec();
        huge.extend(u32::MAX.to_le_bytes());
        std::fs::write(&path, &huge).unwrap();
        assert!(verify_file(&path, &k.public_key()).unwrap_err().contains("outside"));
        std::fs::write(&path, b"MKP").unwrap();
        assert!(inspect_file(&path).unwrap_err().contains("magic"));
        assert!(verify_file(&dir, &k.public_key()).is_err(), "a folder is not a package");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
