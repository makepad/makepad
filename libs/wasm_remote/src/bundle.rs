//! A web app's client bundle (`<stem>.mtwb`): its archive format, the manifest written beside
//! it, the store a host serves it from, and the fingerprint of the sources it was built from.
//!
//! The host app never embeds the bundle. A build (or a packaged release) leaves four files in
//! one folder: the archive, its Brotli and Gzip forms, and `<stem>.meta.json`, written last.
//! The store reads a folder only through that manifest, so a half-written build is invisible.
//!
//! What differs from app to app is a [`BundleSpec`].

use makepad_network::{digest::{sha256_hash, Sha256}, tls::{from_hex, to_hex}};
use makepad_strict_json::{self as json, Value};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, fs, io, path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

/// One app's bundle: its names, its budget, and what goes into it.
#[derive(Clone, Copy, Debug)]
pub struct BundleSpec {
    /// The files' stem: `<stem>.mtwb`, `<stem>.mtwb.br`, `<stem>.mtwb.gz`, `<stem>.meta.json`.
    pub stem: &'static str,
    /// The manifest's format tag. Another tag is another bundle, and is refused.
    pub format: &'static str,
    /// The cargo package of the web client, which is also its binary's name.
    pub package: &'static str,
    /// The path of the module inside the archive.
    pub wasm_path: &'static str,
    /// A packed bundle whose Brotli form is larger is refused: every browser downloads it first.
    pub max_brotli_bytes: usize,
    /// File names in `widgets/resources`, packed when the module itself lists no fonts.
    pub fonts: &'static [&'static str],
    /// A bundle naming a path with one of these in it is refused.
    pub forbidden_fonts: &'static [&'static str],
    /// Icons and other files, besides the module and its fonts.
    pub assets: &'static [AssetSource],
    /// What the bundle is built from ([`fingerprint_inputs`]).
    pub inputs: &'static [FingerprintInput],
}

/// Files of one folder that go into the bundle as `<prefix>/<name>`, the dependency path the
/// client asks for them by.
#[derive(Clone, Copy, Debug)]
pub struct AssetSource {
    /// From the checkout's root.
    pub dir: &'static str,
    pub prefix: &'static str,
    /// A name's ending, as `.svg`, or a whole name.
    pub ending: &'static str,
    /// Names left out.
    pub skip: &'static [&'static str],
}

impl AssetSource {
    pub fn takes(&self, name: &str) -> bool { name.ends_with(self.ending) && !self.skip.contains(&name) }
}

/// The widgets' own icons, which every client draws with.
pub const WIDGET_ICONS: AssetSource = AssetSource { dir: "widgets/resources/icons", prefix: "makepad_widgets/resources/icons", ending: ".svg", skip: &[] };
/// The widgets' eager Latin faces.
pub const WIDGET_FONTS: &[&str] = &[
    "IBMPlexSans-Text.ttf", "IBMPlexSans-SemiBold.ttf", "IBMPlexSans-Italic.ttf", "IBMPlexSans-BoldItalic.ttf",
    "LiberationMono-Regular.ttf", "fa-solid-900.ttf", "jetbrains_mono_variable.ttf", "NotoSans-Regular.ttf",
];
/// The fallback faces too large for a first download.
pub const LARGE_FONTS: &[&str] = &["LXGWWenKai", "NotoColorEmoji"];

impl BundleSpec {
    pub fn archive_file(&self) -> String { format!("{}.mtwb", self.stem) }
    pub fn meta_file(&self) -> String { format!("{}.meta.json", self.stem) }
    pub fn wire_file(&self, encoding: BundleEncoding) -> String { format!("{}.mtwb.{}", self.stem, encoding.wire_str()) }
    /// The files of a bundle, in the order a commit moves them: the manifest last.
    pub fn files(&self) -> [String; 4] {
        [self.archive_file(), self.wire_file(BundleEncoding::Br), self.wire_file(BundleEncoding::Gz), self.meta_file()]
    }
}

pub const MTWB_MAGIC: &[u8; 8] = b"MTWB\x01\0\0\0";
/// Bytes of one served chunk of a compressed bundle.
pub const BUNDLE_CHUNK_BYTES: u32 = 256 * 1024;
/// The four progress groups of a bundle, in archive order.
pub const PART_IDS: [&str; 4] = ["runtime", "wasm", "fonts", "icons"];

pub const KIND_HOST_JS: u8 = 1;
pub const KIND_WASM: u8 = 2;
pub const KIND_FONT: u8 = 3;
pub const KIND_ASSET: u8 = 4;
pub const KIND_MANIFEST: u8 = 5;
pub const HOST_JS_PATH: &str = "host.js";
const WASM_MAGIC: &[u8; 8] = b"\0asm\x01\0\0\0";
const HEADER_LEN: usize = 20;
const MAX_ENTRIES: usize = 2048;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotReadyReason {
    NotBuilt,
    MissingToolchain,
    BuildFailed,
    Corrupt,
    Disabled,
}

impl NotReadyReason {
    pub const fn wire_str(self) -> &'static str {
        match self {
            Self::NotBuilt => "not_built",
            Self::MissingToolchain => "missing_toolchain",
            Self::BuildFailed => "build_failed",
            Self::Corrupt => "corrupt",
            Self::Disabled => "disabled",
        }
    }

    /// Fixed words safe to send to any browser. They never hold a host path, compiler output,
    /// a user name or an environment value.
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotBuilt => "The host doesn't have its web app built yet.",
            Self::MissingToolchain => "This host has no web app, and no tools to build one.",
            Self::BuildFailed => "The host couldn't finish building its web app. Its own log says why.",
            Self::Corrupt => "The host's web app failed its integrity check.",
            Self::Disabled => "Web access is not enabled on this host.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleEncoding { Br, Gz }

impl BundleEncoding {
    pub const fn wire_str(self) -> &'static str { match self { Self::Br => "br", Self::Gz => "gz" } }
    pub fn from_wire(text: &str) -> Option<Self> {
        match text { "br" => Some(Self::Br), "gz" => Some(Self::Gz), _ => None }
    }
}

/// One progress group of the archive. `br_end` and `gz_end` are the cumulative byte offsets in
/// the compressed files at which the group is complete (a compressor flush follows each group).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundlePartSummary {
    pub id: String,
    pub label: String,
    pub files: u32,
    pub raw_bytes: u32,
    pub br_end: u32,
    pub gz_end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireArtifact {
    pub sha256: [u8; 32],
    pub bytes: u32,
    pub chunks: u32,
}

impl WireArtifact {
    pub fn of(bytes: &[u8]) -> Self {
        Self { sha256: sha256_hash(bytes), bytes: bytes.len() as u32, chunks: (bytes.len() as u32).div_ceil(BUNDLE_CHUNK_BYTES) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleManifest {
    pub format: String,
    /// SHA-256 of the uncompressed archive.
    pub sha256: [u8; 32],
    pub raw_bytes: u32,
    pub br: Option<WireArtifact>,
    pub gz: Option<WireArtifact>,
    pub chunk_bytes: u32,
    pub build_id: String,
    /// In archive order: runtime, wasm, fonts, icons.
    pub parts: Vec<BundlePartSummary>,
    pub release_sig: Option<[u8; 64]>,
    /// The fingerprint of the sources the bundle was built from ([`SourceFingerprintCache`]):
    /// 64 lower-case hex digits. It is kept in the manifest on the host and is
    /// never sent to a browser; a bundle from before fingerprints, or a packaged one, has none.
    pub source_fingerprint: Option<String>,
}

fn is_fingerprint(text: &str) -> bool { text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }

fn hex_fixed<const N: usize>(value: Option<&Value>) -> Option<[u8; N]> {
    from_hex::<N>(value?.as_str()?)
}

fn number(value: Option<&Value>) -> Option<u32> { u32::try_from(value?.as_u64()?).ok() }

impl BundleManifest {
    /// The manifest as a browser gets it: everything it verifies the
    /// bundle by, and nothing of the host's sources (no `source_fingerprint`).
    pub fn to_value(&self) -> Value {
        let artifact = |a: &Option<WireArtifact>| a.as_ref().map_or(Value::Null, |a| json::obj(vec![
            ("sha256", json::s(to_hex(&a.sha256))), ("bytes", Value::Int(a.bytes.into())), ("chunks", Value::Int(a.chunks.into())),
        ]));
        json::obj(vec![
            ("format", json::s(self.format.as_str())),
            ("sha256", json::s(to_hex(&self.sha256))),
            ("raw_bytes", Value::Int(self.raw_bytes.into())),
            ("chunk_bytes", Value::Int(self.chunk_bytes.into())),
            ("build_id", json::s(self.build_id.as_str())),
            ("br", artifact(&self.br)),
            ("gz", artifact(&self.gz)),
            ("parts", Value::Arr(self.parts.iter().map(|p| json::obj(vec![
                ("id", json::s(p.id.as_str())), ("label", json::s(p.label.as_str())), ("files", Value::Int(p.files.into())),
                ("raw_bytes", Value::Int(p.raw_bytes.into())), ("br_end", Value::Int(p.br_end.into())), ("gz_end", Value::Int(p.gz_end.into())),
            ])).collect())),
            ("release_sig", self.release_sig.map_or(Value::Null, |sig| json::s(to_hex(&sig)))),
        ])
    }

    /// The wire form, as text.
    pub fn to_json(&self) -> String { self.to_value().to_json() }

    /// The file beside the archive: the wire form and, for the host alone, the source fingerprint.
    pub fn to_meta_json(&self) -> String {
        let mut value = self.to_value();
        if let (Value::Obj(pairs), Some(fingerprint)) = (&mut value, &self.source_fingerprint) {
            pairs.push(("source_fingerprint".into(), json::s(fingerprint.as_str())));
        }
        value.to_json()
    }

    /// Reads a manifest and checks what it says of itself: the format, the chunk size, four
    /// parts in order whose offsets only grow and end at each compressed file's length.
    pub fn from_json(spec: &BundleSpec, bytes: &[u8]) -> Option<Self> {
        let value = json::parse(bytes).ok()?;
        let artifact = |name: &str| -> Option<Option<WireArtifact>> {
            let v = value.get(name)?;
            if v.is_null() { return Some(None) }
            let a = WireArtifact { sha256: hex_fixed(v.get("sha256"))?, bytes: number(v.get("bytes"))?, chunks: number(v.get("chunks"))? };
            (a.bytes != 0 && a.chunks == a.bytes.div_ceil(BUNDLE_CHUNK_BYTES)).then_some(Some(a))
        };
        let parts = value.get("parts")?.as_arr()?.iter().map(|p| Some(BundlePartSummary {
            id: p.get("id")?.as_str()?.to_owned(), label: p.get("label")?.as_str()?.to_owned(), files: number(p.get("files"))?,
            raw_bytes: number(p.get("raw_bytes"))?, br_end: number(p.get("br_end"))?, gz_end: number(p.get("gz_end"))?,
        })).collect::<Option<Vec<_>>>()?;
        let release_sig = match value.get("release_sig") {
            Some(v) if !v.is_null() => Some(hex_fixed::<64>(Some(v))?),
            _ => None,
        };
        let manifest = Self {
            format: value.get("format")?.as_str()?.to_owned(), sha256: hex_fixed(value.get("sha256"))?,
            raw_bytes: number(value.get("raw_bytes"))?, br: artifact("br")?, gz: artifact("gz")?,
            chunk_bytes: number(value.get("chunk_bytes"))?, build_id: value.get("build_id")?.as_str()?.to_owned(), parts, release_sig,
            // One that does not read as a fingerprint is none: the bundle is then older than any source.
            source_fingerprint: value.get("source_fingerprint").and_then(Value::as_str).filter(|text| is_fingerprint(text)).map(str::to_owned),
        };
        manifest.consistent(spec).then_some(manifest)
    }

    fn consistent(&self, spec: &BundleSpec) -> bool {
        let ids_in_order = self.parts.len() == PART_IDS.len() && self.parts.iter().zip(PART_IDS).all(|(p, id)| p.id == id);
        let grows = |end: fn(&BundlePartSummary) -> u32, artifact: &Option<WireArtifact>| match artifact {
            None => true,
            Some(a) => self.parts.windows(2).all(|w| end(&w[0]) < end(&w[1]))
                && self.parts.first().is_some_and(|p| end(p) > 0) && self.parts.last().is_some_and(|p| end(p) == a.bytes),
        };
        let clean = |text: &str| text.len() <= 64 && text.chars().all(|c| !c.is_control());
        self.format == spec.format && self.chunk_bytes == BUNDLE_CHUNK_BYTES && self.raw_bytes != 0
            && (self.br.is_some() || self.gz.is_some()) && ids_in_order && clean(&self.build_id)
            && self.parts.iter().all(|p| clean(&p.label)) && grows(|p| p.br_end, &self.br) && grows(|p| p.gz_end, &self.gz)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MtwbEntry {
    pub kind: u8,
    pub path: String,
    pub offset: u32,
    pub len: u32,
}

impl MtwbEntry {
    pub fn bytes<'a>(&self, archive: &'a [u8]) -> &'a [u8] { &archive[self.offset as usize..(self.offset + self.len) as usize] }
}

/// Why a path cannot be in a bundle, if it cannot: the rule both the packer and the reader hold.
pub fn path_refusal(spec: &BundleSpec, kind: u8, path: &str) -> Option<&'static str> {
    if path.is_empty() || path.len() > usize::from(u16::MAX) { return Some("empty or oversized path") }
    if path.starts_with('/') || path.contains('\\') || path.contains('\0') || path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Some("path is not normalized")
    }
    if spec.forbidden_fonts.iter().any(|font| path.contains(font)) { return Some("forbidden large font") }
    match kind {
        KIND_HOST_JS if path != HOST_JS_PATH => Some("the runtime is host.js"),
        KIND_WASM if path != spec.wasm_path => Some("the module has another name"),
        KIND_HOST_JS | KIND_WASM | KIND_FONT | KIND_ASSET | KIND_MANIFEST => None,
        _ => Some("unknown entry kind"),
    }
}

const fn align8(n: usize) -> usize { (n + 7) & !7 }

/// The canonical archive of `entries` (kind, path, bytes), sorted by (kind, path), each payload
/// 8-byte aligned. Returns the bytes and the offset at which each of the four groups ends.
pub fn encode_mtwb(spec: &BundleSpec, entries: &[(u8, &str, &[u8])]) -> Result<(Vec<u8>, [usize; 4]), &'static str> {
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    if sorted.len() < 2 || sorted.len() > MAX_ENTRIES { return Err("entry count out of range") }
    if sorted.windows(2).any(|w| (w[0].0, w[0].1) == (w[1].0, w[1].1)) { return Err("duplicate entry") }
    for (kind, path, _) in &sorted {
        if let Some(why) = path_refusal(spec, *kind, path) { return Err(why) }
    }
    let toc_bytes: usize = sorted.iter().map(|(_, path, _)| 12 + path.len()).sum();
    let payload_start = align8(HEADER_LEN + toc_bytes);
    let mut out = Vec::with_capacity(payload_start + sorted.iter().map(|e| align8(e.2.len())).sum::<usize>());
    out.extend_from_slice(MTWB_MAGIC);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    out.extend_from_slice(&(toc_bytes as u32).to_le_bytes());
    let mut offset = payload_start;
    for (kind, path, bytes) in &sorted {
        let len = u32::try_from(bytes.len()).map_err(|_| "oversized entry")?;
        out.extend_from_slice(&[*kind, 0]);
        out.extend_from_slice(&(path.len() as u16).to_le_bytes());
        out.extend_from_slice(&u32::try_from(offset).map_err(|_| "oversized archive")?.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        offset = align8(offset + bytes.len());
    }
    out.resize(payload_start, 0);
    let mut ends = [0; 4];
    for (kind, _, bytes) in &sorted {
        out.extend_from_slice(bytes);
        out.resize(align8(out.len()), 0);
        // Runtime, wasm, fonts, then assets with the optional manifest.
        let group = usize::from(kind - 1).min(3);
        for end in &mut ends[group..] { *end = out.len(); }
    }
    parse_mtwb(spec, &out)?;
    Ok((out, ends))
}

/// Reads and validates an archive's table: the magic, bounds, order, the one runtime and the
/// one wasm module, and every path.
pub fn parse_mtwb(spec: &BundleSpec, bytes: &[u8]) -> Result<Vec<MtwbEntry>, &'static str> {
    let header = bytes.first_chunk::<HEADER_LEN>().ok_or("truncated header")?;
    if &header[..8] != MTWB_MAGIC { return Err("not a web app bundle") }
    let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()) as usize;
    let (flags, count, toc_bytes) = (word(8), word(12), word(16));
    if flags != 0 { return Err("unknown flags") }
    if !(2..=MAX_ENTRIES).contains(&count) { return Err("entry count out of range") }
    let mut toc = bytes.get(HEADER_LEN..HEADER_LEN.checked_add(toc_bytes).ok_or("oversized table")?).ok_or("truncated table")?;
    let payload_start = align8(HEADER_LEN + toc_bytes);
    let mut entries: Vec<MtwbEntry> = Vec::with_capacity(count);
    let mut next = payload_start;
    for _ in 0..count {
        let (fixed, rest) = toc.split_first_chunk::<12>().ok_or("truncated entry")?;
        let path_len = usize::from(u16::from_le_bytes([fixed[2], fixed[3]]));
        let (path, rest) = rest.split_at_checked(path_len).ok_or("truncated path")?;
        toc = rest;
        let entry = MtwbEntry {
            kind: fixed[0], path: std::str::from_utf8(path).map_err(|_| "path is not UTF-8")?.to_owned(),
            offset: u32::from_le_bytes(fixed[4..8].try_into().unwrap()), len: u32::from_le_bytes(fixed[8..12].try_into().unwrap()),
        };
        if fixed[1] != 0 { return Err("reserved byte set") }
        if let Some(why) = path_refusal(spec, entry.kind, &entry.path) { return Err(why) }
        if entries.last().is_some_and(|last| (last.kind, last.path.as_str()) >= (entry.kind, entry.path.as_str())) {
            return Err("entries out of order")
        }
        let (offset, len) = (entry.offset as usize, entry.len as usize);
        if offset != next || offset % 8 != 0 { return Err("payload is not canonical") }
        let end = offset.checked_add(len).filter(|&end| end <= bytes.len()).ok_or("payload out of bounds")?;
        next = align8(end);
        entries.push(entry);
    }
    if !toc.is_empty() { return Err("trailing table bytes") }
    if next != bytes.len() { return Err("trailing or missing payload bytes") }
    let one = |kind| entries.iter().filter(|e| e.kind == kind).count() == 1;
    if !one(KIND_HOST_JS) || !one(KIND_WASM) { return Err("a bundle has one runtime and one wasm module") }
    let wasm = entries.iter().find(|e| e.kind == KIND_WASM).unwrap();
    if !wasm.bytes(bytes).starts_with(WASM_MAGIC) { return Err("the module is not wasm") }
    Ok(entries)
}

pub struct LoadedBundle {
    pub manifest: BundleManifest,
    pub dir: PathBuf,
    br: Option<Vec<u8>>,
    gz: Option<Vec<u8>>,
}

impl LoadedBundle {
    /// The whole compressed file.
    pub fn wire(&self, encoding: BundleEncoding) -> Option<&[u8]> {
        match encoding { BundleEncoding::Br => self.br.as_deref(), BundleEncoding::Gz => self.gz.as_deref() }
    }

    /// Chunk `index` of the compressed file with this hash, or `None` for another build's hash,
    /// an encoding this build lacks, or an index past the end.
    pub fn read_chunk(&self, encoding: BundleEncoding, wire_sha256: &[u8; 32], index: u32) -> Option<&[u8]> {
        let (artifact, bytes) = match encoding {
            BundleEncoding::Br => (self.manifest.br.as_ref()?, self.br.as_ref()?),
            BundleEncoding::Gz => (self.manifest.gz.as_ref()?, self.gz.as_ref()?),
        };
        if artifact.sha256 != *wire_sha256 || index >= artifact.chunks { return None }
        let start = index as usize * BUNDLE_CHUNK_BYTES as usize;
        Some(&bytes[start..bytes.len().min(start + BUNDLE_CHUNK_BYTES as usize)])
    }
}

#[derive(Clone)]
pub enum BundleStatus {
    Ready(Arc<LoadedBundle>),
    /// A whole, valid bundle whose `source_fingerprint` is not the one asked for (`found` is
    /// `None` for a bundle from before fingerprints). It still serves: its chunks stay
    /// readable, and it is what a browser gets when its replacement cannot be built.
    Stale { bundle: Arc<LoadedBundle>, found: Option<String>, expected: String },
    NotReady(NotReadyReason),
}

/// What tells one writing of a file from the next without reading it. On Unix a file renamed
/// over another has its own inode and status-change time, even with the same length and a
/// modification time the file clock did not move.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
    /// The status-change time, whole, in nanoseconds since the epoch.
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStamp {
    fn of(info: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: info.modified().ok(),
            len: info.len(),
            #[cfg(unix)]
            ino: info.ino(),
            #[cfg(unix)]
            ctime_nsec: info.ctime().wrapping_mul(1_000_000_000).wrapping_add(info.ctime_nsec()),
        }
    }
}

/// The folder a bundle was read from, with its manifest and its archive as they were then.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BundleStamp {
    dir: PathBuf,
    meta: FileStamp,
    mtwb: FileStamp,
}

/// Finds and serves the bundle. `status` is cheap while the stamps of the manifest and the
/// archive stand: it asks for their metadata and reads nothing.
pub struct BundleStore {
    spec: &'static BundleSpec,
    dirs: Vec<PathBuf>,
    pinned: bool,
    loaded: Option<(BundleStamp, Arc<LoadedBundle>)>,
    corrupt: Option<BundleStamp>,
    /// The archive hash of the bundle loaded last. It outlives a moment with no bundle (a
    /// commit under way), so the same build coming back is no change.
    last_sha256: Option<[u8; 32]>,
    /// A load replaced one build by another, and `status_checked_changed` has not said so yet.
    changed: bool,
}

impl BundleStore {
    /// The store of a product, whose folders are tried in this order:
    /// 1. `pinned` (a folder, or the archive in it), alone. It fixes the bundle.
    /// 2. `cache`, the on-demand build's folder;
    /// 3. `web/` beside the executable, and `../Resources/web/` in a macOS app.
    ///
    /// Without a source checkout (a packaged app) 3 comes before 2: an updated app serves the
    /// bundle it shipped with, never one an earlier development build left in the cache.
    pub fn discover(spec: &'static BundleSpec, pinned: Option<PathBuf>, cache: Option<PathBuf>, has_workspace: bool) -> Self {
        if let Some(pinned) = pinned {
            let dir = if pinned.is_dir() { pinned } else { pinned.parent().map(Path::to_owned).unwrap_or(pinned) };
            return Self::pinned_to(spec, dir)
        }
        Self::with_dirs(spec, discovery_order(cache, std::env::current_exe().ok().as_deref(), has_workspace))
    }

    pub fn with_dirs(spec: &'static BundleSpec, dirs: Vec<PathBuf>) -> Self { Self { spec, dirs, pinned: false, loaded: None, corrupt: None, last_sha256: None, changed: false } }

    /// The store of the one bundle in `dir`, fixed: no build replaces it.
    pub fn pinned_to(spec: &'static BundleSpec, dir: PathBuf) -> Self { Self { pinned: true, ..Self::with_dirs(spec, vec![dir]) } }

    /// A pinned or packaged folder can itself contain an unshared build. Check
    /// each folder's `single` variant first, preserving the lookup order.
    pub fn single_threaded(&self, has_workspace: bool) -> Self {
        let fixed = self.pinned || !has_workspace;
        let mut dirs = Vec::new();
        for dir in &self.dirs {
            dirs.push(dir.join("single"));
            if fixed { dirs.push(dir.clone()); }
        }
        Self { pinned: self.pinned, ..Self::with_dirs(self.spec, dirs) }
    }

    /// The bundle is fixed from outside: no build replaces it.
    pub fn pinned(&self) -> bool { self.pinned }

    /// The bundle, whatever sources it was built from.
    pub fn status(&mut self) -> BundleStatus { self.status_checked(None) }

    /// [`Self::status`], and whether the archive's hash changed: another build took the place of
    /// the one loaded before. The first load is no change. A change is told once, by the first
    /// call here that has a bundle, also when another call did the reload.
    pub fn status_checked_changed(&mut self) -> (BundleStatus, bool) {
        let status = self.status();
        let changed = !matches!(status, BundleStatus::NotReady(_)) && std::mem::take(&mut self.changed);
        (status, changed)
    }

    /// The bundle, held against the fingerprint of the sources as they are now. A bundle built
    /// from other sources (or from before fingerprints) is `Stale`; it stays loaded, so its
    /// chunks are still served. A pinned bundle is never stale, and `None` asks nothing.
    pub fn status_checked(&mut self, expected_fingerprint: Option<&str>) -> BundleStatus {
        let judged = |bundle: Arc<LoadedBundle>, pinned: bool| match expected_fingerprint {
            Some(expected) if !pinned && bundle.manifest.source_fingerprint.as_deref() != Some(expected) =>
                BundleStatus::Stale { found: bundle.manifest.source_fingerprint.clone(), expected: expected.to_owned(), bundle },
            _ => BundleStatus::Ready(bundle),
        };
        let mut corrupt = false;
        for dir in &self.dirs {
            let meta = dir.join(self.spec.meta_file());
            let Ok(info) = fs::metadata(&meta) else { continue };
            // A manifest with no archive beside it, in either form, is a damaged folder.
            let form = |name| fs::metadata(dir.join(name));
            let Ok(archive) = form(self.spec.archive_file()).or_else(|_| form(self.spec.wire_file(BundleEncoding::Gz))) else { corrupt = true; continue };
            // Taken before the files are read: one replaced during the read is read again.
            let stamp = BundleStamp { dir: dir.clone(), meta: FileStamp::of(&info), mtwb: FileStamp::of(&archive) };
            if let Some((loaded, bundle)) = &self.loaded {
                if *loaded == stamp { return judged(bundle.clone(), self.pinned) }
            }
            if self.corrupt.as_ref() == Some(&stamp) { corrupt = true; continue }
            match load(self.spec, dir, &meta) {
                Some(bundle) => {
                    let bundle = Arc::new(bundle);
                    let sha256 = bundle.manifest.sha256;
                    self.changed |= self.last_sha256.replace(sha256).is_some_and(|last| last != sha256);
                    self.loaded = Some((stamp, bundle.clone()));
                    self.corrupt = None;
                    return judged(bundle, self.pinned)
                }
                None => {
                    self.corrupt = Some(stamp);
                    corrupt = true;
                }
            }
        }
        self.loaded = None;
        BundleStatus::NotReady(if corrupt { NotReadyReason::Corrupt } else { NotReadyReason::NotBuilt })
    }

    pub fn read_chunk(&self, encoding: BundleEncoding, wire_sha256: &[u8; 32], index: u32) -> Option<Vec<u8>> {
        self.loaded.as_ref()?.1.read_chunk(encoding, wire_sha256, index).map(<[u8]>::to_vec)
    }
}

/// The cache and the packaged folders beside `exe`, in the order a store tries them.
fn discovery_order(cache: Option<PathBuf>, exe: Option<&Path>, has_workspace: bool) -> Vec<PathBuf> {
    let packaged = exe.and_then(Path::parent).map(|dir| [dir.join("web"), dir.join("../Resources/web")]).into_iter().flatten();
    if has_workspace { cache.into_iter().chain(packaged).collect() } else { packaged.chain(cache).collect() }
}

/// Whether a packaged bundle sits beside `exe`: `web/` there, or `../Resources/web/` in a macOS app.
pub fn packaged_bundle_beside(spec: &BundleSpec, exe: &Path) -> bool {
    exe.parent().is_some_and(|dir| ["web", "../Resources/web"].iter().any(|web| dir.join(web).join(spec.meta_file()).is_file()))
}

/// Whether this process is an app run by the `makepad` runner (the JIT): the executable is
/// then the runner's, in the runner's own checkout, and says nothing of the app's sources.
pub fn runs_under_jit(exe: Option<&Path>) -> bool {
    std::env::var_os("MAKEPAD_APP_PACKAGE").is_some() || exe.and_then(Path::file_stem).is_some_and(|stem| stem == "makepad")
}

/// The source checkout an app is run from, among the places it may be, in this order:
/// 1. `named` (`MAKEPAD_WORKSPACE_ROOT`);
/// 2. under the JIT, `compiled_in`: the worktree the app's sources are read from, before the
///    runner's own checkout;
/// 3. a folder above the executable;
/// 4. nowhere, when a packaged bundle sits beside the executable: a packaged app has no sources,
///    also on the computer that built it;
/// 5. `compiled_in`.
///
/// `holds` says whether a folder is such a checkout.
pub fn locate_workspace_root_from(spec: &BundleSpec, named: Option<&Path>, jit: bool, exe: Option<&Path>, compiled_in: &Path,
                                  holds: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    if let Some(root) = named.filter(|root| holds(root)) { return Some(root.to_owned()) }
    if jit && holds(compiled_in) { return Some(compiled_in.to_owned()) }
    if let Some(root) = exe.and_then(|exe| exe.ancestors().skip(1).find(|dir| holds(dir))) { return Some(root.to_owned()) }
    if exe.is_some_and(|exe| packaged_bundle_beside(spec, exe)) { return None }
    holds(compiled_in).then(|| compiled_in.to_owned())
}

/// The source checkout this app runs from, or `None` for a packaged one. `compiled_in` is the
/// checkout's root as the app's own crate knows it; `marker` is a file only that checkout holds.
pub fn locate_workspace_root(spec: &BundleSpec, compiled_in: &Path, marker: &str) -> Option<PathBuf> {
    let holds = |root: &Path| root.join("Cargo.toml").is_file() && root.join("platform/src/os/web/web.js").is_file() && root.join(marker).is_file();
    let named = std::env::var_os("MAKEPAD_WORKSPACE_ROOT").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    locate_workspace_root_from(spec, named.as_deref(), runs_under_jit(exe.as_deref()), exe.as_deref(), compiled_in, &holds)
}

/// A fingerprint asked for again within this long is the one computed last: a burst of browsers
/// costs one walk of the sources.
pub const FINGERPRINT_RECHECK_MIN_INTERVAL: Duration = Duration::from_millis(500);
/// A file changed within this long is read again whatever its size and time say: a second
/// save inside one tick of a coarse file clock is never missed.
pub const FINGERPRINT_RACY_WINDOW: Duration = Duration::from_secs(2);
pub const FINGERPRINT_CACHE_FILE: &str = "source-fingerprint.cache";

/// One rule of what a client is built from, by workspace-relative folder.
#[derive(Clone, Copy, Debug)]
pub enum FingerprintInput {
    /// `<dir>/Cargo.toml`, `<dir>/build.rs` and `<dir>/src/**`. A path in `skip` (relative to
    /// `<dir>`) is left out with everything under it, except what `keep` names.
    Crate { dir: &'static str, skip: &'static [&'static str], keep: &'static [&'static str] },
    /// Everything under `<dir>`.
    Tree { dir: &'static str },
    /// These files of `<dir>`.
    Files { dir: &'static str, names: &'static [&'static str] },
    /// The crate in `<dir>` and every path crate it links for the web, read from their
    /// manifests. A `Crate` rule for one of them takes the place of its default.
    Closure { dir: &'static str },
}

pub const fn krate(dir: &'static str) -> FingerprintInput { FingerprintInput::Crate { dir, skip: &[], keep: &[] } }

/// The web runtime, what packs it, and the platform without its native backends: part of every
/// client. The platform builds two files of the HAL for the web.
pub const WEB_PLATFORM_INPUTS: &[FingerprintInput] = &[
    FingerprintInput::Tree { dir: "platform/src/os/web" },
    krate("libs/wasm_bridge"), krate("libs/web_pack"), krate("libs/wasm_strip"), krate("libs/web_manifest"),
    FingerprintInput::Files { dir: "libs/wasm_remote/src", names: &["bundle.rs", "pack.rs"] },
    FingerprintInput::Crate { dir: "platform", skip: &["src/os"],
        keep: &["src/os/mod.rs", "src/os/cx_shared.rs", "src/os/shared_framebuf.rs", "src/os/web"] },
    FingerprintInput::Files { dir: "platform/hal/src", names: &["window_controls.rs", "window_size.rs"] },
];

const FINGERPRINT_EXTENSIONS: [&str; 8] = ["rs", "js", "glsl", "wgsl", "svg", "ttf", "toml", "splash"];
const FINGERPRINT_SKIPPED_DIRS: [&str; 4] = ["target", "tests", "benches", "examples"];

fn fingerprint_file(name: &str) -> bool {
    !name.starts_with('.') && !name.ends_with(".test.mjs")
        && name.rsplit_once('.').is_some_and(|(stem, extension)| !stem.is_empty() && FINGERPRINT_EXTENSIONS.contains(&extension))
}

/// The files under `<root>/<rel>`, by their path from `root`. A missing folder holds none
/// (a crate of a later slice); hidden entries, build and test folders are passed over.
fn fingerprint_tree(root: &Path, rel: &str, skip: &dyn Fn(&str) -> Option<bool>, out: &mut BTreeMap<String, PathBuf>) {
    let Ok(listing) = fs::read_dir(root.join(rel)) else { return };
    for entry in listing.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') { continue }
        let path = format!("{rel}/{name}");
        let Ok(kind) = entry.file_type() else { continue };
        // `Some(true)`: left out whole. `Some(false)`: a skipped folder that holds something kept.
        let skipped = skip(&path);
        if kind.is_dir() {
            if skipped != Some(true) && !FINGERPRINT_SKIPPED_DIRS.contains(&name) { fingerprint_tree(root, &path, skip, out); }
        } else if skipped.is_none() && fingerprint_file(name) {
            out.insert(path, entry.path());
        }
    }
}

fn fingerprint_named(root: &Path, dir: &str, name: &str, out: &mut BTreeMap<String, PathBuf>) {
    let path = root.join(dir).join(name);
    if fingerprint_file(name) && path.is_file() { out.insert(format!("{dir}/{name}"), path); }
}

/// Whether a `cfg(...)` of a manifest's `[target.'...'.dependencies]` holds for
/// `wasm32-unknown-unknown`. A predicate this does not know holds: a crate too many only makes
/// a bundle stale early.
fn cfg_holds_on_web(cfg: &str) -> bool {
    let cfg = cfg.trim();
    let inner = |name: &str| cfg.strip_prefix(name)?.trim_start().strip_prefix('(')?.strip_suffix(')');
    let list = |inner: &str| {
        let (mut out, mut depth, mut start) = (Vec::new(), 0, 0);
        for (at, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => { out.push(inner[start..at].to_owned()); start = at + 1; }
                _ => {}
            }
        }
        out.push(inner[start..].to_owned());
        out.retain(|part| !part.trim().is_empty());
        out
    };
    if let Some(inner) = inner("not") { return !cfg_holds_on_web(inner) }
    if let Some(inner) = inner("all") { return list(inner).iter().all(|part| cfg_holds_on_web(part)) }
    if let Some(inner) = inner("any") { return list(inner).iter().any(|part| cfg_holds_on_web(part)) }
    if let Some(inner) = inner("cfg") { return cfg_holds_on_web(inner) }
    match cfg.split_once('=').map(|(key, value)| (key.trim(), value.trim().trim_matches('"'))) {
        Some(("target_arch", arch)) => arch == "wasm32",
        Some(("target_os", os)) => os == "unknown",
        Some(("target_family", family)) => family == "wasm",
        Some(("target_vendor", vendor)) => vendor == "unknown",
        Some(_) => true,
        None => !matches!(cfg, "unix" | "windows" | "makepad_os" | "test"),
    }
}

/// `path` from `dir`, both by `/`, without `.` and `..`; `None` when it leaves the checkout.
fn join_rel(dir: &str, path: &str) -> Option<String> {
    let mut out: Vec<&str> = if path.starts_with('/') { return None } else { dir.split('/').filter(|part| !part.is_empty()).collect() };
    for part in path.split('/') {
        match part { "" | "." => {} ".." => { out.pop()?; } part => out.push(part) }
    }
    Some(out.join("/"))
}

/// The quoted value of `key` in one line of a manifest (`key = "value"`, also inside an inline table).
fn line_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.match_indices(key).find_map(|(at, _)| {
        if line[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '"')) { return None }
        let rest = line[at + key.len()..].trim_start().strip_prefix('=')?.trim_start().strip_prefix('"')?;
        rest.split_once('"').map(|(value, _)| value)
    })
}

/// The path crates the crate in `dir` links for the web, by folder from the checkout's root.
/// `shared` holds the workspace's own dependency table, for `workspace = true`.
fn web_dependencies(root: &Path, dir: &str, shared: &HashMap<String, String>) -> Vec<String> {
    let Ok(manifest) = fs::read_to_string(root.join(dir).join("Cargo.toml")) else { return Vec::new() };
    let (mut out, mut wanted, mut named) = (Vec::new(), false, None);
    for line in manifest.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let section = section.trim_end_matches(']');
            let (table, holds) = match section.strip_prefix("target.") {
                Some(rest) => match rest.trim_start_matches('\'').split_once("'.") {
                    Some((cfg, table)) => (table, cfg_holds_on_web(cfg)),
                    None => (rest.split_once('.').map_or("", |(_, table)| table), true),
                },
                None => (section, true),
            };
            let (table, name) = table.split_once('.').map_or((table, None), |(table, name)| (table, Some(name)));
            wanted = holds && matches!(table, "dependencies" | "build-dependencies");
            named = name.map(str::to_owned);
            continue
        }
        if !wanted || line.starts_with('#') { continue }
        if let Some(path) = line_value(line, "path") {
            out.extend(join_rel(dir, path));
        } else if line.contains("workspace = true") {
            let name = named.clone().unwrap_or_else(|| line.split(['=', '.']).next().unwrap_or("").trim().to_owned());
            out.extend(shared.get(&name).cloned());
        }
    }
    out
}

/// `[workspace.dependencies]` of the checkout: name to folder.
fn workspace_dependencies(root: &Path) -> HashMap<String, String> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    manifest.lines().map(str::trim).skip_while(|line| *line != "[workspace.dependencies]").skip(1).take_while(|line| !line.starts_with('['))
        .filter_map(|line| Some((line.split_once('=')?.0.trim().to_owned(), join_rel("", line_value(line, "path")?)?))).collect()
}

/// The crate in `dir` and every path crate below it that a web build links, by folder.
pub fn web_closure(root: &Path, dir: &str) -> BTreeSet<String> {
    let shared = workspace_dependencies(root);
    let (mut found, mut queue) = (BTreeSet::new(), vec![dir.to_owned()]);
    while let Some(dir) = queue.pop() {
        if found.contains(&dir) { continue }
        queue.extend(web_dependencies(root, &dir, &shared));
        found.insert(dir);
    }
    found
}

fn fingerprint_crate(root: &Path, dir: &str, skip: &[&str], keep: &[&str], out: &mut BTreeMap<String, PathBuf>) {
    fingerprint_named(root, dir, "Cargo.toml", out);
    fingerprint_named(root, dir, "build.rs", out);
    let under = |path: &str, of: &str| path.strip_prefix(of).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    let skipped = |path: &str| -> Option<bool> {
        let local = path.strip_prefix(dir)?.strip_prefix('/')?;
        if keep.iter().any(|kept| under(local, kept)) { return None }
        if !skip.iter().any(|skipped| under(local, skipped)) { return None }
        Some(!keep.iter().any(|kept| under(kept, local)))
    };
    fingerprint_tree(root, &format!("{dir}/src"), &skipped, out);
}

/// Every file `spec`'s inputs name under `root`, by its `/` path from `root`.
pub fn fingerprint_inputs(spec: &BundleSpec, root: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let ruled = |of: &str| spec.inputs.iter().chain(WEB_PLATFORM_INPUTS).any(|input| matches!(input, FingerprintInput::Crate { dir, .. } if *dir == of));
    for input in spec.inputs.iter().chain(WEB_PLATFORM_INPUTS) {
        match *input {
            FingerprintInput::Crate { dir, skip, keep } => fingerprint_crate(root, dir, skip, keep, &mut out),
            FingerprintInput::Closure { dir } => for dir in web_closure(root, dir) {
                if !ruled(&dir) { fingerprint_crate(root, &dir, &[], &[], &mut out); }
            },
            FingerprintInput::Tree { dir } => fingerprint_tree(root, dir, &|_| None, &mut out),
            FingerprintInput::Files { dir, names } => for name in names { fingerprint_named(root, dir, name, &mut out); },
        }
    }
    for assets in spec.assets {
        let Ok(listing) = fs::read_dir(root.join(assets.dir)) else { continue };
        for entry in listing.flatten() {
            if let Some(name) = entry.file_name().to_str().filter(|name| assets.takes(name)) { fingerprint_named(root, assets.dir, name, &mut out); }
        }
    }
    for name in spec.fonts { fingerprint_named(root, "widgets/resources", name, &mut out); }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedFileHash {
    len: u64,
    mtime_ns: u128,
    sha256: [u8; 32],
}

/// The fingerprint of a client's sources: SHA-256 over each input's path, length and
/// content hash, in path order. The same sources and build mode give the same fingerprint
/// in any checkout, under cargo or the JIT.
///
/// A file whose size and time stand, and that was not changed in the last
/// [`FINGERPRINT_RACY_WINDOW`], is not read again: a steady walk is one `stat` a file.
pub struct SourceFingerprintCache {
    spec: &'static BundleSpec,
    build_mode: &'static str,
    entries: HashMap<String, CachedFileHash>,
    last_computed: Option<(Instant, PathBuf, String)>,
    cache_file: Option<PathBuf>,
    dirty: bool,
}

impl SourceFingerprintCache {
    /// `cache_file` carries the file hashes
    /// over a restart. A missing or unreadable one is no error: every file is read once.
    pub fn new(spec: &'static BundleSpec, cache_file: Option<PathBuf>) -> Self {
        let mut entries = HashMap::new();
        if let Some(text) = cache_file.as_ref().and_then(|path| fs::read_to_string(path).ok()) {
            let parsed: Option<Vec<(String, CachedFileHash)>> = text.lines().map(|line| {
                let mut fields = line.splitn(4, ' ');
                let (len, mtime_ns, sha256, path) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
                if !is_fingerprint(sha256) || path.is_empty() { return None }
                Some((path.to_owned(), CachedFileHash { len: len.parse().ok()?, mtime_ns: mtime_ns.parse().ok()?,
                    sha256: from_hex(sha256)? }))
            }).collect();
            entries.extend(parsed.unwrap_or_default());
        }
        Self { spec, build_mode: "", entries, last_computed: None, cache_file, dirty: false }
    }

    pub fn with_build_mode(mut self, mode: &'static str) -> Self {
        self.set_build_mode(mode);
        self
    }

    /// File hashes are reusable across compilers and memory modes. The bundle is not.
    pub fn set_build_mode(&mut self, mode: &'static str) {
        if self.build_mode != mode {
            self.build_mode = mode;
            self.expire_recent();
        }
    }

    /// The fingerprint, at most [`FINGERPRINT_RECHECK_MIN_INTERVAL`] old.
    pub fn current(&mut self, workspace_root: &Path) -> io::Result<String> {
        if let Some(fingerprint) = self.remembered(workspace_root, Instant::now()) { return Ok(fingerprint.to_owned()) }
        self.compute_now(workspace_root)
    }

    /// Forgets the last answer: the next [`Self::current`] walks the sources, as it does once
    /// the recheck interval has passed.
    pub fn expire_recent(&mut self) { self.last_computed = None; }

    fn remembered(&self, workspace_root: &Path, now: Instant) -> Option<&str> {
        let (at, root, fingerprint) = self.last_computed.as_ref()?;
        (root == workspace_root && now.saturating_duration_since(*at) < FINGERPRINT_RECHECK_MIN_INTERVAL).then_some(fingerprint.as_str())
    }

    /// Walks the inputs now. What a build is stamped with is taken so, before it starts.
    pub fn compute_now(&mut self, workspace_root: &Path) -> io::Result<String> {
        if !workspace_root.is_dir() { return Err(io::Error::new(io::ErrorKind::NotFound, "no source checkout")) }
        let now = SystemTime::now();
        let mut seen = HashMap::new();
        let mut digest = Sha256::new();
        digest.update(b"makepad-wasm-remote-source-v1\0");
        digest.update(self.build_mode.as_bytes());
        digest.update(&[0]);
        digest.update(format!("format:{}\0package:{}\0", self.spec.format, self.spec.package).as_bytes());
        for (rel, path) in fingerprint_inputs(self.spec, workspace_root) {
            // A file that went between the listing and the read is not an input.
            let Ok(info) = fs::metadata(&path) else { continue };
            let modified = info.modified().ok();
            let mtime_ns = modified.and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0, |since| since.as_nanos());
            let settled = modified.is_some_and(|at| at.checked_add(FINGERPRINT_RACY_WINDOW).is_some_and(|until| until < now));
            let cached = self.entries.get(&rel).copied();
            let entry = match cached {
                Some(entry) if settled && entry.len == info.len() && entry.mtime_ns == mtime_ns => entry,
                _ => {
                    let Ok(bytes) = fs::read(&path) else { continue };
                    CachedFileHash { len: bytes.len() as u64, mtime_ns, sha256: sha256_hash(&bytes) }
                }
            };
            self.dirty |= cached != Some(entry);
            digest.update(rel.as_bytes());
            digest.update(&[0]);
            digest.update(&entry.len.to_le_bytes());
            digest.update(&entry.sha256);
            seen.insert(rel, entry);
        }
        self.dirty |= seen.len() != self.entries.len();
        self.entries = seen;
        let fingerprint = to_hex(&digest.finalise());
        self.last_computed = Some((Instant::now(), workspace_root.to_owned(), fingerprint.clone()));
        Ok(fingerprint)
    }

    /// Writes the file hashes beside the bundle when they changed: `<len> <mtime_ns> <sha256> <path>`
    /// a line, under a temporary name first. A failure costs the next start one read of each file.
    pub fn flush_if_dirty(&mut self) {
        let Some(path) = self.cache_file.as_ref().filter(|_| self.dirty) else { return };
        self.dirty = false;
        let mut lines: Vec<String> = self.entries.iter().map(|(rel, entry)|
            format!("{} {} {} {rel}\n", entry.len, entry.mtime_ns, to_hex(&entry.sha256))).collect();
        lines.sort_unstable();
        let tmp = path.with_extension(format!("cache.{}.tmp", std::process::id()));
        let written = path.parent().map_or(Ok(()), fs::create_dir_all).and_then(|_| fs::write(&tmp, lines.concat())).and_then(|_| fs::rename(&tmp, path));
        if written.is_err() { let _ = fs::remove_file(&tmp); }
    }
}

/// The archive in `dir`, from its Gzip form where only the wire forms are kept
/// ([`crate::pack::keep_wire_forms`]).
pub(crate) fn read_archive(spec: &BundleSpec, dir: &Path) -> io::Result<Vec<u8>> {
    match fs::read(dir.join(spec.archive_file())) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => makepad_fast_inflate::gzip_decompress_vec(&fs::read(dir.join(spec.wire_file(BundleEncoding::Gz)))?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a damaged Gzip form")),
        archive => archive,
    }
}

fn load(spec: &BundleSpec, dir: &Path, meta: &Path) -> Option<LoadedBundle> {
    let manifest = BundleManifest::from_json(spec, &fs::read(meta).ok()?)?;
    let archive = read_archive(spec, dir).ok()?;
    if archive.len() != manifest.raw_bytes as usize || sha256_hash(&archive) != manifest.sha256 { return None }
    let entries = parse_mtwb(spec, &archive).ok()?;
    let files = |kinds: &[u8]| entries.iter().filter(|e| kinds.contains(&e.kind)).count() as u32;
    let counted = [files(&[KIND_HOST_JS]), files(&[KIND_WASM]), files(&[KIND_FONT]), files(&[KIND_ASSET, KIND_MANIFEST])];
    if manifest.parts.iter().zip(counted).any(|(part, files)| part.files != files) { return None }
    let wire = |encoding: BundleEncoding, artifact: &Option<WireArtifact>| -> Option<Option<Vec<u8>>> {
        let Some(artifact) = artifact else { return Some(None) };
        let bytes = fs::read(dir.join(spec.wire_file(encoding))).ok()?;
        (bytes.len() == artifact.bytes as usize && sha256_hash(&bytes) == artifact.sha256).then_some(Some(bytes))
    };
    let br = wire(BundleEncoding::Br, &manifest.br)?;
    let gz = wire(BundleEncoding::Gz, &manifest.gz)?;
    Some(LoadedBundle { manifest, dir: dir.to_owned(), br, gz })
}
